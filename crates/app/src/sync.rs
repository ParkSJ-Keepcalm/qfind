//! Follow the qfind service: load its snapshots, apply its change events.

use crate::model::{Shared, WM_INDEX_CHANGED};
use qfind_core::proto::{self, kind, Changes, Reload, State, Status, Subscribe};
use qfind_core::store;
use qfind_core::volume::{apply_change, FrnTable};
use qfind_ipc::frame::{read_frame, write_frame};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const PIPE: &str = r"\\.\pipe\qfind-svc";

/// What we hold for one local drive.
struct Held {
    generation: u64,
    /// Number of the next event we expect.
    next_seq: u64,
    frns: FrnTable,
}

pub fn run(shared: Arc<Shared>, local: Vec<u8>) {
    let mut held: HashMap<u8, Held> = HashMap::new();
    let mut warned = false;
    loop {
        let mut conn = match qfind_ipc::pipe::connect(PIPE, Duration::from_secs(3)) {
            Ok(c) => c,
            Err(_) => {
                if !warned {
                    for &d in &local {
                        shared.set_status(d, "검색 중단(재시작 필요)", None);
                    }
                    warned = true;
                }
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        warned = false;
        let mut ok = true;
        for (i, &d) in local.iter().enumerate() {
            let (generation, have_seq) = held.get(&d).map_or((0, 0), |h| (h.generation, h.next_seq.saturating_sub(1)));
            let sub = Subscribe { drive: d, generation, have_seq };
            ok &= write_frame(&mut conn, kind::SUBSCRIBE, i as u64, &sub.encode()).is_ok();
        }
        ok &= write_frame(&mut conn, kind::GO, 0, &[]).is_ok();
        while ok {
            let Ok(f) = read_frame(&mut conn, proto::MAX_PAYLOAD) else { break };
            ok = handle(&shared, &mut held, f.kind, &f.payload);
        }
        // Gap, bad data or the service went away: reconnect and resubscribe.
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Returns false when the stream can no longer be trusted (reconnect).
fn handle(shared: &Shared, held: &mut HashMap<u8, Held>, k: u16, payload: &[u8]) -> bool {
    match k {
        kind::STATUS => {
            let Some(s) = Status::decode(payload) else { return false };
            let text = match s.state {
                State::Enumerating => "목록 정리 중",
                State::Filling => "크기 확인 중",
                State::Live => "실시간",
                State::Error => "오류",
            };
            shared.set_status(s.drive, text, Some(s.items));
            true
        }
        kind::RELOAD => {
            let Some(r) = Reload::decode(payload) else { return false };
            // Load outside every lock: 0.2 s for 1.4 M items.
            let loaded = store::load(std::path::Path::new(&r.path));
            let Ok(Some((vol, h))) = loaded else {
                // Service is mid-save or the file is unreadable: try again.
                std::thread::sleep(Duration::from_secs(1));
                return false;
            };
            if vol.seg.drive != r.drive {
                return false;
            }
            let old = {
                let mut index = shared.index.write().unwrap_or_else(|e| e.into_inner());
                let old = index.put(vol.seg);
                shared.index_changed();
                old
            };
            drop(old); // freed here, outside the lock
            // Trust the file's own header over the message: the service may
            // have compacted between sending Reload and our read. A mismatch
            // then shows up as a gap on the next Changes and we resubscribe.
            held.insert(r.drive, Held { generation: h.generation, next_seq: h.event_seq + 1, frns: vol.frns });
            shared.post(WM_INDEX_CHANGED);
            true
        }
        kind::CHANGES => {
            let Some(c) = Changes::decode(payload) else { return false };
            let Some(h) = held.get_mut(&c.drive) else { return false };
            if c.generation != h.generation || c.first_seq != h.next_seq {
                return false;
            }
            for changes in c.changes.chunks(128) {
                let mut index = shared.index.write().unwrap_or_else(|e| e.into_inner());
                let Some(seg) = index.seg_mut(c.drive) else { return false };
                for ch in changes {
                    let _ = apply_change(seg, &mut h.frns, ch);
                }
                shared.index_changed();
            }
            h.next_seq += c.changes.len() as u64;
            shared.post(WM_INDEX_CHANGED);
            true
        }
        _ => true,
    }
}
