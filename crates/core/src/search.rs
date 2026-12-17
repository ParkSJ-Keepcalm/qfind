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
    if hits.len() < 2 { return; }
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
    let drive = hits[0].drive();
    let single = hits.chunks(CANCEL_STRIDE as usize).all(|chunk| {
        poll();
        chunk.iter().all(|h| h.drive() == drive)
    });
    if single {
        let seg = index.seg(drive).expect("hit on a missing drive");
        let dir = seg.is_dir(hits[0].idx());
        let same_kind = hits.chunks(CANCEL_STRIDE as usize).all(|chunk| {
            poll();
            chunk.iter().all(|h| seg.is_dir(h.idx()) == dir)
        });
        sort_hits(hits, descending, poll, |_| seg, !same_kind, primary);
    } else {
        // Keep the 0.2.2 comparator here: routing multi-drive results through
        // sort_hits measured 10-15% slower on a real C:+G:+W: index.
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
}

fn sort_hits<'a>(hits: &mut [Hit], descending: bool, poll: impl Fn() + Sync,
    seg: impl Fn(Hit) -> &'a Segment + Sync, mixed_kinds: bool,
    primary: impl Fn(&Segment, u32, &Segment, u32) -> Ordering + Sync,
) {
    let cmp = |a: &Hit, b: &Hit| -> Ordering {
        poll();
        let (a, b) = (*a, *b);
        let (sa, sb) = (seg(a), seg(b));
        let (ia, ib) = (a.idx(), b.idx());
        let kind = if mixed_kinds { sb.is_dir(ib).cmp(&sa.is_dir(ia)) } else { Ordering::Equal };
        kind.then_with(|| {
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
    let groups = r as usize + 1;
    let min_hits_per_group = if index.segments().nth(1).is_none() { 4 } else { 16 };
    if hits.len() / groups >= min_hits_per_group {
        bucket_paths(index, hits, rank, groups, descending, poll);
        return;
    }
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

fn bucket_paths(
    index: &Index, hits: &mut [Hit], rank: HashMap<(u8, u32), u32>, groups: usize,
    descending: bool, poll: impl Fn() + Sync,
) {
    // Use direct lookup when parent IDs cover a small span. Other volumes
    // retain the sparse ranks without allocating a table per item.
    let mut spans = [(u32::MAX, 0); 26];
    let mut roots = [0; 26];
    for (&(d, p), &r) in &rank {
        if p == NONE { roots[d as usize] = r; }
        else {
            let (lo, hi) = &mut spans[d as usize];
            *lo = (*lo).min(p);
            *hi = (*hi).max(p);
        }
    }
    let span = |(lo, hi): (u32, u32)| hi.checked_sub(lo).map_or(0, |n| n as usize + 1);
    let dense = (spans.iter().copied().map(span).sum::<usize>() <= rank.len() * 4).then(|| {
        let mut tables: [Vec<u32>; 26] = std::array::from_fn(|d| vec![0; span(spans[d])]);
        for (&(d, p), &r) in &rank {
            if p != NONE { tables[d as usize][(p - spans[d as usize].0) as usize] = r; }
        }
        tables
    });
    let drive = hits[0].drive();
    let single = rank.keys().all(|&(d, _)| d == drive).then(|| index.seg(drive).unwrap());
    let order = |r: u32, dir| {
        let r = r as usize;
        let r = if descending { groups - 1 - r } else { r };
        r + if dir { 0 } else { groups }
    };
    let (mut ordered, ends) = if let (Some(seg), Some(tables)) = (single, &dense) {
        let d = drive as usize;
        let ranks = &tables[d];
        let (base, root) = (spans[d].0, roots[d]);
        distribute_paths(hits, groups * 2, &poll, |h| {
            let p = seg.parent(h.idx());
            let r = if p == NONE { root } else { ranks[(p - base) as usize] };
            order(r, seg.is_dir(h.idx()))
        })
    } else {
        distribute_paths(hits, groups * 2, &poll, |h| {
            let d = h.drive() as usize;
            let seg = index.seg(h.drive()).unwrap();
            let p = seg.parent(h.idx());
            let r = if let Some(tables) = &dense {
                if p == NONE { roots[d] } else { tables[d][(p - spans[d].0) as usize] }
            } else { rank[&(h.drive(), p)] };
            order(r, seg.is_dir(h.idx()))
        })
    };
    drop((rank, dense));
    let mut rest = ordered.as_mut_slice();
    let mut start = 0;
    let mut buckets = Vec::with_capacity(groups);
    for end in ends {
        let (slice, tail) = rest.split_at_mut(end - start);
        if slice.len() > 1 { buckets.push(slice); }
        rest = tail;
        start = end;
    }
    if let Some(seg) = single {
        buckets.into_par_iter().for_each(|slice| sort_path_bucket(slice, |_| seg, descending, &poll));
    } else {
        buckets.into_par_iter().for_each(|slice| sort_path_bucket(slice, |h| index.seg(h.drive()).unwrap(), descending, &poll));
    }
    for (dst, src) in hits.chunks_mut(CANCEL_STRIDE as usize).zip(ordered.chunks(CANCEL_STRIDE as usize)) {
        poll();
        dst.copy_from_slice(src);
    }
}

fn sort_path_bucket<'a>(hits: &mut [Hit], seg: impl Fn(Hit) -> &'a Segment + Sync, descending: bool, poll: impl Fn() + Sync) {
    hits.par_sort_unstable_by(|a, b| {
        poll();
        let (sa, sb) = (seg(*a), seg(*b));
        let ord = sa.folded(a.idx()).cmp(sb.folded(b.idx()));
        (if descending { ord.reverse() } else { ord }).then(a.cmp(b))
    });
}

fn distribute_paths(hits: &[Hit], groups: usize, poll: impl Fn(), bucket: impl Fn(Hit) -> usize) -> (Vec<Hit>, Vec<usize>) {
    let mut ends = vec![0; groups];
    for chunk in hits.chunks(CANCEL_STRIDE as usize) {
        poll();
        for &h in chunk { ends[bucket(h)] += 1; }
    }
    let mut start = 0;
    for count in &mut ends {
        start = std::mem::replace(count, start) + start;
    }
    let mut ordered = vec![Hit(0); hits.len()];
    for chunk in hits.chunks(CANCEL_STRIDE as usize) {
        poll();
        for &h in chunk {
            let end = &mut ends[bucket(h)];
            ordered[*end] = h;
            *end += 1;
        }
    }
    (ordered, ends)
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
    fn sorting_zero_or_one_hit_needs_no_comparisons() {
        let mut s = Segment::new(2);
        let hit = Hit::new(2, s.push("a", NONE, 0, 0, 0).unwrap()).unwrap();
        let mut index = Index::default();
        index.put(s);
        let cancel = AtomicBool::new(false);
        for by in [SortBy::Name, SortBy::Path, SortBy::Size, SortBy::Modified] {
            assert_eq!(sort_cancellable(&index, &mut [], by, false, &cancel), Ok(()));
            let mut hits = [hit];
            assert_eq!(sort_cancellable(&index, &mut hits, by, false, &cancel), Ok(()));
            assert_eq!(hits, [hit]);
        }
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
    fn path_buckets_keep_path_name_and_hit_order() {
        let mut index = Index::default();
        for drive in [2, 4] {
            let mut s = Segment::new(drive);
            for path in ["Z", "a", "A"] {
                let p = s.push(path, NONE, flag::DIR, 0, 0).unwrap();
                for i in (0..40).rev() {
                    s.push(&format!("{}.txt", i % 7), p, 0, 0, 0).unwrap();
                }
            }
            index.put(s);
        }
        let hits = search(&index, &Query::parse(""), u32::MAX, &AtomicBool::new(false)).unwrap();
        for desc in [false, true] {
            let mut expected = hits.clone();
            expected.sort_unstable_by_key(|h| {
                let s = index.seg(h.drive()).unwrap();
                let name = s.folded(h.idx()).to_vec();
                let parent = s.display_parent_path(h.idx()).unwrap().to_ascii_lowercase();
                let key = (parent, name);
                (!s.is_dir(h.idx()), if desc { None } else { Some(key.clone()) },
                    desc.then_some(std::cmp::Reverse(key)), *h)
            });
            let mut actual = hits.clone();
            sort(&index, &mut actual, SortBy::Path, desc);
            assert_eq!(actual, expected);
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
