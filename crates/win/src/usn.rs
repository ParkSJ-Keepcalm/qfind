//! NTFS change journal (USN) access. Needs an elevated process (the service).
//!
//! Protocol (design §5, Codex review):
//! 1. Query the journal: remember `journal_id` and `next_usn` BEFORE the
//!    full enumeration starts.
//! 2. Enumerate the volume.
//! 3. Replay the journal from the remembered `next_usn`, so nothing that
//!    changed during enumeration is lost.
//! 4. If the journal id changes or our position was overwritten
//!    (ERROR_JOURNAL_ENTRY_DELETED), re-enumerate that volume.

use crate::wide;
use std::io;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_HANDLE_EOF, ERROR_JOURNAL_DELETE_IN_PROGRESS,
    ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

/// USN reasons that can change what a name search shows. Data-only writes
/// (USN_REASON_DATA_OVERWRITE etc.) are left out on purpose: AhnLab logs
/// produce thousands per second and they change no name (design §5).
pub mod reason {
    pub const DATA_EXTEND: u32 = 0x0000_0002;
    pub const DATA_TRUNCATION: u32 = 0x0000_0004;
    pub const FILE_CREATE: u32 = 0x0000_0100;
    pub const FILE_DELETE: u32 = 0x0000_0200;
    pub const RENAME_OLD_NAME: u32 = 0x0000_1000;
    pub const RENAME_NEW_NAME: u32 = 0x0000_2000;
    pub const BASIC_INFO_CHANGE: u32 = 0x0000_8000;
    pub const HARD_LINK_CHANGE: u32 = 0x0001_0000;
    pub const CLOSE: u32 = 0x8000_0000;

    pub const NAME_CHANGES: u32 =
        FILE_CREATE | FILE_DELETE | RENAME_OLD_NAME | RENAME_NEW_NAME | HARD_LINK_CHANGE;
    /// Size changes are wanted too, but only once per close.
    pub const WANTED: u32 = NAME_CHANGES | BASIC_INFO_CHANGE | DATA_EXTEND | DATA_TRUNCATION;
}

pub struct Volume {
    handle: HANDLE,
    pub drive: u8,
}

unsafe impl Send for Volume {}

impl Drop for Volume {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Journal {
    pub id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
}

#[derive(Debug, Clone)]
pub struct UsnRecord {
    pub frn: u64,
    pub parent: u64,
    pub usn: i64,
    pub reason: u32,
    pub attrs: u32,
    /// Raw UTF-16: may hold unpaired surrogates.
    pub name: Vec<u16>,
}

#[derive(Debug)]
pub enum ReadError {
    /// Our position was overwritten or the journal was recreated:
    /// re-enumerate the volume.
    Lost,
    Io(io::Error),
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        ReadError::Io(e)
    }
}

impl Volume {
    pub fn open(drive: u8) -> io::Result<Volume> {
        let path = wide(&format!("\\\\.\\{}:", (b'A' + drive) as char));
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Volume { handle, drive })
    }

    pub fn raw(&self) -> HANDLE {
        self.handle
    }

    fn ioctl<I>(&self, code: u32, input: &I, out: &mut [u8]) -> Result<usize, u32> {
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                code,
                input as *const I as *const _,
                std::mem::size_of::<I>() as u32,
                out.as_mut_ptr() as *mut _,
                out.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(unsafe { GetLastError() })
        } else {
            Ok(returned as usize)
        }
    }

    pub fn journal(&self) -> io::Result<Journal> {
        let mut out = [0u8; std::mem::size_of::<USN_JOURNAL_DATA_V0>()];
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_QUERY_USN_JOURNAL,
                std::ptr::null(),
                0,
                out.as_mut_ptr() as *mut _,
                out.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let d: USN_JOURNAL_DATA_V0 = unsafe { std::ptr::read_unaligned(out.as_ptr() as *const _) };
        Ok(Journal { id: d.UsnJournalID, first_usn: d.FirstUsn, next_usn: d.NextUsn })
    }

    /// Read journal records after `start`. Never waits for new records.
    /// Returns the USN to continue from and the records read (may be empty).
    pub fn read_journal(
        &self,
        journal: &Journal,
        start: i64,
        buf: &mut [u8],
    ) -> Result<(i64, Vec<UsnRecord>), ReadError> {
        let input = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: start,
            ReasonMask: reason::WANTED | reason::CLOSE,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal.id,
        };
        match self.ioctl(FSCTL_READ_USN_JOURNAL, &input, buf) {
            Ok(n) => Ok(parse_records(&buf[..n])),
            Err(ERROR_JOURNAL_ENTRY_DELETED)
            | Err(ERROR_JOURNAL_NOT_ACTIVE)
            | Err(ERROR_JOURNAL_DELETE_IN_PROGRESS) => Err(ReadError::Lost),
            Err(code) => Err(ReadError::Io(io::Error::from_raw_os_error(code as i32))),
        }
    }

    /// One page of FSCTL_ENUM_USN_DATA (every file record on the volume, in
    /// MFT order). Start with `start = 0`; `None` when finished.
    pub fn enum_page(
        &self,
        start: u64,
        high_usn: i64,
        buf: &mut [u8],
    ) -> io::Result<Option<(u64, Vec<UsnRecord>)>> {
        let input = MFT_ENUM_DATA_V0 { StartFileReferenceNumber: start, LowUsn: 0, HighUsn: high_usn };
        match self.ioctl(FSCTL_ENUM_USN_DATA, &input, buf) {
            Ok(n) => {
                let (next, recs) = parse_records(&buf[..n]);
                Ok(Some((next as u64, recs)))
            }
            Err(ERROR_HANDLE_EOF) => Ok(None),
            Err(code) => Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
}

/// Output of both ioctls: an 8-byte continuation value, then USN_RECORD_V2s.
/// Defensive: a malformed length ends parsing instead of reading past `buf`.
fn parse_records(buf: &[u8]) -> (i64, Vec<UsnRecord>) {
    let rd_u16 = |o: usize| u16::from_le_bytes([buf[o], buf[o + 1]]);
    let rd_u32 = |o: usize| u32::from_le_bytes(buf[o..o + 4].try_into().unwrap());
    let rd_u64 = |o: usize| u64::from_le_bytes(buf[o..o + 8].try_into().unwrap());
    if buf.len() < 8 {
        return (0, Vec::new());
    }
    let next = rd_u64(0) as i64;
    let mut out = Vec::new();
    let mut off = 8;
    while off + 60 <= buf.len() {
        let len = rd_u32(off) as usize;
        if len < 60 || off + len > buf.len() {
            break;
        }
        let major = rd_u16(off + 4);
        if major == 2 {
            let name_len = rd_u16(off + 56) as usize;
            let name_off = rd_u16(off + 58) as usize;
            if name_off + name_len <= len {
                let name = buf[off + name_off..off + name_off + name_len]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                out.push(UsnRecord {
                    frn: rd_u64(off + 8),
                    parent: rd_u64(off + 16),
                    usn: rd_u64(off + 24) as i64,
                    reason: rd_u32(off + 40),
                    attrs: rd_u32(off + 52),
                    name,
                });
            }
        }
        off += len;
    }
    (next, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(frn: u64, parent: u64, name: &str) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let len = (60 + name.len() + 7) & !7;
        let mut r = vec![0u8; len];
        r[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        r[4..6].copy_from_slice(&2u16.to_le_bytes());
        r[8..16].copy_from_slice(&frn.to_le_bytes());
        r[16..24].copy_from_slice(&parent.to_le_bytes());
        r[40..44].copy_from_slice(&reason::FILE_CREATE.to_le_bytes());
        r[52..56].copy_from_slice(&0x20u32.to_le_bytes());
        r[56..58].copy_from_slice(&(name.len() as u16).to_le_bytes());
        r[58..60].copy_from_slice(&60u16.to_le_bytes());
        r[60..60 + name.len()].copy_from_slice(&name);
        r
    }

    #[test]
    fn parses_records_and_stops_on_garbage() {
        let mut buf = 77i64.to_le_bytes().to_vec();
        buf.extend(record(5, 1, "가정통신문.hwp"));
        buf.extend(record(6, 5, "a"));
        buf.extend([0xFF; 20]); // truncated junk
        let (next, recs) = parse_records(&buf);
        assert_eq!(next, 77);
        assert_eq!(recs.len(), 2);
        assert_eq!(String::from_utf16(&recs[0].name).unwrap(), "가정통신문.hwp");
        assert_eq!((recs[1].frn, recs[1].parent), (6, 5));
    }
}
