//! Search over all segments: parallel linear scan, then sort (design §7).

use crate::query::{Query, Simple};
use crate::segment::{Segment, MAX_ITEMS, NONE};
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

/// One result: drive index in the top 5 bits, item index in the low 27.
/// Segments refuse to grow past MAX_ITEMS, so every live item fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Hit(pub u32);

impl Hit {
    pub const DRIVE_SHIFT: u32 = 27;

    pub fn new(drive: u8, idx: u32) -> Option<Hit> {
        (drive < 26 && (idx as usize) < MAX_ITEMS)
            .then(|| Hit(((drive as u32) << Self::DRIVE_SHIFT) | idx))
    }
    pub fn drive(self) -> u8 {
        (self.0 >> Self::DRIVE_SHIFT) as u8
    }
    pub fn idx(self) -> u32 {
        self.0 & ((1 << Self::DRIVE_SHIFT) - 1)
    }
}

const _: () = assert!(MAX_ITEMS == 1 << Hit::DRIVE_SHIFT);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortBy {
    #[default]
    Name,
    Path,
    Size,
    Modified,
}

/// All drives. A segment always sits in the slot of its own drive.
pub struct Index {
    segs: Vec<Option<Segment>>,
    generations: [u64;26],
}

impl Default for Index {
    fn default() -> Self {
        Index { generations:[0;26], segs: (0..26).map(|_| None).collect() }
    }
}

impl Index {
    pub fn seg(&self, drive: u8) -> Option<&Segment> {
        self.segs.get(drive as usize)?.as_ref()
    }

    pub fn seg_mut(&mut self, drive: u8) -> Option<&mut Segment> {
        self.segs.get_mut(drive as usize)?.as_mut()
    }

    /// Install a segment in its drive's slot, returning the one it replaces
    /// (drop that outside any lock: freeing 100 MB takes time).
    pub fn put(&mut self, seg: Segment) -> Option<Segment> {
        let slot = seg.drive as usize;
        self.generations[slot]+=1;
        self.segs[slot].replace(seg)
    }

    /// Slot numbers can refer to unrelated items after replacing a snapshot.
    pub fn generation(&self, drive: u8) -> u64 { self.generations[drive as usize] }

    pub fn generations(&self)->[u64;26]{self.generations}

    pub fn take(&mut self, drive: u8) -> Option<Segment> {
        self.segs.get_mut(drive as usize)?.take()
    }

    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.segs.iter().flatten()
    }

    pub fn live_count(&self) -> usize {
        self.segments().map(Segment::live_count).sum()
    }

    pub fn heap_bytes(&self) -> usize {
        self.segments().map(Segment::heap_bytes).sum()
    }
}

const CHUNK: usize = 32 * 1024;
/// Re-check the cancel flag this often inside a chunk: path terms can make
/// each item cost a microsecond or more.
const CANCEL_STRIDE: u32 = 2048;

#[derive(Debug, PartialEq, Eq)]
pub struct Cancelled;

/// Find every live item matching `q` on the drives in `drive_mask`
/// (bit n = drive n). Checks `cancel` while scanning so a new keystroke can
/// abandon an old search within about a millisecond. Callers must still tag
/// requests with an id and drop stale answers: a search may finish just
/// before its cancel arrives.
pub fn search(
    index: &Index,
    q: &Query,
    drive_mask: u32,
    cancel: &AtomicBool,
) -> Result<Vec<Hit>, Cancelled> {
    if q.is_empty() {
        let segments = || index.segments().filter(|s| drive_mask & (1 << s.drive) != 0);
        let mut hits = Vec::with_capacity(segments().map(Segment::live_count).sum());
        for seg in segments() {
            let drive = u32::from(seg.drive) << Hit::DRIVE_SHIFT;
            for start in (0..seg.len() as u32).step_by(CANCEL_STRIDE as usize) {
                if cancel.load(AtomicOrdering::Relaxed) { return Err(Cancelled); }
                let end = (start + CANCEL_STRIDE).min(seg.len() as u32);
                if seg.len() == seg.live_count() {
                    hits.extend((start..end).map(|i| Hit(drive | i)));
                } else {
                    hits.extend((start..end).filter(|&i| seg.is_live(i)).map(|i| Hit(drive | i)));
                }
            }
        }
        return if cancel.load(AtomicOrdering::Relaxed) { Err(Cancelled) } else { Ok(hits) };
    }
    let jobs: Vec<(&Segment, usize)> = index
        .segments()
        .filter(|s| drive_mask & (1 << s.drive) != 0)
        .flat_map(|s| (0..s.len()).step_by(CHUNK).map(move |start| (s, start)))
        .collect();
    let simple = q.simple();
    let parts: Vec<Option<Vec<Hit>>> = jobs
        .par_iter()
        .map(|&(seg, start)| match simple {
            Some(Simple::Name(p)) => scan_chunk(seg, start, cancel, |i| p.matches_item(seg, i)),
            Some(Simple::Ext(e)) => scan_chunk(seg, start, cancel, |i| !seg.is_dir(i) && seg.folded(i).ends_with(e)),
            Some(Simple::Range(true, r)) => scan_chunk(seg, start, cancel, |i| {
                let v = u64::from(seg.mtime(i));
                v != 0 && r.contains(&v)
            }),
            Some(Simple::Range(false, r)) => scan_chunk(seg, start, cancel, |i| {
                let v = seg.size(i);
                v != 0 && r.contains(&v)
            }),
            None => scan_chunk(seg, start, cancel, |i| q.matches(seg, i)),
        })
        .collect();
    if cancel.load(AtomicOrdering::Relaxed) {
        return Err(Cancelled);
    }
    let total = parts.iter().flatten().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for p in parts {
        if cancel.load(AtomicOrdering::Relaxed) {
            return Err(Cancelled);
        }
        out.extend(p.ok_or(Cancelled)?);
    }
    Ok(out)
}

fn scan_chunk(seg: &Segment, start: usize, cancel: &AtomicBool, matches: impl Fn(u32) -> bool) -> Option<Vec<Hit>> {
    let end = (start + CHUNK).min(seg.len()) as u32;
    let drive = u32::from(seg.drive) << Hit::DRIVE_SHIFT;
    let mut found = Vec::new();
    let mut i = start as u32;
    while i < end {
        if cancel.load(AtomicOrdering::Relaxed) { return None; }
        let stop = (i + CANCEL_STRIDE).min(end);
        for idx in i..stop {
            if seg.is_live(idx) && matches(idx) {
                found.push(Hit(drive | idx));
            }
        }
        i = stop;
    }
    Some(found)
}

/// Sort results in place. Folders come before files in every order, as in
/// Explorer; equal keys fall back to the hit itself so order is stable
/// between runs.
pub fn sort(index: &Index, hits: &mut [Hit], by: SortBy, descending: bool) {
    sort_inner(index, hits, by, descending, || {});
}

/// A cancelled sort can leave the slice partially reordered.
pub fn sort_cancellable(
    index: &Index, hits: &mut [Hit], by: SortBy, descending: bool, cancel: &AtomicBool,
) -> Result<(), Cancelled> {
    during_sort(cancel, |poll| sort_inner(index, hits, by, descending, || poll.check()))
}

struct StopSort;

#[cold]
#[inline(never)]
fn stop_sort() -> ! {
    std::panic::resume_unwind(Box::new(StopSort))
}

pub struct SortCancel<'a>(&'a AtomicBool);

impl SortCancel<'_> {
    #[inline]
    pub fn check(&self) {
        if self.0.load(AtomicOrdering::Relaxed) {
            stop_sort();
        }
    }
}

/// Sort comparators cannot return an error. Unwind without running the panic
/// hook, and only catch this private sentinel. Rayon joins its tasks first.
pub fn during_sort(cancel: &AtomicBool, sort: impl FnOnce(&SortCancel<'_>)) -> Result<(), Cancelled> {
    let poll = SortCancel(cancel);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        poll.check();
        sort(&poll);
        poll.check();
    })) {
        Ok(()) => Ok(()),
        Err(e) if e.is::<StopSort>() => Err(Cancelled),
        Err(e) => std::panic::resume_unwind(e),
    }
}

fn sort_inner(index: &Index, hits: &mut [Hit], by: SortBy, descending: bool, poll: impl Fn() + Sync) {
    fn name(a: &Segment, i: u32, b: &Segment, j: u32) -> Ordering {
        a.folded(i).cmp(b.folded(j))
    }
    match by {
        SortBy::Path => sort_by_path(index, hits, descending, poll),
        SortBy::Name => sort_by(index, hits, descending, poll, name),
        SortBy::Size => sort_by(index, hits, descending, poll, |a, i, b, j| {
            a.size(i).cmp(&b.size(j)).then_with(|| name(a, i, b, j))
        }),
        SortBy::Modified => sort_by(index, hits, descending, poll, |a, i, b, j| {
            a.mtime(i).cmp(&b.mtime(j)).then_with(|| name(a, i, b, j))
        }),
    }
}

fn sort_by(index: &Index, hits: &mut [Hit], descending: bool, poll: impl Fn() + Sync,
    primary: impl Fn(&Segment, u32, &Segment, u32) -> Ordering + Sync,
) {
    let seg = |h: Hit| index.seg(h.drive()).expect("hit on a missing drive");
    let cmp = |a: &Hit, b: &Hit| -> Ordering {
        poll();
        let (a, b) = (*a, *b);
        let (sa, sb) = (seg(a), seg(b));
        let (ia, ib) = (a.idx(), b.idx());
        sb.is_dir(ib).cmp(&sa.is_dir(ia)).then_with(|| {
            let primary = primary(sa, ia, sb, ib);
            if descending { primary.reverse() } else { primary }
        }).then(a.cmp(&b))
    };
    hits.par_sort_unstable_by(cmp);
}

/// Path order = containing folder's path, then name. Building a path inside
/// the comparator costs ~80M allocations for 2M items (measured 2.7 s), so
/// rank the distinct parent folders once and sort by integer keys.
fn sort_by_path(index: &Index, hits: &mut [Hit], descending: bool, poll: impl Fn() + Sync) {
    let parent_of = |h: Hit| {
        let s = index.seg(h.drive()).expect("hit on a missing drive");
        (h.drive(), s.parent(h.idx()))
    };
    let mut parents = Vec::new();
    if index.segments().map(Segment::len).sum::<usize>() <= hits.len() * 16 {
        let mut seen: [Vec<u64>; 26] = std::array::from_fn(|_| Vec::new());
        for chunk in hits.chunks(CANCEL_STRIDE as usize) {
            poll();
            for &h in chunk {
                let s = index.seg(h.drive()).expect("drive");
                let p = s.parent(h.idx());
                let i = if p == NONE { s.len() } else { p as usize };
                if p != NONE && i >= s.len() {
                    // Corrupt parent chains still sort using the broken-path key.
                    parents.push((h.drive(), p));
                    continue;
                }
                let bits = &mut seen[h.drive() as usize];
                if bits.is_empty() { bits.resize(s.len() / 64 + 1, 0); }
                let mask = 1u64 << (i % 64);
                if bits[i / 64] & mask == 0 {
                    bits[i / 64] |= mask;
                    parents.push((h.drive(), p));
                }
            }
        }
    } else {
        parents.reserve_exact(hits.len());
        for chunk in hits.chunks(CANCEL_STRIDE as usize) {
            poll();
            parents.extend(chunk.iter().map(|&h| parent_of(h)));
        }
        parents.par_sort_unstable_by(|a, b| { poll(); a.cmp(b) });
        parents.dedup_by(|a, b| { poll(); a == b });
    }
    let mut paths = Vec::with_capacity(parents.len() * 96);
    let mut keyed = Vec::with_capacity(parents.len());
    for (d, p) in parents {
        poll();
        let s = index.seg(d).expect("drive");
        let start = paths.len();
        if p == NONE {
            paths.extend([s.drive_letter().to_ascii_lowercase() as u8, b':']);
        } else if !s.append_folded_path(p, &mut paths) {
            paths.extend_from_slice("\u{10FFFF}".as_bytes());
        }
        keyed.push((start..paths.len(), (d, p)));
    }
    keyed.par_sort_unstable_by(|a, b| { poll(); paths[a.0.clone()].cmp(&paths[b.0.clone()]) });
    // Folders spelled the same (two parents with one folded path) share a rank.
    let mut rank: HashMap<(u8, u32), u32> = HashMap::with_capacity(keyed.len());
    let mut r = 0u32;
    for i in 0..keyed.len() {
        if i % CANCEL_STRIDE as usize == 0 { poll(); }
        if i > 0 && paths[keyed[i].0.clone()] != paths[keyed[i - 1].0.clone()] {
            r += 1;
        }
        rank.insert(keyed[i].1, r);
    }
    drop((keyed, paths));
    let pack_kind = r < 1 << 31;
    let mut keys: Vec<(u32, Hit)> = hits.par_iter().map(|&h| {
        poll();
        let mut r = rank[&parent_of(h)];
        if pack_kind {
            if descending { r ^= (1 << 31) - 1; }
            if !index.seg(h.drive()).unwrap().is_dir(h.idx()) { r |= 1 << 31; }
        }
        (r, h)
    }).collect();
    drop(rank);
    keys.par_sort_unstable_by(|a, b| {
        poll();
        let name = || {
            let (sa, sb) = (index.seg(a.1.drive()).unwrap(), index.seg(b.1.drive()).unwrap());
            let ord = sa.folded(a.1.idx()).cmp(sb.folded(b.1.idx()));
            if descending { ord.reverse() } else { ord }
        };
        let ord = if pack_kind {
            a.0.cmp(&b.0)
        } else {
            let (sa, sb) = (index.seg(a.1.drive()).unwrap(), index.seg(b.1.drive()).unwrap());
            sb.is_dir(b.1.idx()).cmp(&sa.is_dir(a.1.idx())).then_with(|| {
                if descending { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) }
            })
        };
        ord.then_with(name).then(a.1.cmp(&b.1))
    });
    for (i, (slot, (_, h))) in hits.iter_mut().zip(keys).enumerate() {
        if i % CANCEL_STRIDE as usize == 0 { poll(); }
        *slot = h;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::flag;

    #[test]
    fn hit_packing_is_checked() {
        assert!(Hit::new(26, 0).is_none());
        assert!(Hit::new(0, MAX_ITEMS as u32).is_none());
        let h = Hit::new(25, MAX_ITEMS as u32 - 1).unwrap();
        assert_eq!((h.drive(), h.idx()), (25, MAX_ITEMS as u32 - 1));
    }

    #[test]
    fn path_sort_puts_folders_first_both_ways() {
        let mut s = Segment::new(2);
        let a = s.push("a", NONE, flag::DIR, 0, 0).unwrap();
        let z = s.push("z", NONE, flag::DIR, 0, 0).unwrap();
        let f1 = s.push("1.txt", a, 0, 0, 0).unwrap();
        let sub = s.push("sub", z, flag::DIR, 0, 0).unwrap();
        let mut idx = Index::default();
        idx.put(s);
        let mut hits: Vec<Hit> = [f1, sub, a, z].iter().map(|&i| Hit::new(2, i).unwrap()).collect();
        for desc in [false, true] {
            let mut expected = hits.clone();
            sort(&idx, &mut expected, SortBy::Path, desc);
            assert_eq!(sort_cancellable(&idx, &mut hits, SortBy::Path, desc, &AtomicBool::new(false)), Ok(()));
            assert_eq!(hits, expected);
            let firsts: Vec<bool> =
                hits.iter().map(|h| idx.seg(2).unwrap().is_dir(h.idx())).collect();
            assert_eq!(firsts, vec![true, true, true, false], "descending={desc}");
        }
    }

    #[test]
    fn cancellation_interrupts_parallel_comparison() {
        let cancel = AtomicBool::new(false);
        let mut values = (0..100_000).map(|i: u32| i.wrapping_mul(2654435761)).collect::<Vec<_>>();
        let start = std::sync::Barrier::new(2);
        let stop = std::sync::Barrier::new(2);
        let first = AtomicBool::new(true);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                cancel.store(true, AtomicOrdering::Relaxed);
                stop.wait();
            });
            let sorted = during_sort(&cancel, |poll| values.par_sort_unstable_by(|a, b| {
                if first.swap(false, AtomicOrdering::Relaxed) {
                    start.wait();
                    stop.wait();
                }
                poll.check();
                a.cmp(b)
            }));
            assert_eq!(sorted, Err(Cancelled));
        });
        let mut expected = (0..100_000).map(|i: u32| i.wrapping_mul(2654435761)).collect::<Vec<_>>();
        values.sort_unstable();
        expected.sort_unstable();
        assert_eq!(values, expected);
    }

    #[test]
    fn cancelled_search_reports_it() {
        let mut s = Segment::new(2);
        s.push("a", NONE, 0, 0, 0).unwrap();
        let mut idx = Index::default();
        idx.put(s);
        let cancel = AtomicBool::new(true);
        assert_eq!(search(&idx, &Query::parse("a"), u32::MAX, &cancel), Err(Cancelled));
    }
}
