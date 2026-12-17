//! Which drives exist and how to index each one.
//!
//! Measured on this PC: G: and H: (Google Drive) report FAT32, W: (NAVER
//! WORKS) reports NTFS with a 1 PB size. So "NTFS" alone does not mean "we
//! can read its USN journal": a drive is `LocalNtfs` only when it is a fixed
//! disk, NTFS, and supports USN journals; everything else is scanned by
//! listing folders in an isolated child process.
//!
//! On some PCs NAVER WORKS Drive reports itself as a *fixed* NTFS disk with
//! USN support, and the service then failed on it ("W: 오류"). Its device is
//! `\Device\{GUID}#0#0#0` and it has no persistent ACLs, while every real
//! partition is `\Device\HarddiskVolumeN` (or a dynamic-disk volume). So a
//! drive must also be backed by a disk volume to count as `LocalNtfs`.

use crate::{from_wide, wide};
use std::sync::mpsc;
use std::time::Duration;
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, QueryDosDeviceW};
use windows_sys::Win32::System::SystemServices::{FILE_PERSISTENT_ACLS, FILE_SUPPORTS_USN_JOURNAL};

const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_REMOVABLE: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    /// Fixed NTFS disk with USN journal: indexed by the service.
    LocalNtfs,
    /// Anything else we can list: cloud virtual drives, FAT/exFAT, network.
    Listed,
    /// Did not answer in time; retried later, never blocks anything.
    NoAnswer,
}

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub drive: u8,
    pub kind: DriveKind,
    pub fs: String,
    pub label: String,
    pub drive_type: u32,
}

impl DriveInfo {
    pub fn letter(&self) -> char {
        (b'A' + self.drive) as char
    }
    pub fn is_removable(&self) -> bool {
        self.drive_type == DRIVE_REMOVABLE
    }
    pub fn is_network(&self) -> bool {
        self.drive_type == DRIVE_REMOTE
    }
}

/// Bitmask of present drive letters (bit 0 = A:). Never blocks.
pub fn present_mask() -> u32 {
    unsafe { GetLogicalDrives() }
}

/// Describe one drive. Each query runs on its own thread with `deadline`:
/// GetVolumeInformationW on a cloud drive whose sync app is stuck can block
/// indefinitely, and then that thread is simply abandoned.
pub fn describe(drive: u8, deadline: Duration) -> DriveInfo {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(format!("drive-info-{}", (b'A' + drive) as char))
        .spawn(move || {
            let _ = tx.send(describe_blocking(drive));
        })
        .ok();
    rx.recv_timeout(deadline).unwrap_or(DriveInfo {
        drive,
        kind: DriveKind::NoAnswer,
        fs: String::new(),
        label: String::new(),
        drive_type: 0,
    })
}

fn describe_blocking(drive: u8) -> DriveInfo {
    let root = wide(&format!("{}:\\", (b'A' + drive) as char));
    let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    let mut flags = 0u32;
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    } != 0;
    let fs = if ok { from_wide(&fs) } else { String::new() };
    let kind = if ok
        && drive_type == DRIVE_FIXED
        && fs.eq_ignore_ascii_case("NTFS")
        && flags & FILE_SUPPORTS_USN_JOURNAL != 0
        && flags & FILE_PERSISTENT_ACLS != 0
        && is_disk_volume(&device(drive))
    {
        DriveKind::LocalNtfs
    } else {
        DriveKind::Listed
    };
    DriveInfo { drive, kind, fs, label: from_wide(&label), drive_type }
}

/// The NT device behind a drive letter, e.g. `\Device\HarddiskVolume3`.
fn device(drive: u8) -> String {
    let name = wide(&format!("{}:", (b'A' + drive) as char));
    let mut buf = [0u16; 1024];
    let n = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 { String::new() } else { from_wide(&buf) }
}

/// True for partitions on real disks (basic or dynamic), false for virtual
/// file-system drivers such as cloud drives.
fn is_disk_volume(device: &str) -> bool {
    let d = device.to_ascii_lowercase();
    d.starts_with(r"\device\harddiskvolume") || d.starts_with(r"\device\harddiskdmvolumes\")
}

#[cfg(test)]
mod tests {
    use super::is_disk_volume;

    #[test]
    fn only_disk_volumes_count_as_local() {
        assert!(is_disk_volume(r"\Device\HarddiskVolume3"));
        assert!(is_disk_volume(r"\Device\HarddiskDmVolumes\PC0Dg0\Volume1"));
        assert!(!is_disk_volume(r"\Device\{0B2FE29C-E310-47F3-03BB-83EAB5040000}#0#0#0"));
        assert!(!is_disk_volume(r"\Device\Volume{042dcf0d-1a89-3c45-87b7-1a3469d2a54b}"));
        assert!(!is_disk_volume(""));
    }
}

/// All present drives, described in parallel within `deadline`.
pub fn list(deadline: Duration) -> Vec<DriveInfo> {
    let mask = present_mask();
    let handles: Vec<_> = (0..26u8)
        .filter(|d| mask & (1 << d) != 0)
        .map(|d| std::thread::spawn(move || describe(d, deadline)))
        .collect();
    handles.into_iter().filter_map(|h| h.join().ok()).collect()
}
