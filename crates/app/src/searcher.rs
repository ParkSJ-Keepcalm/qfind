//! Search thread: always works on the newest request only.

use crate::content::{self, Candidate, ContentSearch};
use crate::hits::Hits;
use crate::model::{Shared, WM_RESULTS};
use qfind_core::search::Index;

/// Files among `hits` whose extension the content worker can read.
fn candidates(
    index: &Index,
    hits: &[Hit],
    alternatives: &[(usize, Query)],
    groups: usize,
    cancel: &AtomicBool,
) -> Result<(Vec<Candidate>, Vec<Hit>, usize), search::Cancelled> {
    let mut ready = vec![];
    let mut count = 0;
    let mut out = Vec::new();
    for (i, &h) in hits.iter().enumerate() {
        if i % 256 == 0 && cancel.load(Ordering::Relaxed) {
            return Err(search::Cancelled);
        }
        let Some(seg) = index.seg(h.drive()) else { continue };
        let idx = h.idx();
        let mut satisfied = vec![];
        for (i, q) in alternatives {
            if q.matches(seg, idx) {
                satisfied.push(*i)
            }
        }
        if satisfied.len() == groups {
            ready.push(h);
            continue;
        }
        if seg.is_dir(idx) {
            continue;
        }
        let name = seg.folded(idx);
        let ext = name.rsplit(|&b| b == b'.').next().unwrap_or_default();
        if name.len() == ext.len() || !content::EXTS.iter().any(|e| e.as_bytes() == ext) {
            continue;
        }
        count += 1;
        if count > content::MAX_CANDIDATES {
            continue;
        }
        let Some(path) = seg.display_path(idx) else { continue };
        out.push(Candidate { hit: h, satisfied, path, size: seg.size(idx), mtime: seg.mtime(idx) });
    }
    Ok((out, ready, count))
}
use qfind_core::query::{Query, SearchOptions};
use qfind_core::search::{self, Hit, SortBy};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

#[derive(Clone)]
pub struct Request {
    pub id: u64,
    pub text: String,
    pub mask: u32,
    pub sort: usize,
    pub filters: String,
    pub paths: bool,
    pub exact: bool,
    pub body: bool,
    pub frequent: bool,
    pub folders: Option<String>,
    pub descending: bool,
    pub opts: SearchOptions,
}

pub struct Results {
    pub id: u64,
    pub hits: Hits,
    /// Index version the hits were computed against.
    pub version: u64,
    pub generations: [u64; 26],
    pub millis: f64,
    /// Shown in the status bar (content search summary or advice).
    pub note: Option<String>,
    pub progress: bool,
}

enum Work {
    Search(Request),
    Release,
}

pub struct Searcher {
    pending: mpsc::Sender<Work>,
    latest: AtomicU64,
    cancel: AtomicBool,
    pub done: Mutex<Option<Results>>,
}

impl Searcher {
    pub fn start(shared: Arc<Shared>, opens: crate::jobs::OpenSnapshot) -> Arc<Searcher> {
        let (pending, requests) = mpsc::channel();
        let s = Arc::new(Searcher {
            pending,
            latest: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
            done: Mutex::new(None),
        });
        let me = s.clone();
        std::thread::Builder::new().name("search".into())
            .spawn(move || me.run(&shared, requests, opens)).unwrap();
        s
    }

    /// Replace any waiting request and abandon the running one.
    pub fn submit(&self, r: Request) {
        self.latest.store(r.id, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.pending.send(Work::Search(r));
    }

    pub fn release(&self, id: u64) {
        self.latest.store(id, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.pending.send(Work::Release);
    }

    fn publish(&self, shared: &Shared, results: Results) {
        let mut done = self.done.lock().unwrap();
        if results.id != self.latest.load(Ordering::Acquire) { return; }
        let old = done.replace(results);
        drop(done);
        drop(old);
        shared.post(WM_RESULTS);
    }

    fn run(&self, shared: &Shared, requests: mpsc::Receiver<Work>, opens: crate::jobs::OpenSnapshot) {
        let mut content = ContentSearch::new();
        while let Ok(first) = requests.recv() {
            let mut req = None;
            for work in std::iter::once(first).chain(requests.try_iter()) {
                match work {
                    Work::Search(r) => req = Some(r),
                    Work::Release => {
                        req = None;
                        let old = self.done.lock().unwrap().take();
                        drop(old);
                        content.release();
                    }
                }
                if req.as_ref().is_some_and(|r| r.id == self.latest.load(Ordering::Acquire)) { break; }
            }
            let Some(req) = req else { continue };
            self.cancel.store(false, Ordering::SeqCst);
            if req.id != self.latest.load(Ordering::SeqCst) {
                continue;
            }
            let old = self.done.lock().unwrap().take();
            drop(old);
            let t = Instant::now();
            let (rest, needles) =
                if req.body { qfind_core::query::body_words(&req.text, true) } else { content::split_query(&req.text) };
            let parse = |filters: &str| {
                let mut q = Query::with_modes(&rest, req.opts, req.paths, req.exact);
                q.add(filters, req.opts, false, false);
                q
            };
            let q = parse(&req.filters);
            let index = shared.index.read().unwrap_or_else(|e| e.into_inner());
            let generations = index.generations();
            let version = shared.version.load(Ordering::Acquire);
            let Ok(mut hits) = search::search(&index, &q, req.mask, &self.cancel) else { continue };
            if self.cancel.load(Ordering::Relaxed) {
                continue;
            }
            // ext: excludes directories. Only a mixed selection needs a second, disjoint query.
            if let Some(text) = req.folders {
                let folders = parse(&text);
                let Ok(extra) = search::search(&index, &folders, req.mask, &self.cancel) else { continue };
                hits.extend(extra);
            }
            let sorted = if req.sort == 2 {
                search::during_sort(&self.cancel, |poll| {
                    hits.sort_unstable_by(|&a, &b| {
                        poll.check();
                        match (extension(&index, a), extension(&index, b)) {
                            (Some(a), Some(b)) if req.descending => b.cmp(a),
                            (a, b) => a.cmp(&b),
                        }
                    });
                })
            } else {
                let by = match req.sort {
                    1 => SortBy::Path,
                    3 => SortBy::Size,
                    4 => SortBy::Modified,
                    _ => SortBy::Name,
                };
                search::sort_cancellable(&index, &mut hits, by, req.descending, &self.cancel)
            };
            if sorted.is_err() { continue; }
            let mut note = None;
            if !needles.is_empty() {
                let alternatives = needles
                    .iter()
                    .enumerate()
                    .filter(|(_, g)| !g.names.is_empty())
                    .map(|(i, g)| (i, Query::with_modes(&g.names, req.opts, req.paths, req.exact)))
                    .collect::<Vec<_>>();
                let Ok((cands, ready, count)) = candidates(&index, &hits, &alternatives, needles.len(), &self.cancel)
                    else { continue };
                drop(index);
                if count > content::MAX_CANDIDATES {
                    hits = ready;
                    note = Some(format!(
                        "내용을 볼 문서가 {}개라 너무 많습니다. ext:hwp나 폴더 이름을 함께 적어 좁혀 주세요",
                        count
                    ));
                } else {
                    // Tell the user something is happening: this can take seconds.
                    let n = cands.len();
                    self.publish(shared, Results {
                        id: req.id,
                        hits: Hits::default(),
                        version,
                        generations,
                        millis: 0.0,
                        progress: true,
                        note: Some(format!("문서 {n}개 안을 찾는 중…")),
                    });
                    let Some(o) = content.filter(cands, &needles, &self.cancel) else { continue };
                    if ready.is_empty() {
                        hits = o.hits
                    } else {
                        let keep = ready.into_iter().chain(o.hits).collect::<std::collections::HashSet<_>>();
                        hits.retain(|h| keep.contains(h));
                    }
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
            if req.frequent && req.sort == 0 && !req.descending && hits.len() > 1 {
                let opens = opens.lock().unwrap().clone();
                let index = shared.index.read().unwrap_or_else(|e| e.into_inner());
                if version == shared.version.load(Ordering::Acquire)
                    && search::during_sort(&self.cancel, |poll| opens.rank(&index, &mut hits, || poll.check())).is_err()
                {
                    continue;
                }
            }
            let hits = Hits::new(hits);
            if self.cancel.load(Ordering::Relaxed) { continue; }
            let millis = t.elapsed().as_secs_f64() * 1000.0;
            self.publish(shared, Results { id: req.id, hits, version, generations, millis, note, progress: false });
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

#[test]
fn names_can_satisfy_body_alternatives() {
    use qfind_core::segment::{Segment, NONE};
    let mut s = Segment::new(2);
    let mut hits = vec![];
    for name in ["보고서.jpg", "계획.pdf", "그림.jpg"] {
        hits.push(Hit::new(2, s.push(name, NONE, 0, 1, 1).unwrap()).unwrap());
    }
    let mut index = Index::default();
    index.put(s);
    let (rest, groups) = content::split_query("ㅂㄱㅅ | content:평가");
    assert!(rest.is_empty());
    let (pending, ready, count) = candidates(&index, &hits, &[(0, Query::parse(&groups[0].names))], groups.len(), &AtomicBool::new(false)).unwrap();
    assert_eq!(count, 1);
    assert_eq!(pending[0].hit, hits[1]);
    assert_eq!(ready, [hits[0]]);
}
