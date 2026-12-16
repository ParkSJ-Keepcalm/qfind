//! Pipe server: one thread per connected app. A slow or stuck app only
//! blocks its own thread; the drive workers never wait for clients.
//!
//! Per connection: read Subscribe frames until GO, then only write (see
//! proto.rs for why the two directions never overlap).

use crate::engine::{lock, Shared};
use std::sync::atomic::{AtomicUsize, Ordering};
use crate::log;
use qfind_core::proto::{kind, Changes, Reload, State, Status, Subscribe};
use qfind_ipc::frame::{read_frame, write_frame};
use qfind_ipc::pipe::{Conn, Server};
use std::sync::Arc;
use std::time::Duration;

pub const PIPE_NAME: &str = r"\\.\pipe\qfind-svc";
const MAX_CHANGES_PER_FRAME: usize = 20_000;
const POLL: Duration = Duration::from_millis(200);

/// Connections served at once; more are closed right away (Codex #11).
const MAX_CLIENTS: usize = 16;
static CLIENTS: AtomicUsize = AtomicUsize::new(0);

struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        CLIENTS.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn serve(drives: Vec<Arc<Shared>>) {
    // Someone else may own the name (a squatter or a second copy): keep
    // trying rather than silently running without a pipe (Codex #13).
    let mut server = loop {
        match Server::bind(PIPE_NAME) {
            Ok(s) => break s,
            Err(e) => {
                log::write(&format!("pipe bind failed: {e}; retrying"));
                std::thread::sleep(Duration::from_secs(10));
            }
        }
    };
    let drives: Arc<Vec<Arc<Shared>>> = Arc::new(drives);
    loop {
        match server.accept() {
            Ok(conn) => {
                if CLIENTS.fetch_add(1, Ordering::Relaxed) >= MAX_CLIENTS {
                    CLIENTS.fetch_sub(1, Ordering::Relaxed);
                    drop(conn);
                    continue;
                }
                let slot = Slot;
                let drives = drives.clone();
                let pid = conn.client_process_id();
                std::thread::Builder::new()
                    .name("client".into())
                    .spawn(move || {
                        let _slot = slot;
                        if let Err(e) = client(conn, &drives) {
                            log::write(&format!("client {pid:?} left: {e}"));
                        }
                    })
                    .ok();
            }
            Err(e) => {
                log::write(&format!("accept failed: {e}"));
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

struct Sub {
    shared: Arc<Shared>,
    generation: u64,
    cursor: u64,
    /// Last (state, items) sent, to send Status only on change.
    sent: Option<(u8, u64)>,
}

fn client(mut conn: Conn, drives: &[Arc<Shared>]) -> std::io::Result<()> {
    let mut subs: Vec<Sub> = Vec::new();
    loop {
        let f = read_frame(&mut conn, 4096)?;
        match f.kind {
            kind::SUBSCRIBE => {
                let Some(s) = Subscribe::decode(&f.payload) else { continue };
                if let Some(shared) = drives.iter().find(|d| d.drive == s.drive) {
                    subs.retain(|x| x.shared.drive != s.drive);
                    subs.push(Sub { shared: shared.clone(), generation: s.generation, cursor: s.have_seq, sent: None });
                }
            }
            kind::GO => break,
            _ => {}
        }
        if subs.len() > 26 {
            return Ok(());
        }
    }
    if subs.is_empty() {
        // Nothing to send and so no heartbeat to notice a dead app.
        return Ok(());
    }
    let mut frame_seq = 0u64;
    let mut last_write = std::time::Instant::now();
    loop {
        // Heartbeat: a write is the only way to notice a vanished app.
        if last_write.elapsed() > Duration::from_secs(30) {
            if let Some(s) = subs.first_mut() {
                s.sent = None;
            }
            last_write = std::time::Instant::now();
        }
        for sub in subs.iter_mut() {
            let out = next_messages(sub);
            // Encoded and written outside the lock: a slow app must not
            // stall the worker.
            for msg in out {
                let (k, payload) = match msg {
                    Out::Status(m) => (kind::STATUS, m.encode()),
                    Out::Reload(m) => (kind::RELOAD, m.encode()),
                    Out::Changes(m) => (kind::CHANGES, m.encode()),
                };
                frame_seq += 1;
                write_frame(&mut conn, k, frame_seq, &payload)?;
                last_write = std::time::Instant::now();
            }
        }
        std::thread::sleep(POLL);
    }
}

enum Out {
    Status(Status),
    Reload(Reload),
    Changes(Changes),
}

fn next_messages(sub: &mut Sub) -> Vec<Out> {
    let d = sub.shared.drive;
    let g = lock(&sub.shared.inner);
    let mut out = Vec::new();
    let st = (g.state as u8, g.items);
    if sub.sent != Some(st) {
        out.push(Out::Status(Status { drive: d, state: g.state, items: g.items, message: g.message.clone() }));
        sub.sent = Some(st);
    }
    // The client can continue only if the event after its cursor is still
    // kept: ring_first - 1 <= cursor <= seq. No arithmetic that can
    // overflow on a hostile cursor (Codex #12).
    let in_range = sub.cursor <= g.seq && sub.cursor >= g.ring_first.saturating_sub(1);
    if sub.generation != g.generation || !in_range {
        if let Some(path) = &g.snapshot {
            out.push(Out::Reload(Reload {
                drive: d,
                generation: g.generation,
                snapshot_seq: g.snapshot_seq,
                path: path.to_string_lossy().into_owned(),
            }));
            sub.generation = g.generation;
            sub.cursor = g.snapshot_seq;
        }
    } else if sub.cursor < g.seq && g.state != State::Enumerating {
        let skip = (sub.cursor + 1 - g.ring_first) as usize;
        let changes: Vec<_> = g.ring.iter().skip(skip).take(MAX_CHANGES_PER_FRAME).cloned().collect();
        let first_seq = sub.cursor + 1;
        sub.cursor += changes.len() as u64;
        out.push(Out::Changes(Changes { drive: d, generation: g.generation, first_seq, changes }));
    }
    out
}
