//! Synthetic search only, no disk index or sort.
use qfind_core::{
    query::Query,
    search::{search, Index},
    segment::{Segment, NONE},
};
use std::{sync::atomic::AtomicBool, time::Instant};
fn main() {
    let mut s = Segment::new(2);
    for i in 0..1_000_000 {
        let word = if i % 100 == 0 { "보고서 report" } else { "가정통신문 lesson" };
        s.push(&format!("{word}_{i}.hwp"), NONE, 0, 100, 0).unwrap();
    }
    let mut index = Index::default();
    index.put(s);
    for word in ["report", "보고서 ", "missing"] {
        let q = Query::parse(word);
        let mut times = vec![];
        for _ in 0..55 {
            let t = Instant::now();
            let hits = search(&index, &q, u32::MAX, &AtomicBool::new(false)).unwrap();
            times.push(t.elapsed());
            assert_eq!(hits.len(), if word == "missing" { 0 } else { 10000 });
        }
        times[5..].sort();
        println!("{word:?} {:?}", times[30]);
    }
}
