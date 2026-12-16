//! Synthetic local-index benchmark. Usage: bench_memory <file> <seed|load|name|path|size|speed>.

use qfind_core::query::Query;
use qfind_core::search::{self, Index, SortBy};
use qfind_core::segment::{flag, Segment, NONE};
use qfind_core::store::{self, Header};
use qfind_core::volume::{FrnTable, Volume};
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

struct Meter;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn add(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Relaxed) + bytes;
    PEAK.fetch_max(live, Relaxed);
}

unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() { add(layout.size()); }
        ptr
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc_zeroed(layout);
        if !ptr.is_null() { add(layout.size()); }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        System.dealloc(ptr, layout);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        let ptr = System.realloc(ptr, layout, bytes);
        if !ptr.is_null() {
            LIVE.fetch_sub(layout.size(), Relaxed);
            add(bytes);
        }
        ptr
    }
}

#[global_allocator]
static METER: Meter = Meter;

fn mb(bytes: usize) -> f64 { bytes as f64 / 1e6 }

fn mark() { PEAK.store(LIVE.load(Relaxed), Relaxed); }

fn measure(label: &str) {
    println!("{label}: live={:.3} MB peak={:.3} MB", mb(LIVE.load(Relaxed)), mb(PEAK.load(Relaxed)));
}

fn seed(path: &Path) {
    let mut s = Segment::new(2);
    let mut frns = FrnTable::default();
    let mut dirs = vec![];
    let mut level = vec![NONE];
    for depth in 1..10 {
        let count = [8, 48, 240, 1200, 6000, 7000, 10000, 15000, 22000][depth - 1];
        let mut next = Vec::with_capacity(count);
        for j in 0..count {
            let id = s.len() as u32;
            let name = if id % 10 < 3 { format!("학교자료-{id:06}") } else { format!("archive-{id:06}") };
            next.push(s.push(&name, level[j % level.len()], flag::DIR, 0, 1_767_225_600).unwrap());
        }
        if depth >= 5 { dirs.extend_from_slice(&next); }
        level = next;
    }
    let en = ["report", "notes", "invoice", "agenda", "record", "source", "scan", "picture", "summary", "draft", "backup", "meeting", "project", "catalog", "grades", "profile", "export", "readme", "chapter", "config", "package"];
    let ko = ["가정통신", "수업자료", "연구보고", "회의록", "연간계획", "학급기록", "체험학습", "참고문서", "교육과정", "과제평가", "학교행사", "수업평가", "학부모회", "진로상담", "업무자료", "월간일지", "공문", "결과표", "동아리"];
    let exts = ["pdf", "hwp", "hwpx", "docx", "jpg", "xlsx", "png", "txt", "zip", "mp4", "json"];
    let mut rng = 986674923_u32;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng
    };
    let files = 3_000_000 - s.len();
    let mut bytes = 0usize;
    let mut hangul = 0;
    while s.len() < 3_000_000 {
        let r = next();
        let serial = next() % 100_000;
        let parent = dirs[next() as usize % dirs.len()];
        let ext = exts[next() as usize % exts.len()];
        let korean = r % 100 < 30;
        hangul += usize::from(korean);
        let stem = if korean { ko[(r >> 8) as usize % ko.len()] } else { en[(r >> 8) as usize % en.len()] };
        let name = if r % 13 == 0 {
            format!("{stem}_{serial:05}.{}", ext.to_ascii_uppercase())
        } else {
            format!("{stem}_{serial:05}.{ext}")
        };
        bytes += name.len();
        let size = if r % 509 == 0 { (1 << 32) + u64::from(next()) } else { u64::from(next() % 16_000_000) };
        s.push(&name, parent, 0, size, 1_704_067_200 + r % 91_000_000).unwrap();
    }
    for record in 0..s.len() {
        // Permute items and leave a deterministic gap in every 128th record.
        let item = ((record as u64 * 1_000_003 + 97) % s.len() as u64) as u32;
        let row = record + record / 127 + 16;
        frns.set(((1 + record as u64 % 120) << 48) | row as u64, item);
    }
    println!("files: ASCII/Hangul={}/{}, mean name bytes={:.3}", files - hangul, hangul, bytes as f64 / files as f64);
    s.shrink_to_fit();
    store::save(path, &Volume::new(s, frns), &Header::default()).unwrap();
    print_sections(path);
}

fn print_sections(path: &Path) {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).unwrap();
    f.seek(SeekFrom::Start(48)).unwrap();
    for section in ["names", "name_off", "name_len", "shadow_off", "shadows", "orig_off", "origs",
        "flags", "parent", "size", "mtime", "FRN item", "FRN seq"] {
        let mut len = [0; 8];
        f.read_exact(&mut len).unwrap();
        let len = u64::from_le_bytes(len);
        println!("v1 {section}: {len} B");
        f.seek(SeekFrom::Current(len as i64)).unwrap();
    }
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let path = Path::new(&args[1]);
    let op = args[2].as_str();
    if op == "seed" { return seed(path); }
    mark();
    let t = Instant::now();
    let (vol, _) = store::load(path).unwrap().unwrap();
    let load = t.elapsed();
    measure("loaded");
    println!("load={:.1} ms segment={:.3} MB frns={:.3} MB dead={}", load.as_secs_f64() * 1e3,
        mb(vol.seg.heap_bytes()), mb(vol.frns.heap_bytes()), vol.seg.dead_bytes());
    if op == "load" {
        for (name, (len, cap)) in vol.seg.heap_columns() {
            println!("{name}: len={len} B capacity={cap} B");
        }
        return;
    }
    let mut index = Index::default();
    index.put(vol.seg);
    let cancel = AtomicBool::new(false);
    let cases = [
        ("report", SortBy::Name), ("ㄱㅈ", SortBy::Name), ("*.pdf", SortBy::Name),
        ("size:>=4gb", SortBy::Size), ("size:1mb..10mb", SortBy::Size),
        ("dm:2026-05-01..2026-05-07", SortBy::Name), ("*.hwp", SortBy::Path),
    ];
    if op == "speed" {
        for (input, by) in cases {
            let q = Query::parse(input);
            let mut times = Vec::new();
            let mut count = 0;
            for i in 0..12 {
                let t = Instant::now();
                let mut hits = search::search(&index, &q, u32::MAX, &cancel).unwrap();
                let scan = t.elapsed().as_secs_f64() * 1e3;
                let t = Instant::now();
                search::sort_cancellable(&index, &mut hits, by, false, &cancel).unwrap();
                let sort = t.elapsed().as_secs_f64() * 1e3;
                count = hits.len();
                if i > 0 { times.push((scan, sort, scan + sort)); }
            }
            let median = |key: fn(&(f64, f64, f64)) -> f64| {
                let mut values: Vec<_> = times.iter().map(key).collect();
                values.sort_by(f64::total_cmp);
                values[values.len() / 2]
            };
            println!("{input} {by:?} hits={count} scan={:.2} sort={:.2} total={:.2} ms",
                median(|v| v.0), median(|v| v.1), median(|v| v.2));
        }
    } else {
        let by = match op { "name" => SortBy::Name, "path" => SortBy::Path, "size" => SortBy::Size, _ => panic!("operation") };
        let q = Query::parse("");
        mark();
        let mut hits = search::search(&index, &q, u32::MAX, &cancel).unwrap();
        measure("empty scan");
        mark();
        let t = Instant::now();
        search::sort_cancellable(&index, &mut hits, by, false, &cancel).unwrap();
        println!("{by:?} sort={:.1} ms hits len={} cap={}", t.elapsed().as_secs_f64() * 1e3, hits.len(), hits.capacity());
        measure("sorted");
        drop(hits);
        measure("results replaced");
        if by == SortBy::Path {
            use std::collections::{HashMap, HashSet};
            let parents: HashSet<_> = index.segments().flat_map(|s| {
                (0..s.len() as u32).filter(|&i| s.is_live(i)).map(|i| (s.drive, s.parent(i)))
            }).collect();
            let count = parents.len();
            drop(parents);
            let start = LIVE.load(Relaxed);
            let ranks = HashMap::<(u8, u32), u32>::with_capacity(count);
            println!("parent ranks: len={count} cap={} heap={:.3} MB", ranks.capacity(), mb(LIVE.load(Relaxed) - start));
            std::hint::black_box(ranks);
        }
    }
    std::hint::black_box(vol.frns);
}
