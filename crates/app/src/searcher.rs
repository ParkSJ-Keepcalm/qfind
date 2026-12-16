//! Search thread: always works on the newest request only.

use crate::content::{self, Candidate, ContentSearch};
use crate::model::{Shared, WM_RESULTS};
use qfind_core::search::Index;

/// Files among `hits` whose extension the content worker can read.
fn candidates(index: &Index, hits: &[Hit]) -> Vec<Candidate> {
    let mut out = Vec::new();
    for &h in hits {
        let Some(seg) = index.seg(h.drive()) else { continue };
        let idx = h.idx();
        if seg.is_dir(idx) {
            continue;
        }
        let name = seg.folded(idx);
        let ext = name.rsplit(|&b| b == b'.').next().unwrap_or_default();
        if name.len() == ext.len() || !content::EXTS.iter().any(|e| e.as_bytes() == ext) {
            continue;
        }
        if out.len() > content::MAX_CANDIDATES {
            out.push(Candidate { hit: h, path: String::new(), size: 0, mtime: 0 });
            continue; // only counting now
        }
        let Some(path) = seg.display_path(idx) else { continue };
        out.push(Candidate { hit: h, path, size: seg.size(idx), mtime: seg.mtime(idx) });
    }
    out
}
use qfind_core::query::{Query, SearchOptions};
use qfind_core::search::{self, Hit, SortBy};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

#[derive(Clone)]
pub struct Request {
    pub id: u64,
    pub text: String,
    pub mask: u32,
    pub sort: usize,
    pub folders: Option<String>,
    pub descending: bool,
    pub opts: SearchOptions,
}

pub struct Results {
    pub id: u64,
    pub hits: Vec<Hit>,
    /// Index version the hits were computed against.
    pub version: u64,
    pub millis: f64,
    /// Shown in the status bar (content search summary or advice).
    pub note: Option<String>,
}

pub struct Searcher {
    pending: Mutex<Option<Request>>,
    wake: Condvar,
    cancel: AtomicBool,
    pub done: Mutex<Option<Results>>,
}

impl Searcher {
    pub fn start(shared: Arc<Shared>) -> Arc<Searcher> {
        let s = Arc::new(Searcher {
            pending: Mutex::new(None),
            wake: Condvar::new(),
            cancel: AtomicBool::new(false),
            done: Mutex::new(None),
        });
        let me = s.clone();
        std::thread::Builder::new().name("search".into()).spawn(move || me.run(&shared)).unwrap();
        s
    }

    /// Replace any waiting request and abandon the running one.
    pub fn submit(&self, r: Request) {
        // Set the flag while holding the lock: the thread clears it under the
        // same lock when it takes a request, so a cancel can never land on
        // the request that was just taken (that one is the newest).
        let mut p = self.pending.lock().unwrap();
        *p = Some(r);
        self.cancel.store(true, Ordering::Relaxed);
        drop(p);
        self.wake.notify_one();
    }

    fn run(&self, shared: &Shared) {
        let mut content = ContentSearch::new();
        loop {
            let req = {
                let mut p = self.pending.lock().unwrap();
                while p.is_none() {
                    p = self.wake.wait(p).unwrap();
                }
                self.cancel.store(false, Ordering::Relaxed);
                p.take().unwrap()
            };
            let t = Instant::now();
            let (rest, needles) = content::split_query(&req.text);
            let q = Query::parse_with(&rest, req.opts);
            let index = shared.index.read().unwrap_or_else(|e| e.into_inner());
            let version = shared.version.load(Ordering::Acquire);
            let Ok(mut hits) = search::search(&index, &q, req.mask, &self.cancel) else { continue };
            if self.cancel.load(Ordering::Relaxed) {
                continue;
            }
            // ext: excludes directories. Only a mixed selection needs a second, disjoint query.
            if let Some(text) = req.folders {
                let folders = Query::parse_with(&content::split_query(&text).0, req.opts);
                let Ok(extra) = search::search(&index, &folders, req.mask, &self.cancel) else { continue };
                hits.extend(extra);
            }
            if req.sort == 2 {
                // Like core sorts, keep folders first in either direction.
                if req.descending {
                    hits.sort_unstable_by_key(|&h| extension(&index, h).map(std::cmp::Reverse));
                } else {
                    hits.sort_unstable_by_key(|&h| extension(&index, h));
                }
            } else {
                let by = match req.sort {
                    1 => SortBy::Path,
                    3 => SortBy::Size,
                    4 => SortBy::Modified,
                    _ => SortBy::Name,
                };
                search::sort(&index, &mut hits, by, req.descending);
            }
            let mut note = None;
            if !needles.is_empty() {
                let cands = candidates(&index, &hits);
                drop(index);
                if cands.len() > content::MAX_CANDIDATES {
                    hits.clear();
                    note = Some(format!(
                        "내용을 볼 문서가 {}개라 너무 많습니다. ext:hwp나 폴더 이름을 함께 적어 좁혀 주세요",
                        cands.len()
                    ));
                } else {
                    // Tell the user something is happening: this can take seconds.
                    let n = cands.len();
                    *self.done.lock().unwrap() = Some(Results {
                        id: req.id,
                        hits: Vec::new(),
                        version,
                        millis: 0.0,
                        note: Some(format!("문서 {n}개 안을 찾는 중…")),
                    });
                    shared.post(WM_RESULTS);
                    let Some(o) = content.filter(cands, &needles, &self.cancel) else { continue };
                    hits = o.hits;
                    let mut text = format!("문서 {}개 안을 찾음", o.checked);
                    if o.skipped_cloud > 0 {
                        text.push_str(&format!(", 내려받지 않은 클라우드 문서 {}개는 건너뜀", o.skipped_cloud));
                    }
                    if o.timed_out {
                        text.push_str(", 시간이 오래 걸려 일부만 확인");
                    }
                    note = Some(text);
                }
            } else {
                drop(index);
            }
            if self.cancel.load(Ordering::Relaxed) {
                continue;
            }
            let millis = t.elapsed().as_secs_f64() * 1000.0;
            *self.done.lock().unwrap() = Some(Results { id: req.id, hits, version, millis, note });
            shared.post(WM_RESULTS);
        }
    }
}

fn extension(index: &Index, h: Hit) -> Option<&[u8]> {
    let seg = index.seg(h.drive())?;
    if seg.is_dir(h.idx()) {
        return None;
    }
    let mut parts = seg.folded(h.idx()).rsplitn(2, |&b| b == b'.');
    let ext = parts.next().unwrap_or_default();
    Some(if parts.next().is_some() { ext } else { &[] })
}

#[test]
fn sort_keys_are_folded_extensions() {
    use qfind_core::segment::{flag, Segment, NONE};
    let mut seg = Segment::new(2);
    let dir = seg.push("folder.txt", NONE, flag::DIR, 0, 0).unwrap();
    let file = seg.push("a.b.PDF", dir, 0, 0, 0).unwrap();
    let plain = seg.push("README", dir, 0, 0, 0).unwrap();
    let mut index = Index::default();
    index.put(seg);
    let key = |i| extension(&index, Hit::new(2, i).unwrap());
    assert_eq!(key(dir), None);
    assert_eq!(key(file), Some(&b"pdf"[..]));
    assert_eq!(key(plain), Some(&b""[..]));
}
