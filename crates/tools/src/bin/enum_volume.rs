//! Phase 2 check (needs admin): enumerate local NTFS volumes, then follow
//! the USN journal for a few seconds. Read-only: opens volumes for reading.
//! Usage: enum_volume C D [--watch SECONDS] [--out FILE]

use qfind_core::query::Query;
use qfind_core::search::{search, Index};
use qfind_win::ntfs;
use qfind_win::usn::{reason, ReadError, Volume};
use std::fmt::Write as _;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let watch: u64 = flag("--watch").and_then(|s| s.parse().ok()).unwrap_or(10);
    let drives: Vec<String> = args.iter().take_while(|a| !a.starts_with("--")).cloned().collect();
    // An elevated process started with runas cannot be redirected by the
    // caller, so it writes its own report.
    match flag("--out") {
        Some(path) => {
            let report = std::panic::catch_unwind(|| run(&drives, watch))
                .unwrap_or_else(|_| "PANIC\n".into());
            let _ = std::fs::write(path, report);
        }
        None => print!("{}", run(&drives, watch)),
    }
}

fn run(drives: &[String], watch: u64) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "backup privilege: {}", qfind_win::dirinfo::enable_backup_privilege());
    let mut index = Index::default();
    let mut vols = Vec::new();
    for a in drives {
        let drive = a.as_bytes()[0].to_ascii_uppercase() - b'A';
        let t = Instant::now();
        let vol = match Volume::open(drive) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(o, "{a}: open failed: {e} (run elevated)");
                continue;
            }
        };
        let cancel = AtomicBool::new(false);
        match ntfs::enumerate(&vol, &cancel) {
            Ok(mut e) => {
                let _ = writeln!(
                    o,
                    "{a}: {} items in {:.2}s, skipped {}, segment {:.1} MB, frn table {:.1} MB, journal next {}",
                    e.vol.seg.live_count(),
                    t.elapsed().as_secs_f64(),
                    e.skipped,
                    e.vol.seg.heap_bytes() as f64 / 1e6,
                    e.vol.frns.heap_bytes() as f64 / 1e6,
                    e.journal.next_usn
                );
                let t = Instant::now();
                let dirs = ntfs::dir_frns(&e.vol);
                let index_vol = &mut e.vol;
                let fill =
                    ntfs::fill_details(drive, &dirs, &cancel, |kids| ntfs::apply_children(index_vol, kids));
                let _ = writeln!(o, "  fill {:.2}s: {:?}", t.elapsed().as_secs_f64(), fill);
                let j = e.journal;
                index.put(e.vol.seg);
                vols.push((vol, j));
            }
            Err(e) => {
                let _ = writeln!(o, "{a}: enumerate failed: {e}");
            }
        }
    }
    let cancel = AtomicBool::new(false);
    for q in ["everything.exe", "ahnlab", "ㄱㅈ", "ext:hwp", "\\windows\\system32\\ ext:dll"] {
        let t = Instant::now();
        let hits = search(&index, &Query::parse(q), u32::MAX, &cancel).unwrap_or_default();
        let _ = writeln!(o, "search {q:<28} {:>8} hits {:.1} ms", hits.len(), t.elapsed().as_secs_f64() * 1e3);
        if q == "everything.exe" {
            for h in hits.iter().take(3) {
                let s = index.seg(h.drive()).unwrap();
                let _ = writeln!(
                    o,
                    "    {}  size={} mtime={}",
                    s.display_path(h.idx()).unwrap_or_default(),
                    s.size(h.idx()),
                    s.mtime(h.idx())
                );
            }
        }
    }
    // Follow the journal: how many records arrive, and how many change names.
    let mut buf = vec![0u8; 1 << 16];
    let mut pos: Vec<i64> = vols.iter().map(|(_, j)| j.next_usn).collect();
    let end = Instant::now() + Duration::from_secs(watch);
    let (mut total, mut names, mut reads) = (0usize, 0usize, 0usize);
    let mut sample = Vec::new();
    while Instant::now() < end {
        for (i, (vol, j)) in vols.iter().enumerate() {
            match vol.read_journal(j, pos[i], &mut buf) {
                Ok((next, recs)) => {
                    reads += 1;
                    total += recs.len();
                    for r in &recs {
                        if r.reason & reason::NAME_CHANGES != 0 {
                            names += 1;
                            if sample.len() < 8 {
                                sample.push(format!("{:08x} {}", r.reason, String::from_utf16_lossy(&r.name)));
                            }
                        }
                    }
                    pos[i] = next;
                }
                Err(ReadError::Lost) => {
                    let _ = writeln!(o, "journal lost on drive {}", vol.drive);
                }
                Err(ReadError::Io(e)) => {
                    let _ = writeln!(o, "read error: {e}");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let _ = writeln!(o, "watched {watch}s: {total} journal records, {names} name changes, {reads} reads");
    for s in sample {
        let _ = writeln!(o, "  {s}");
    }
    o
}
