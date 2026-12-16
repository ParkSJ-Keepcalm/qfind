use qfind_core::store::{self, Header};
use qfind_core::volume::{FrnTable, Volume};
use qfind_scan::scan;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// Return a quarantine reason, or None to publish. Compare against the
// previous suspect as the denominator, including the zero-count case.
fn suspect(old: Option<u64>, previous: Option<u64>, items: u64, errors: u64)
    -> Option<&'static str>
{
    let old = old?;
    let reason = if errors > 0 {
        "dir_errors"
    } else if (items as u128) * 10 < (old as u128) * 7 {
        "item_count"
    } else {
        return None;
    };
    if previous.is_some_and(|n| (n.abs_diff(items) as u128) * 20 <= n as u128) {
        return None;
    }
    Some(reason)
}

fn count(path: &Path, drive: u8) -> io::Result<Option<u64>> {
    if !path.try_exists()? { return Ok(None); }
    let (v, _) = store::load(path)?
        .filter(|(v, _)| v.seg.drive == drive)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid snapshot or drive mismatch"))?;
    Ok(Some(v.seg.len() as u64))
}

fn run() -> io::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let [_, root, output] = args.as_slice() else {
        return Err(io::Error::other("usage: qfind-scan-worker <ROOT> <OUT_FILE>"));
    };
    let out = Path::new(output);
    // store::save uses with_extension("tmp"), which must never be OUT_FILE.
    if out.extension().is_some_and(|s| s.eq_ignore_ascii_case("tmp")) {
        return Err(io::Error::other("output must not have a .tmp extension"));
    }
    let side_name = format!("{output}.suspect");
    let side = Path::new(&side_name);
    let mut stdout = io::stdout().lock();
    let cancel = AtomicBool::new(false);
    let mut last: Option<Instant> = None;
    let (seg, report) = scan(root, &cancel, |items| {
        if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
            if writeln!(stdout, "P {items}").and_then(|_| stdout.flush()).is_err() {
                cancel.store(true, Ordering::Relaxed);
            }
            last = Some(Instant::now());
        }
    })?;
    if report.cancelled { return Err(io::Error::other("progress stream closed")); }
    let old = count(out, seg.drive)?;
    let previous = if suspect(old, None, report.items, report.dir_errors).is_some() {
        // An unreadable sidecar cannot confirm a scan.
        count(side, seg.drive).unwrap_or(None)
    } else {
        None
    };
    let generation = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?.as_secs();
    let header = Header { journal_id: 0, next_usn: 0, event_seq: 0, generation };
    let mut volume = Volume::new(seg, FrnTable::default());
    volume.generation = generation;
    if let Some(reason) = suspect(old, previous, report.items, report.dir_errors) {
        store::save(side, &volume, &header)?;
        writeln!(stdout, "S {reason}")?;
    } else {
        // Clear confirmation before publishing so a crash cannot leave stale evidence.
        if side.try_exists()? { std::fs::remove_file(side)?; }
        store::save(out, &volume, &header)?;
    }
    writeln!(stdout, "D {} {} {}", report.items, report.dir_errors, report.elapsed_ms)?;
    stdout.flush()
}

fn main() {
    if let Err(e) = run() {
        eprintln!("qfind-scan-worker: {e}");
        std::process::exit(2);
    }
}

#[test]
fn guard_boundaries() {
    assert_eq!(suspect(None, None, 0, 1), None);
    assert_eq!(suspect(Some(100), None, 70, 0), None);
    assert_eq!(suspect(Some(100), None, 69, 0), Some("item_count"));
    assert_eq!(suspect(Some(100), None, 100, 1), Some("dir_errors"));
    for n in [95, 105] {
        assert_eq!(suspect(Some(200), Some(100), n, 1), None);
    }
    for n in [94, 106] {
        assert!(suspect(Some(200), Some(100), n, 0).is_some());
    }
    assert_eq!(suspect(Some(100), Some(0), 0, 0), None);
    assert!(suspect(Some(100), Some(0), 1, 0).is_some());
}
