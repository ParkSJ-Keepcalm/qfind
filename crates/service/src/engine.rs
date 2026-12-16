//! One worker per local NTFS drive.
//!
//! Memory plan: the service does NOT keep the index in memory. It builds or
//! refreshes a snapshot file, drops it, and afterwards keeps only the list
//! of change events since that snapshot. The app holds the one in-memory
//! copy. When the event list grows (50k events or 30 min), the worker loads
//! the snapshot for a few seconds, applies the events, saves and drops it.
//!
//! Identity rules (Codex phase 3 #1, #2): every resume and every rebuild
//! gets a fresh generation, unique across runs, and the snapshot file is
//! saved with it before any client is told about it. Event numbers are only
//! meaningful together with their generation.
//!
//! Checkpoint rule (#3, #7): a snapshot may only record a journal position
//! whose records have all been turned into events. That is true right after
//! a drain that leaves the coalescer empty; we remember that (usn, seq) pair
//! and compact exactly up to it.

use crate::log;
use qfind_core::proto::State;
use qfind_core::store::{self, Header};
use qfind_core::volume::{ApplyError, Change, Volume};
use qfind_win::changes::{query_by_id, Coalescer};
use qfind_win::dirinfo::VolumeHint;
use qfind_win::ntfs;
use qfind_win::usn::{Journal, ReadError, Volume as RawVolume};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const READ_EVERY: Duration = Duration::from_millis(250);
const DRAIN_EVERY: Duration = Duration::from_millis(500);
/// Bound one read pass so drains, checkpoints and stop requests still run
/// under a constant flood of journal records.
const READ_BUDGET: Duration = Duration::from_millis(200);
const COMPACT_EVENTS: u64 = 50_000;
const COMPACT_AFTER: Duration = Duration::from_secs(30 * 60);
/// Past this many events without a checkpoint we rebuild instead of
/// dropping events (never silent loss).
const RING_MAX: usize = 400_000;
/// Rebuild instead of compacting when this share of rows is deleted
/// (tombstones from churn, Codex #14).
const DEAD_ROWS_PERCENT: usize = 20;

pub struct Shared {
    pub drive: u8,
    pub inner: Mutex<Inner>,
    pub changed: Condvar,
}

pub struct Inner {
    /// Unique per resume/rebuild; app copies of another generation reload.
    pub generation: u64,
    /// Number of the newest event.
    pub seq: u64,
    /// Events numbered `ring_first ..= seq`.
    pub ring: VecDeque<Change>,
    pub ring_first: u64,
    /// The snapshot file holds events up to this number.
    pub snapshot_seq: u64,
    /// None until the first snapshot of this generation exists.
    pub snapshot: Option<PathBuf>,
    pub state: State,
    pub items: u64,
    pub message: String,
    /// Set by compaction when too many rows are tombstones.
    repack: bool,
}

/// Lock, surviving a panic elsewhere (#12): the data stays consistent
/// because every critical section is a few plain assignments.
pub fn lock(m: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub fn new(drive: u8) -> Arc<Shared> {
        Arc::new(Shared {
            drive,
            inner: Mutex::new(Inner {
                generation: 0,
                seq: 0,
                ring: VecDeque::new(),
                ring_first: 1,
                snapshot_seq: 0,
                snapshot: None,
                state: State::Enumerating,
                items: 0,
                message: String::new(),
                repack: false,
            }),
            changed: Condvar::new(),
        })
    }

    fn set_state(&self, state: State, message: impl Into<String>) {
        let mut g = lock(&self.inner);
        g.state = state;
        g.message = message.into();
        drop(g);
        self.changed.notify_all();
    }
}

/// Strictly increasing across calls and, being clock based, across runs.
fn fresh_generation() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let mut prev = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev + 1);
        match LAST.compare_exchange(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(p) => prev = p,
        }
    }
}

pub fn index_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("qfind").join("index")
}

fn snapshot_path(drive: u8) -> PathBuf {
    index_dir().join(format!("{}.idx", letter(drive)))
}

/// Present when the snapshot's sizes and times are complete (#9).
fn filled_marker(drive: u8) -> PathBuf {
    index_dir().join(format!("{}.filled", letter(drive)))
}

fn letter(d: u8) -> char {
    (b'A' + d) as char
}

fn io_err(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, msg.to_string())
}

/// Run until `stop`. Restarts itself after errors with a back-off; a bad
/// drive never takes the service down.
pub fn run(shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    let mut backoff = Duration::from_secs(5);
    while !stop.load(Ordering::Relaxed) {
        match run_once(&shared, &stop) {
            Ok(()) => return,
            Err(e) => {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                log::write(&format!("drive {}: {e}; retry in {}s", letter(shared.drive), backoff.as_secs()));
                shared.set_state(State::Error, e.to_string());
                sleep_unless(&stop, backoff);
                backoff = (backoff * 2).min(Duration::from_secs(300));
            }
        }
    }
}

fn sleep_unless(stop: &AtomicBool, total: Duration) {
    let end = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Journal position whose records are all published, and the event number
/// reached at that moment.
#[derive(Clone, Copy)]
struct Checkpoint {
    usn: i64,
    seq: u64,
}

fn run_once(shared: &Arc<Shared>, stop: &Arc<AtomicBool>) -> std::io::Result<()> {
    let drive = shared.drive;
    let raw = RawVolume::open(drive)?;
    let path = snapshot_path(drive);
    std::fs::create_dir_all(index_dir())?;
    let mut journal = raw.journal()?;

    let mut start = None;
    if let Ok(Some((mut vol, h))) = store::load(&path) {
        if h.journal_id == journal.id && h.next_usn >= journal.first_usn && h.next_usn <= journal.next_usn {
            log::write(&format!("drive {}: resuming snapshot, {} items", letter(drive), vol.seg.live_count()));
            if !filled_marker(drive).exists() {
                // The last run stopped before sizes were complete.
                fill(shared, &mut vol, stop);
            }
            // Fresh identity for this run, saved before anyone sees it.
            let seq = lock(&shared.inner).seq;
            install_snapshot(shared, &path, &mut vol, journal.id, h.next_usn, seq)?;
            if !stop.load(Ordering::Relaxed) {
                let _ = std::fs::write(filled_marker(drive), b"");
            }
            start = Some(h.next_usn);
        }
    }
    let mut pos = match start {
        Some(p) => p,
        None => rebuild(shared, &raw, &path, stop, &mut journal)?,
    };
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    shared.set_state(State::Live, "");

    let hint = VolumeHint::open(drive)?;
    let mut buf = vec![0u8; 1 << 16];
    let mut co = Coalescer::default();
    let mut checkpoint = Checkpoint { usn: pos, seq: lock(&shared.inner).seq };
    let mut last_drain = Instant::now();
    let mut last_compact = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let mut lost = false;
        let pass = Instant::now();
        while pass.elapsed() < READ_BUDGET && !stop.load(Ordering::Relaxed) {
            match raw.read_journal(&journal, pos, &mut buf) {
                Ok((next, recs)) => {
                    let empty = recs.is_empty() || next == pos;
                    for r in recs {
                        co.push(r);
                    }
                    pos = next;
                    if empty {
                        break;
                    }
                }
                Err(ReadError::Lost) => {
                    lost = true;
                    break;
                }
                Err(ReadError::Io(e)) => return Err(e),
            }
        }
        let (overflow, repack) = {
            let g = lock(&shared.inner);
            (g.ring.len() > RING_MAX, g.repack)
        };
        if lost || overflow || repack {
            let why = if lost {
                "journal position lost"
            } else if overflow {
                "too many events"
            } else {
                "many deleted rows"
            };
            log::write(&format!("drive {}: rebuilding ({why})", letter(drive)));
            journal = raw.journal()?;
            pos = rebuild(shared, &raw, &path, stop, &mut journal)?;
            co = Coalescer::default();
            checkpoint = Checkpoint { usn: pos, seq: lock(&shared.inner).seq };
            last_compact = Instant::now();
            shared.set_state(State::Live, "");
            continue;
        }
        if last_drain.elapsed() >= DRAIN_EVERY {
            if !co.is_empty() {
                let changes = co.drain(|frn| query_by_id(&hint, frn));
                publish(shared, changes);
            }
            if co.is_empty() {
                checkpoint = Checkpoint { usn: pos, seq: lock(&shared.inner).seq };
            }
            last_drain = Instant::now();
        }
        let behind = checkpoint.seq.saturating_sub(lock(&shared.inner).snapshot_seq);
        if behind >= COMPACT_EVENTS || (behind > 0 && last_compact.elapsed() >= COMPACT_AFTER) {
            if let Err(e) = compact(shared, &path, journal.id, checkpoint) {
                log::write(&format!("drive {}: compact failed: {e}", letter(drive)));
            }
            // Also after a failure: retry at the normal pace, not every loop.
            last_compact = Instant::now();
        }
        std::thread::sleep(READ_EVERY);
    }
    // Leave a fresh snapshot behind for a fast start next time.
    if checkpoint.seq > lock(&shared.inner).snapshot_seq {
        let _ = compact(shared, &path, journal.id, checkpoint);
    }
    Ok(())
}

/// Append changes as numbered events and wake the client writers.
fn publish(shared: &Shared, changes: Vec<Change>) {
    if changes.is_empty() {
        return;
    }
    let mut g = lock(&shared.inner);
    for c in changes {
        g.ring.push_back(c);
        g.seq += 1;
    }
    drop(g);
    shared.changed.notify_all();
}

/// Enumerate from scratch, save a names-only snapshot, fill sizes/times,
/// save again. Returns the journal position to continue from.
fn rebuild(
    shared: &Arc<Shared>,
    raw: &RawVolume,
    path: &Path,
    stop: &Arc<AtomicBool>,
    journal: &mut Journal,
) -> std::io::Result<i64> {
    let drive = shared.drive;
    let _ = std::fs::remove_file(filled_marker(drive));
    shared.set_state(State::Enumerating, "");
    let t = Instant::now();
    let e = ntfs::enumerate(raw, stop)?;
    if stop.load(Ordering::Relaxed) {
        return Err(io_err("stopped"));
    }
    *journal = e.journal;
    let mut vol = e.vol;
    log::write(&format!(
        "drive {}: enumerated {} items in {:.1}s",
        letter(drive),
        vol.seg.live_count(),
        t.elapsed().as_secs_f64()
    ));
    // Names first: the app can search right away while sizes are filled.
    // The journal waits meanwhile; the live loop replays from the position
    // taken before enumeration (Upsert is idempotent, unknown deletes are
    // ignored).
    let seq = lock(&shared.inner).seq;
    install_snapshot(shared, path, &mut vol, journal.id, journal.next_usn, seq)?;
    fill(shared, &mut vol, stop);
    let seq = lock(&shared.inner).seq;
    install_snapshot(shared, path, &mut vol, journal.id, journal.next_usn, seq)?;
    if !stop.load(Ordering::Relaxed) {
        let _ = std::fs::write(filled_marker(drive), b"");
    }
    Ok(journal.next_usn)
}

fn fill(shared: &Shared, vol: &mut Volume, stop: &AtomicBool) {
    let drive = shared.drive;
    shared.set_state(State::Filling, "");
    let t = Instant::now();
    let dirs = ntfs::dir_frns(vol);
    background_priority(true);
    let report = ntfs::fill_details(drive, &dirs, stop, |kids| ntfs::apply_children(vol, kids));
    background_priority(false);
    match report {
        Ok(r) => log::write(&format!(
            "drive {}: sizes filled in {:.0}s: {} folders, {} unreadable",
            letter(drive),
            t.elapsed().as_secs_f64(),
            r.dirs,
            r.dir_errors
        )),
        Err(e) => log::write(&format!("drive {}: size fill failed: {e}", letter(drive))),
    }
}

/// Save `vol` under a fresh generation, then publish it: clients learn
/// about a snapshot only after the file is complete.
fn install_snapshot(
    shared: &Shared,
    path: &Path,
    vol: &mut Volume,
    journal_id: u64,
    next_usn: i64,
    seq: u64,
) -> std::io::Result<()> {
    let generation = fresh_generation();
    vol.generation = generation;
    let header = Header { journal_id, next_usn, event_seq: seq, generation };
    store::save(path, vol, &header)?;
    let mut g = lock(&shared.inner);
    g.generation = generation;
    g.snapshot = Some(path.to_path_buf());
    g.snapshot_seq = seq;
    g.ring.clear();
    g.ring_first = seq + 1;
    g.items = vol.seg.live_count() as u64;
    g.repack = false;
    drop(g);
    shared.changed.notify_all();
    Ok(())
}

/// Fold the events up to `cp.seq` into the snapshot, then forget them.
/// The generation stays: the events clients already have remain valid.
fn compact(shared: &Shared, path: &Path, journal_id: u64, cp: Checkpoint) -> std::io::Result<()> {
    let Some((mut vol, h)) = store::load(path)? else {
        return Err(io_err("snapshot unreadable"));
    };
    let events = {
        let g = lock(&shared.inner);
        if g.generation != h.generation || h.event_seq != g.snapshot_seq || cp.seq > g.seq {
            return Err(io_err("snapshot does not match the events kept"));
        }
        let skip = (h.event_seq + 1).saturating_sub(g.ring_first) as usize;
        let take = cp.seq.saturating_sub(h.event_seq) as usize;
        g.ring.iter().skip(skip).take(take).cloned().collect::<Vec<_>>()
    };
    let failed = events.iter().filter(|c| matches!(vol.apply(c), Err(ApplyError::Segment(_)))).count();
    if failed > 0 {
        // Segment full or a bad name (#5): do not checkpoint past it.
        return Err(io_err(&format!("{failed} changes could not be applied")));
    }
    let header = Header { journal_id, next_usn: cp.usn, event_seq: cp.seq, generation: h.generation };
    store::save(path, &vol, &header)?;
    let rows = vol.seg.len();
    let dead = rows - vol.seg.live_count();
    let mut g = lock(&shared.inner);
    let drop_n = (cp.seq + 1).saturating_sub(g.ring_first) as usize;
    for _ in 0..drop_n.min(g.ring.len()) {
        g.ring.pop_front();
    }
    g.ring.shrink_to_fit();
    g.ring_first = cp.seq + 1;
    g.snapshot_seq = cp.seq;
    g.items = vol.seg.live_count() as u64;
    g.repack = dead * 100 > rows * DEAD_ROWS_PERCENT;
    Ok(())
}

fn background_priority(on: bool) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
    };
    unsafe {
        SetThreadPriority(GetCurrentThread(), if on { THREAD_MODE_BACKGROUND_BEGIN } else { THREAD_MODE_BACKGROUND_END });
    }
}
