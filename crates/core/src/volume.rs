//! A local NTFS volume's index: segment + file-number table, and the change
//! events that keep it current. The service and the app run the same
//! `apply` on the same events, so both copies stay identical.

use crate::segment::{PushError, Segment, NONE};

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
    item: Vec<u32>,
    seq: Vec<u16>,
}

impl FrnTable {
    pub fn get(&self, frn: u64) -> Option<u32> {
        let r = record_of(frn) as usize;
        let idx = *self.item.get(r)?;
        (idx != NONE && self.seq[r] == (frn >> 48) as u16).then_some(idx)
    }

    pub fn set(&mut self, frn: u64, idx: u32) {
        let r = record_of(frn) as usize;
        if r >= self.item.len() {
            // MFT records are dense; cap growth so a corrupt FRN cannot ask
            // for gigabytes.
            if r > 1 << 31 {
                return;
            }
            // Grow by 1/16, not doubling (see Segment::push).
            let extra = r + 1 - self.item.len();
            crate::segment::room(&mut self.item, extra);
            crate::segment::room(&mut self.seq, extra);
            self.item.resize(r + 1, NONE);
            self.seq.resize(r + 1, 0);
        }
        self.item[r] = idx;
        self.seq[r] = (frn >> 48) as u16;
    }

    pub fn remove(&mut self, frn: u64) {
        let r = record_of(frn) as usize;
        if r < self.item.len() && self.seq[r] == (frn >> 48) as u16 {
            self.item[r] = NONE;
        }
    }

    /// Every (full FRN, item) pair.
    pub fn entries(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.item
            .iter()
            .enumerate()
            .filter(|(_, &i)| i != NONE)
            .map(|(r, &i)| (((self.seq[r] as u64) << 48) | r as u64, i))
    }

    pub fn heap_bytes(&self) -> usize {
        self.item.capacity() * 4 + self.seq.capacity() * 2
    }

    pub(crate) fn raw(&self) -> (&[u32], &[u16]) {
        (&self.item, &self.seq)
    }

    pub(crate) fn from_raw(item: Vec<u32>, seq: Vec<u16>) -> Option<FrnTable> {
        (item.len() == seq.len()).then_some(FrnTable { item, seq })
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
}
