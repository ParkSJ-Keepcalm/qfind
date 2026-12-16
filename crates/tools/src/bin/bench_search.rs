//! Phase 1 check: search under 50 ms and memory under 150 MB at ~2.3M items.
//! Usage: bench_search <G.efu> <W.efu>
//! G.efu is loaded three times (as C:, D:, G:) to reach the real item count.

use qfind_core::efu;
use qfind_core::query::Query;
use qfind_core::search::{search, sort, Index, SortBy};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (g, w) = (&args[0], &args[1]);
    let mut index = Index::default();
    let t = Instant::now();
    for drive in [2u8, 3, 6] {
        let (mut seg, report) = efu::load(g).expect("load G");
        println!("G: {} items, {} skipped, {} live", report.items, report.skipped, seg.live_count());
        seg.drive = drive;
        index.put(seg);
    }
    let (seg, report) = efu::load(w).expect("load W");
    println!("W: {} items, {} skipped", report.items, report.skipped);
    index.put(seg);
    println!(
        "loaded {} items in {:.1}s, index heap {:.1} MB",
        index.live_count(),
        t.elapsed().as_secs_f64(),
        index.heap_bytes() as f64 / 1e6
    );

    let cancel = AtomicBool::new(false);
    let all = u32::MAX;
    for q in [
        "a", "report", "2026", "학교", "ㄱㅈ", "ㅎㄱ ㄱㅎ", "가정통신", "ext:pdf", "ext:hwp;hwpx 계획",
        "\\공용 드라이브\\ pptx", "!a !e !o", "zzzzqx",
    ] {
        let query = Query::parse(q);
        // Warm once, then take the best of 5: we want the steady-state cost.
        let _ = search(&index, &query, all, &cancel);
        let mut best = f64::MAX;
        let mut n = 0;
        for _ in 0..5 {
            let t = Instant::now();
            let hits = search(&index, &query, all, &cancel).unwrap();
            best = best.min(t.elapsed().as_secs_f64() * 1e3);
            n = hits.len();
        }
        let mut hits = search(&index, &query, all, &cancel).unwrap();
        let t = Instant::now();
        sort(&index, &mut hits, SortBy::Name, false);
        let sort_ms = t.elapsed().as_secs_f64() * 1e3;
        println!("{q:<24} {n:>9} hits  search {best:>6.1} ms  sort {sort_ms:>7.1} ms");
    }

    let mut hits = search(&index, &Query::parse(""), all, &cancel).unwrap();
    for by in [SortBy::Size, SortBy::Modified, SortBy::Path] {
        let t = Instant::now();
        sort(&index, &mut hits, by, false);
        println!("sort all {} by {by:?}: {:.0} ms", hits.len(), t.elapsed().as_secs_f64() * 1e3);
    }
    let first = hits[0];
    let s = index.seg(first.drive()).unwrap();
    println!("first by path: {}", s.display_path(first.idx()).unwrap_or_default());
}
