//! Size, time and attributes of a folder's children, by file number.
//!
//! FSCTL_ENUM_USN_DATA gives names but no size or time. Codex recommended a
//! folder walk as the stable baseline (QUERY_FILE_LAYOUT only after real
//! verification). Opening each folder by its file number and asking for
//! FileIdBothDirectoryInfo returns every child's FileId, so results go
//! straight into the FRN table with no name matching.

use crate::wide;
use std::io;
use std::mem::offset_of;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_BACKUP_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, GetFileInformationByHandleEx,
    OpenFileById, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_BOTH_DIR_INFO, FILE_ID_DESCRIPTOR,
    FILE_ID_DESCRIPTOR_0, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, SYNCHRONIZE,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Let this process read folders whose ACL would refuse it (the service
/// runs as SYSTEM or an admin; the privilege exists but starts disabled).
pub fn enable_backup_privilege() -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) == 0 {
            return false;
        }
        let mut luid = LUID { LowPart: 0, HighPart: 0 };
        let ok = LookupPrivilegeValueW(std::ptr::null(), SE_BACKUP_NAME, &mut luid) != 0 && {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
            };
            AdjustTokenPrivileges(token, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut()) != 0
                && GetLastError() == 0
        };
        CloseHandle(token);
        ok
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// A handle on the volume's root folder: OpenFileById needs any handle on
/// the same volume as a hint.
pub struct VolumeHint(Handle);

impl VolumeHint {
    pub fn open(drive: u8) -> io::Result<VolumeHint> {
        let root = wide(&format!("{}:\\", (b'A' + drive) as char));
        let h = unsafe {
            CreateFileW(
                root.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(VolumeHint(Handle(h)))
    }
}

unsafe impl Send for VolumeHint {}

impl VolumeHint {
    pub(crate) fn raw(&self) -> HANDLE {
        self.0 .0
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ChildInfo {
    pub frn: u64,
    pub size: u64,
    /// FILETIME (100 ns since 1601).
    pub mtime: u64,
    pub attrs: u32,
}

/// Reusable 8-byte aligned buffer.
pub struct DirBuf(Vec<u64>);

impl Default for DirBuf {
    fn default() -> Self {
        DirBuf(vec![0u64; 64 * 1024 / 8])
    }
}

/// List the children of folder `dir_frn`. Appends to `out`.
pub fn list_children(
    hint: &VolumeHint,
    dir_frn: u64,
    buf: &mut DirBuf,
    out: &mut Vec<ChildInfo>,
) -> io::Result<()> {
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: 0, // FileIdType
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: dir_frn as i64 },
    };
    let h = unsafe {
        OpenFileById(
            hint.0 .0,
            &desc,
            FILE_LIST_DIRECTORY | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let h = Handle(h);
    let bytes = buf.0.len() * 8;
    let mut class = FileIdBothDirectoryRestartInfo;
    loop {
        let ok = unsafe {
            GetFileInformationByHandleEx(h.0, class, buf.0.as_mut_ptr() as *mut _, bytes as u32)
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_FILES {
                return Ok(());
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        class = FileIdBothDirectoryInfo;
        let raw = unsafe { std::slice::from_raw_parts(buf.0.as_ptr() as *const u8, bytes) };
        parse_entries(raw, out);
    }
}

fn parse_entries(raw: &[u8], out: &mut Vec<ChildInfo>) {
    let name_at = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    let rd_u32 = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap());
    let rd_u64 = |o: usize| u64::from_le_bytes(raw[o..o + 8].try_into().unwrap());
    let mut off = 0usize;
    loop {
        if off + name_at > raw.len() {
            return;
        }
        let next = rd_u32(off + offset_of!(FILE_ID_BOTH_DIR_INFO, NextEntryOffset)) as usize;
        let name_len = rd_u32(off + offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength)) as usize;
        let name_end = off + name_at + name_len;
        if name_end > raw.len() {
            return;
        }
        let name = &raw[off + name_at..name_end];
        let is_dot = name == [b'.', 0] || name == [b'.', 0, b'.', 0];
        if !is_dot {
            out.push(ChildInfo {
                frn: rd_u64(off + offset_of!(FILE_ID_BOTH_DIR_INFO, FileId)),
                size: rd_u64(off + offset_of!(FILE_ID_BOTH_DIR_INFO, EndOfFile)),
                mtime: rd_u64(off + offset_of!(FILE_ID_BOTH_DIR_INFO, LastWriteTime)),
                attrs: rd_u32(off + offset_of!(FILE_ID_BOTH_DIR_INFO, FileAttributes)),
            });
        }
        if next == 0 {
            return;
        }
        off += next;
    }
}
