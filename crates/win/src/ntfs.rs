//! Build a volume index for a local NTFS drive from FSCTL_ENUM_USN_DATA,
//! then fill size/time by listing folders. Elevated only (runs in the service).

use crate::dirinfo::{list_children, DirBuf, VolumeHint};
pub use crate::dirinfo::ChildInfo;
use crate::usn::{Journal, UsnRecord, Volume as RawVolume};
use qfind_core::segment::{flag, Segment, NONE};
use qfind_core::volume::{record_of, FrnTable, Volume, ROOT_FRN, ROOT_RECORD};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;
const ATTR_DIRECTORY: u32 = 0x10;

pub fn item_flags(attrs: u32) -> u8 {
    let mut f = 0;
    if attrs & ATTR_DIRECTORY != 0 {
        f |= flag::DIR;
    }
    if attrs & ATTR_HIDDEN != 0 {
        f |= flag::HIDDEN;
    }
    if attrs & ATTR_SYSTEM != 0 {
        f |= flag::SYSTEM;
    }
    f
}

pub struct Enumerated {
    pub vol: Volume,
    /// Journal position taken BEFORE enumeration: replay from here.
    pub journal: Journal,
    pub skipped: usize,
}

/// Enumerate every file record (names, folders, attributes; no size/time).
pub fn enumerate(raw: &RawVolume, cancel: &AtomicBool) -> io::Result<Enumerated> {
    let journal = raw.journal()?;
    let mut seg = Segment::new(raw.drive);
    let mut frns = FrnTable::default();
    let mut parents: Vec<u64> = Vec::new();
    let mut skipped = 0;
    let mut buf = vec![0u8; 1 << 20];
    let mut start = 0u64;
    while let Some((next, recs)) = raw.enum_page(start, journal.next_usn, &mut buf)? {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        for r in recs {
            add(&mut seg, &mut frns, &mut parents, &r, &mut skipped);
        }
        if next == start {
            break; // defensive: no progress
        }
        start = next;
    }
    // Second pass: parents can appear after their children in MFT order.
    for (idx, &pfrn) in parents.iter().enumerate() {
        let p = if record_of(pfrn) == ROOT_RECORD { NONE } else { frns.get(pfrn).unwrap_or(NONE) };
        if !seg.set_parent(idx as u32, p) {
            skipped += 1;
        }
    }
    seg.shrink_to_fit();
    Ok(Enumerated { vol: Volume::new(seg, frns), journal, skipped })
}

fn add(seg: &mut Segment, frns: &mut FrnTable, parents: &mut Vec<u64>, r: &UsnRecord, skipped: &mut usize) {
    if record_of(r.frn) == ROOT_RECORD {
        return;
    }
    let name = String::from_utf16_lossy(&r.name);
    match seg.push(&name, NONE, item_flags(r.attrs), 0, 0) {
        Ok(idx) => {
            frns.set(r.frn, idx);
            parents.push(r.parent);
        }
        Err(_) => *skipped += 1,
    }
}

#[derive(Debug, Default)]
pub struct FillReport {
    pub dirs: usize,
    pub dir_errors: usize,
    pub children: usize,
    pub matched: usize,
    pub unmatched: usize,
    pub first_error: Option<String>,
}

/// Fill size, modified time and attributes by listing each folder. Calls
/// `apply` with one batch per folder so the caller can take its write lock
/// briefly per batch instead of once for the whole walk (~2 min on C:).
///
/// `apply` gets one folder's children and returns how many it matched to
/// items; it resolves file numbers itself, under its own lock, because the
/// index may change while the walk runs.
pub fn fill_details(
    drive: u8,
    dirs: &[u64],
    cancel: &AtomicBool,
    mut apply: impl FnMut(&[ChildInfo]) -> usize,
) -> io::Result<FillReport> {
    let hint = VolumeHint::open(drive)?;
    let mut buf = DirBuf::default();
    let mut kids = Vec::new();
    let mut rep = FillReport::default();
    for &dir in dirs {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        kids.clear();
        match list_children(&hint, dir, &mut buf, &mut kids) {
            Ok(()) => rep.dirs += 1,
            Err(e) => {
                rep.dir_errors += 1;
                rep.first_error.get_or_insert_with(|| format!("{dir:x}: {e}"));
                continue;
            }
        }
        rep.children += kids.len();
        let matched = apply(&kids);
        rep.matched += matched;
        rep.unmatched += kids.len() - matched.min(kids.len());
    }
    Ok(rep)
}

/// Apply one folder's children to a volume; returns how many matched.
pub fn apply_children(vol: &mut Volume, kids: &[ChildInfo]) -> usize {
    let mut matched = 0;
    for k in kids {
        if let Some(idx) = vol.frns.get(k.frn) {
            vol.seg.set_size(idx, if k.attrs & ATTR_DIRECTORY != 0 { 0 } else { k.size });
            vol.seg.set_meta(idx, item_flags(k.attrs), qfind_core::segment::filetime_to_secs(k.mtime));
            matched += 1;
        }
    }
    matched
}

/// Folder FRNs of an enumerated volume, root first.
pub fn dir_frns(vol: &Volume) -> Vec<u64> {
    std::iter::once(ROOT_FRN)
        .chain(vol.frns.entries().filter(|&(_, i)| vol.seg.is_dir(i)).map(|(f, _)| f))
        .collect()
}
