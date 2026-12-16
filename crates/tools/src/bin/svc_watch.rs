//! Connect to qfind-svc as a normal user, follow drive C:, and report.
//! Usage: svc_watch SECONDS

use qfind_core::proto::{self, kind, Changes, Reload, Status, Subscribe};
use qfind_core::store;
use qfind_core::volume::Volume;
use qfind_ipc::frame::{read_frame, write_frame};
use std::time::{Duration, Instant};

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    let end = Instant::now() + Duration::from_secs(secs);
    let mut vol: Option<Volume> = None;
    let mut next_seq = 0u64;
    while Instant::now() < end {
        let mut conn = match qfind_ipc::pipe::connect(r"\\.\pipe\qfind-svc", Duration::from_secs(5)) {
            Ok(c) => c,
            Err(e) => {
                println!("connect: {e}");
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        let gen = vol.as_ref().map_or(0, |v| v.generation);
        let sub = Subscribe { drive: 2, generation: gen, have_seq: next_seq.saturating_sub(1) };
        write_frame(&mut conn, kind::SUBSCRIBE, 1, &sub.encode()).unwrap();
        write_frame(&mut conn, kind::GO, 2, &[]).unwrap();
        println!("subscribed gen={gen} have={}", sub.have_seq);
        while Instant::now() < end {
            let f = match read_frame(&mut conn, proto::MAX_PAYLOAD) {
                Ok(f) => f,
                Err(e) => {
                    println!("read: {e}");
                    break;
                }
            };
            match f.kind {
                kind::STATUS => println!("status {:?}", Status::decode(&f.payload)),
                kind::RELOAD => {
                    let r = Reload::decode(&f.payload).unwrap();
                    let t = Instant::now();
                    match store::load(std::path::Path::new(&r.path)) {
                        Ok(Some((v, h))) => {
                            println!(
                                "reload gen={} seq={} from {}: {} items in {:.2}s (header seq {})",
                                r.generation,
                                r.snapshot_seq,
                                r.path,
                                v.seg.live_count(),
                                t.elapsed().as_secs_f64(),
                                h.event_seq
                            );
                            next_seq = h.event_seq + 1;
                            vol = Some(v);
                        }
                        other => println!("reload failed: {:?}", other.err()),
                    }
                }
                kind::CHANGES => {
                    let c = Changes::decode(&f.payload).unwrap();
                    if c.first_seq != next_seq {
                        println!("GAP: expected {next_seq}, got {}", c.first_seq);
                        break;
                    }
                    let mut unknown = 0;
                    if let Some(v) = vol.as_mut() {
                        for ch in &c.changes {
                            if v.apply(ch).is_err() {
                                unknown += 1;
                            }
                        }
                    }
                    next_seq += c.changes.len() as u64;
                    let sample = c.changes.iter().find_map(|ch| match ch {
                        qfind_core::volume::Change::Upsert { name, .. } => Some(name.clone()),
                        _ => None,
                    });
                    println!(
                        "changes {}..{} ({} ignored) live={} e.g. {:?}",
                        c.first_seq,
                        next_seq - 1,
                        unknown,
                        vol.as_ref().map_or(0, |v| v.seg.live_count()),
                        sample
                    );
                }
                k => println!("unknown frame {k}"),
            }
        }
    }
    // Optional: print full paths of live items whose name contains NEEDLE.
    if let (Some(needle), Some(v)) = (std::env::args().nth(2), vol.as_ref()) {
        let needle = needle.to_lowercase();
        let seg = &v.seg;
        for idx in 0..seg.len() as u32 {
            if seg.is_live(idx) && memchr_contains(seg.folded(idx), needle.as_bytes()) {
                println!("found: {:?}", seg.display_path(idx));
            }
        }
    }
}

fn memchr_contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}
