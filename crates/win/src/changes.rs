//! Turn raw USN records into index changes (design §5).
//!
//! Records are collected per file for a short window (250-500 ms), then each
//! file yields at most one change. AhnLab-style log floods become one Meta
//! per file per window instead of thousands of records. Size and time are
//! not in USN records, so they are read by file number at drain time.

use crate::dirinfo::VolumeHint;
use crate::ntfs::item_flags;
use crate::usn::{reason, UsnRecord};
use qfind_core::segment::filetime_to_secs;
use qfind_core::volume::Change;
use std::collections::HashMap;
use std::io;
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FileBasicInfo, FileStandardInfo, GetFileInformationByHandleEx, OpenFileById,
    FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR,
    FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO,
};

#[derive(Debug, Clone, Copy)]
pub struct Details {
    pub size: u64,
    pub mtime: u32,
    pub attrs: u32,
}

/// Current size/time/attributes of a file by its number. Opens with read-
/// attributes only and every share mode, so it never blocks other programs.
pub fn query_by_id(hint: &VolumeHint, frn: u64) -> io::Result<Details> {
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: 0,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: frn as i64 },
    };
    unsafe {
        let h = OpenFileById(
            hint.raw(),
            &desc,
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        );
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut basic: FILE_BASIC_INFO = std::mem::zeroed();
        let mut std_info: FILE_STANDARD_INFO = std::mem::zeroed();
        let ok = GetFileInformationByHandleEx(
            h,
            FileBasicInfo,
            &mut basic as *mut _ as *mut _,
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                h,
                FileStandardInfo,
                &mut std_info as *mut _ as *mut _,
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            ) != 0;
        let err = io::Error::last_os_error();
        CloseHandle(h);
        if !ok {
            return Err(err);
        }
        let size = if std_info.Directory != 0 { 0 } else { std_info.EndOfFile.max(0) as u64 };
        Ok(Details {
            size,
            mtime: filetime_to_secs(basic.LastWriteTime.max(0) as u64),
            attrs: basic.FileAttributes,
        })
    }
}

#[derive(Default)]
struct Pending {
    reasons: u32,
    last: Option<UsnRecord>,
    /// Name and folder from the newest record that carried a new name.
    named: Option<UsnRecord>,
}

#[derive(Default)]
pub struct Coalescer {
    pending: HashMap<u64, Pending>,
}

impl Coalescer {
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn push(&mut self, r: UsnRecord) {
        let p = self.pending.entry(r.frn).or_default();
        p.reasons |= r.reason;
        // RENAME_OLD_NAME carries the name being left behind: never use it
        // as the file's name.
        if r.reason & (reason::FILE_CREATE | reason::RENAME_NEW_NAME | reason::HARD_LINK_CHANGE) != 0 {
            p.named = Some(r.clone());
        }
        p.last = Some(r);
    }

    /// Decide one change per file. `query` reads current size/time (real
    /// code: `query_by_id`); a file that vanished in the meantime is left
    /// for its own delete record.
    pub fn drain(&mut self, mut query: impl FnMut(u64) -> io::Result<Details>) -> Vec<Change> {
        let mut out = Vec::with_capacity(self.pending.len());
        for (frn, p) in self.pending.drain() {
            let Some(last) = p.last else { continue };
            if last.reason & reason::FILE_DELETE != 0 {
                // Always send it, even for a file created in this window:
                // during replay after enumeration the index may already
                // hold that file (Codex phase 3 #6). Unknown deletes are
                // ignored by the receiver.
                out.push(Change::Delete { frn });
                continue;
            }
            let renamed = p.reasons
                & (reason::FILE_CREATE
                    | reason::RENAME_OLD_NAME
                    | reason::RENAME_NEW_NAME
                    | reason::HARD_LINK_CHANGE)
                != 0;
            let Ok(d) = query(frn) else { continue };
            match (renamed, p.named) {
                (true, Some(n)) => out.push(Change::Upsert {
                    frn,
                    parent: n.parent,
                    name: String::from_utf16_lossy(&n.name),
                    flags: item_flags(d.attrs),
                    size: d.size,
                    mtime: d.mtime,
                }),
                // Only an old name seen (the new-name record is still to
                // come): wait for it.
                (true, None) => {}
                (false, _) => out.push(Change::Meta {
                    frn,
                    flags: item_flags(d.attrs),
                    size: d.size,
                    mtime: d.mtime,
                }),
            }
        }
        parents_first(out)
    }
}

/// Order changes so that an Upsert whose parent is also upserted in this
/// batch comes after that parent (new folder + its files in one window).
/// Otherwise the child would be applied while its parent is unknown and end
/// up without a path.
fn parents_first(changes: Vec<Change>) -> Vec<Change> {
    let pos: HashMap<u64, usize> = changes
        .iter()
        .enumerate()
        .filter_map(|(i, c)| match c {
            Change::Upsert { frn, .. } => Some((*frn, i)),
            _ => None,
        })
        .collect();
    let parent_of = |i: usize| match &changes[i] {
        Change::Upsert { parent, .. } => pos.get(parent).copied(),
        _ => None,
    };
    let mut done = vec![false; changes.len()];
    let mut order = Vec::with_capacity(changes.len());
    let mut chain = Vec::new();
    for start in 0..changes.len() {
        // Walk up to the first ancestor not yet emitted, then emit downward.
        // `chain.len()` bounds the walk, so a cycle in bad data cannot hang.
        let mut i = start;
        while !done[i] && chain.len() <= changes.len() {
            chain.push(i);
            done[i] = true;
            match parent_of(i) {
                Some(p) => i = p,
                None => break,
            }
        }
        order.extend(chain.drain(..).rev());
    }
    let mut slots: Vec<Option<Change>> = changes.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(frn: u64, parent: u64, reason: u32, name: &str) -> UsnRecord {
        UsnRecord { frn, parent, usn: 0, reason, attrs: 0x20, name: name.encode_utf16().collect() }
    }

    fn details(_: u64) -> io::Result<Details> {
        Ok(Details { size: 10, mtime: 5, attrs: 0x20 })
    }

    #[test]
    fn flood_becomes_one_meta() {
        let mut c = Coalescer::default();
        for _ in 0..1000 {
            c.push(rec(7, 5, reason::DATA_EXTEND, "neas.log"));
        }
        assert_eq!(c.drain(details), vec![Change::Meta { frn: 7, flags: 0, size: 10, mtime: 5 }]);
    }

    #[test]
    fn rename_uses_new_name_and_create_then_delete_is_delete() {
        let mut c = Coalescer::default();
        c.push(rec(8, 5, reason::RENAME_OLD_NAME, "old.txt"));
        c.push(rec(8, 6, reason::RENAME_NEW_NAME, "new.txt"));
        c.push(rec(8, 6, reason::RENAME_NEW_NAME | reason::CLOSE, "new.txt"));
        c.push(rec(9, 5, reason::FILE_CREATE, "tmp"));
        c.push(rec(9, 5, reason::FILE_DELETE | reason::CLOSE, "tmp"));
        let mut out = c.drain(details);
        out.sort_by_key(|ch| match ch {
            Change::Upsert { frn, .. } | Change::Meta { frn, .. } | Change::Delete { frn } => *frn,
        });
        assert_eq!(
            out,
            vec![
                Change::Upsert { frn: 8, parent: 6, name: "new.txt".into(), flags: 0, size: 10, mtime: 5 },
                Change::Delete { frn: 9 },
            ]
        );
    }

    #[test]
    fn new_folders_come_before_their_files() {
        // c (file) in b in a, all new, pushed child-first; plus a temp file.
        let mut c = Coalescer::default();
        c.push(rec(30, 20, reason::FILE_CREATE, "c.txt"));
        c.push(rec(20, 10, reason::FILE_CREATE, "b"));
        c.push(rec(10, 5, reason::FILE_CREATE, "a"));
        c.push(rec(40, 5, reason::FILE_CREATE, "~tmp"));
        c.push(rec(40, 5, reason::FILE_DELETE | reason::CLOSE, "~tmp"));
        let out = c.drain(details);
        let frns: Vec<u64> = out
            .iter()
            .map(|ch| match ch {
                Change::Upsert { frn, .. } | Change::Meta { frn, .. } | Change::Delete { frn } => *frn,
            })
            .collect();
        // Parents before children; the temp file's delete is still sent.
        let pos = |f: u64| frns.iter().position(|&x| x == f).unwrap();
        assert!(pos(10) < pos(20) && pos(20) < pos(30));
        assert_eq!(frns.len(), 4);
    }

    #[test]
    fn only_old_name_waits() {
        let mut c = Coalescer::default();
        c.push(rec(8, 5, reason::RENAME_OLD_NAME, "old.txt"));
        assert!(c.drain(details).is_empty());
    }

    #[test]
    fn vanished_file_is_skipped() {
        let mut c = Coalescer::default();
        c.push(rec(8, 5, reason::DATA_EXTEND, "x"));
        assert!(c.drain(|_| Err(io::Error::from_raw_os_error(2))).is_empty());
    }
}
