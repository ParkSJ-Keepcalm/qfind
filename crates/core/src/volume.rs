//! A local NTFS volume's index: segment + file-number table, and the change
//! events that keep it current. The service and the app run the same
//! `apply` on the same events, so both copies stay identical.

use crate::segment::{room, PushError, Segment, NONE};
use std::collections::HashMap;

/// MFT record 5 is the root folder of every NTFS volume.
pub const ROOT_RECORD: u64 = 5;
/// Root folder FRN: record 5, sequence 5.
pub const ROOT_FRN: u64 = (5 << 48) | ROOT_RECORD;

#[inline]
pub fn record_of(frn: u64) -> u64 {
    frn & 0x0000_FFFF_FFFF_FFFF
}

/// MFT record number -> item, with the sequence number to detect reuse:
/// when NTFS reuses a record for a new file the sequence changes, so a late
/// event for the old file cannot touch the new one (Codex #5).
#[derive(Default, Clone)]
pub struct FrnTable {
    rows: Vec<u32>,
    wide: HashMap<usize, (u32, u16)>,
}

impl FrnTable {
    const ITEM: u32 = 0xff_ffff;
    const WIDE: u32 = Self::ITEM;

    pub fn get(&self, frn: u64) -> Option<u32> {
        let (idx, seq) = self.entry(record_of(frn) as usize);
        (idx != NONE && seq == (frn >> 48) as u16).then_some(idx)
    }

    pub fn set(&mut self, frn: u64, idx: u32) {
        let r = record_of(frn) as usize;
        if r >= self.rows.len() {
            // Guard against a corrupt MFT record number.
            if r > 1 << 31 { return; }
            let extra = r + 1 - self.rows.len();
            room(&mut self.rows, extra);
            self.rows.resize(r + 1, NONE);
        }
        self.set_row(r, idx, (frn >> 48) as u16);
    }

    pub fn remove(&mut self, frn: u64) {
        let r = record_of(frn) as usize;
        if self.get(frn).is_some() {
            self.set_row(r, NONE, 0);
        }
    }

    fn set_row(&mut self, r: usize, idx: u32, seq: u16) {
        if self.rows[r] == Self::WIDE {
            self.wide.remove(&r);
        }
        self.rows[r] = if idx == NONE {
            NONE
        } else if idx < Self::ITEM && seq <= u8::MAX as u16 {
            (u32::from(seq) << 24) | idx
        } else {
            self.wide.insert(r, (idx, seq));
            Self::WIDE
        };
    }

    /// Every (full FRN, item) pair, in record order.
    pub fn entries(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        (0..self.len()).filter_map(|r| {
            let (i, seq) = self.entry(r);
            (i != NONE).then_some(((u64::from(seq) << 48) | r as u64, i))
        })
    }

    pub fn heap_bytes(&self) -> usize {
        self.rows.capacity() * 4 + self.wide.capacity() * std::mem::size_of::<(usize, (u32, u16))>()
    }

    pub(crate) fn len(&self) -> usize { self.rows.len() }

    pub(crate) fn entry(&self, r: usize) -> (u32, u16) {
        match self.rows.get(r).copied().unwrap_or(NONE) {
            NONE => (NONE, 0),
            Self::WIDE => self.wide[&r],
            row => (row & Self::ITEM, (row >> 24) as u16),
        }
    }

    pub(crate) fn from_v1(mut rows: Vec<u32>, mut seq: impl FnMut() -> Option<u16>, n: usize) -> Option<Self> {
        let mut table = Self::default();
        for (r, row) in rows.iter_mut().enumerate() {
            let seq = seq()?;
            if *row == NONE { continue; }
            if *row as usize >= n { return None; }
            if *row < Self::ITEM && seq <= u8::MAX as u16 {
                *row |= u32::from(seq) << 24;
            } else {
                table.wide.insert(r, (*row, seq));
                *row = Self::WIDE;
            }
        }
        table.rows = rows;
        Some(table)
    }
}

/// One change to a volume, after the service has coalesced USN records for
/// a file and looked up its current size and time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Create or update (name, folder, attributes, size, time).
    Upsert { frn: u64, parent: u64, name: String, flags: u8, size: u64, mtime: u32 },
    /// Only size/time/attributes changed (no rename/move).
    Meta { frn: u64, flags: u8, size: u64, mtime: u32 },
    Delete { frn: u64 },
}

#[derive(Default)]
pub struct Volume {
    pub seg: Segment,
    pub frns: FrnTable,
    /// Bumped whenever the segment is replaced wholesale (re-enumeration):
    /// results tagged with an older generation must be dropped (Codex #1).
    pub generation: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ApplyError {
    Segment(PushError),
    /// Event for a file we do not know (e.g. Meta before Upsert): ignored.
    Unknown,
}

impl Volume {
    pub fn new(seg: Segment, frns: FrnTable) -> Volume {
        Volume { seg, frns, generation: 0 }
    }

    pub fn apply(&mut self, c: &Change) -> Result<(), ApplyError> {
        apply_change(&mut self.seg, &mut self.frns, c)
    }
}

/// Apply one change to a segment and its FRN table held separately (the app
/// keeps segments inside its search Index).
pub fn apply_change(seg: &mut Segment, frns: &mut FrnTable, c: &Change) -> Result<(), ApplyError> {
    let parent_item = |frns: &FrnTable, parent: u64| {
        if record_of(parent) == ROOT_RECORD {
            NONE
        } else {
            frns.get(parent).unwrap_or(NONE)
        }
    };
    match c {
        Change::Upsert { frn, parent, name, flags, size, mtime } => {
            let p = parent_item(frns, *parent);
            match frns.get(*frn) {
                Some(idx) if seg.is_live(idx) => {
                    seg.rename(idx, name).map_err(ApplyError::Segment)?;
                    seg.set_parent(idx, p);
                    seg.set_meta(idx, *flags, *mtime);
                    seg.set_size(idx, *size);
                }
                _ => {
                    let idx = seg.push(name, p, *flags, *size, *mtime).map_err(ApplyError::Segment)?;
                    frns.set(*frn, idx);
                }
            }
            Ok(())
        }
        Change::Meta { frn, flags, size, mtime } => {
            let idx = frns.get(*frn).ok_or(ApplyError::Unknown)?;
            seg.set_meta(idx, *flags, *mtime);
            seg.set_size(idx, *size);
            Ok(())
        }
        Change::Delete { frn } => {
            let idx = frns.get(*frn).ok_or(ApplyError::Unknown)?;
            seg.delete(idx);
            frns.remove(*frn);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::flag;

    fn frn(rec: u64, seq: u64) -> u64 {
        (seq << 48) | rec
    }

    #[test]
    fn create_rename_move_delete() {
        let mut v = Volume::new(Segment::new(2), FrnTable::default());
        let up = |frn, parent, name: &str, flags| Change::Upsert {
            frn,
            parent,
            name: name.into(),
            flags,
            size: 0,
            mtime: 0,
        };
        v.apply(&up(frn(100, 1), ROOT_FRN, "Docs", flag::DIR)).unwrap();
        v.apply(&up(frn(101, 1), ROOT_FRN, "Old", flag::DIR)).unwrap();
        v.apply(&up(frn(200, 3), frn(100, 1), "a.txt", 0)).unwrap();
        let a = v.frns.get(frn(200, 3)).unwrap();
        assert_eq!(v.seg.display_path(a).unwrap(), "C:\\Docs\\a.txt");
        // Rename the folder: the child's path follows.
        v.apply(&up(frn(100, 1), ROOT_FRN, "학교문서", flag::DIR)).unwrap();
        assert_eq!(v.seg.display_path(a).unwrap(), "C:\\학교문서\\a.txt");
        // Move the file.
        v.apply(&up(frn(200, 3), frn(101, 1), "a.txt", 0)).unwrap();
        assert_eq!(v.seg.display_path(a).unwrap(), "C:\\Old\\a.txt");
        // Record 200 reused with a new sequence: a stale delete must not hit it.
        v.apply(&Change::Delete { frn: frn(200, 3) }).unwrap();
        v.apply(&up(frn(200, 4), ROOT_FRN, "new.txt", 0)).unwrap();
        assert_eq!(v.apply(&Change::Delete { frn: frn(200, 3) }), Err(ApplyError::Unknown));
        assert_eq!(v.seg.live_count(), 3);
    }

    #[test]
    fn wide_sizes_and_frns_survive_live_updates() {
        let mut v = Volume::new(Segment::new(2), FrnTable::default());
        let f = frn(100, u64::from(u16::MAX));
        let up = |name: &str, size| Change::Upsert {
            frn: f, parent: ROOT_FRN, name: name.into(), flags: 0, size, mtime: 0,
        };
        v.apply(&up("a", u64::MAX)).unwrap();
        let i = v.frns.get(f).unwrap();
        assert_eq!(v.seg.size(i), u64::MAX);
        for bytes in [0, u64::from(u32::MAX), 1 << 32, 12, 1 << 40] {
            v.apply(&Change::Meta { frn: f, flags: 0, size: bytes, mtime: 1 }).unwrap();
            assert_eq!(v.seg.size(i), bytes);
        }
        v.apply(&up("학교.PDF", 1 << 32)).unwrap();
        assert_eq!(v.frns.get(f), Some(i));
        assert_eq!(v.seg.display_name(i), "학교.PDF");
        v.apply(&Change::Delete { frn: f }).unwrap();
        assert!(!v.seg.is_live(i));
        assert!(v.frns.get(f).is_none());
        v.apply(&up("again", u64::MAX)).unwrap();
        assert_ne!(v.frns.get(f), Some(i));
    }
}
