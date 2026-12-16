use crate::model::{Shared, WM_INDEX_CHANGED};
use qfind_core::segment::{filetime_to_secs, flag, Segment, NONE};
use qfind_core::text::fold;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::process::{Command, Stdio};
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::{JobObjects::AssignProcessToJobObject, Threading::CREATE_NO_WINDOW};

const LIMIT: usize = 5000;
const WRITE_BATCH: usize = 64;
const BATCH: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
enum Event {
    Add(String, bool, u64, u32),
    Delete(String),
    Rename(String, String),
    Modify(String, u64, u32),
}

// None means loss of sync, including malformed worker output.
fn parse(line: &str) -> Option<Event> {
    let path = |p: &str| {
        p.split('\\').all(|s| !matches!(s, "" | "." | "..") && !s.contains([':', '/']))
            .then(|| p.to_owned())
    };
    match line.split('\t').collect::<Vec<_>>().as_slice() {
        ["A", kind @ ("d" | "f"), size, time, p] =>
            Some(Event::Add(path(p)?, *kind == "d", size.parse().ok()?, filetime_to_secs(time.parse().ok()?))),
        ["D", p] => Some(Event::Delete(path(p)?)),
        ["N", a, b] => Some(Event::Rename(path(a)?, path(b)?)),
        ["M", size, time, p] =>
            Some(Event::Modify(path(p)?, size.parse().ok()?, filetime_to_secs(time.parse().ok()?))),
        _ => None,
    }
}

fn coalesce(events: Vec<Event>) -> Vec<Event> {
    let mut adds = HashMap::new();
    let mut mods = HashMap::new();
    let mut out = Vec::new();
    for e in events {
        let i = out.len();
        match &e {
            Event::Modify(p, ..) => {
                if let Some(j) = mods.insert(fold(p), i) { out[j] = None }
            }
            Event::Add(p, ..) => {
                let key = fold(p);
                mods.remove(&key);
                adds.entry(key).or_insert(i);
            }
            Event::Delete(p) => {
                let key = fold(p);
                if let Some(j) = mods.remove(&key) { out[j] = None }
                if let Some(j) = adds.remove(&key) {
                    out[j] = None;
                    continue
                }
            }
            // A folder rename can change any descendant path.
            Event::Rename(..) => { adds.clear(); mods.clear(); }
        }
        out.push(Some(e));
    }
    out.into_iter().flatten().collect()
}

// The scanner enumerates siblings consecutively. Store just one range per
// non-empty directory and a sparse overlay for newly added/moved children.
#[derive(Default)]
struct Children {
    ranges: Vec<(u32, u32, u32)>,
    extra: HashMap<u32, Vec<u32>>,
}

impl Children {
    fn build(s: &Segment) -> Self {
        let mut result = Self::default();
        let mut start = 0;
        while start < s.len() as u32 {
            let parent = s.parent(start);
            let mut end = start + 1;
            while end < s.len() as u32 && s.parent(end) == parent { end += 1 }
            result.ranges.push((parent, start, end));
            start = end;
        }
        result.ranges.sort_unstable();
        result.ranges.shrink_to_fit();
        result
    }

    fn children<'a>(&'a self, s: &'a Segment, parent: u32) -> impl Iterator<Item=u32> + 'a {
        let pos = self.ranges.partition_point(|r| r.0 < parent);
        self.ranges[pos..].iter().take_while(move |r| r.0 == parent)
            .flat_map(|&(_, a, b)| a..b)
            .chain(self.extra.get(&parent).into_iter().flatten().copied().filter(move |&i| {
                !self.ranges[pos..].iter().take_while(|r| r.0 == parent).any(|&(_, a, b)| (a..b).contains(&i))
            }))
            .filter(move |&i| s.is_live(i) && s.parent(i) == parent)
    }

    fn lookup<'a>(&self, s: &Segment, path: &'a str) -> Result<Option<(u32, &'a str, Option<u32>)>, ()> {
        let mut parent = NONE;
        let mut parts = path.split('\\').peekable();
        while let Some(name) = parts.next() {
            let key = fold(name);
            let mut matches = self.children(s, parent).filter(|&i| s.folded(i) == key.as_bytes());
            let idx = matches.next();
            if matches.any(|i| Some(i) != idx) { return Err(()) }
            if parts.peek().is_none() { return Ok(Some((parent, name, idx))) }
            let Some(dir) = idx.filter(|&i| s.is_dir(i)) else { return Ok(None) };
            parent = dir;
        }
        Err(())
    }

    fn delete_order(&self, s: &Segment, path: &str) -> Result<Vec<u32>, ()> {
        let Some(root) = self.lookup(s, path)?.ok_or(())?.2 else { return Ok(Vec::new()) };
        let mut items = vec![root];
        let mut i = 0;
        while let Some(&item) = items.get(i) {
            if s.is_dir(item) { items.extend(self.children(s, item)); }
            i += 1;
        }
        Ok(items)
    }

    fn apply(&mut self, s: &mut Segment, event: &Event) -> Result<(), ()> {
        match event {
            Event::Add(p, dir, size, time) => {
                let (parent, name, found) = self.lookup(s, p)?.ok_or(())?;
                if let Some(i) = found {
                    if *dir != s.is_dir(i) { return Err(()) }
                    s.rename(i, name).map_err(|_| ())?;
                    s.set_size(i, *size);
                    s.set_meta(i, s.flags(i), *time);
                } else {
                    let flags = if *dir { flag::DIR } else { 0 };
                    let i = s.push(name, parent, flags, *size, *time).map_err(|_| ())?;
                    self.extra.entry(parent).or_default().push(i);
                }
            }
            Event::Modify(p, size, time) => {
                // A delayed metadata update can arrive after the file or its parent was removed.
                let Some((_, _, Some(i))) = self.lookup(s, p)? else { return Ok(()) };
                s.set_size(i, *size);
                s.set_meta(i, s.flags(i), *time);
            }
            Event::Delete(p) => {
                for i in self.delete_order(s, p)?.into_iter().rev() { s.delete(i); }
            }
            Event::Rename(a, b) => {
                let (parent, name, dest) = self.lookup(s, b)?.ok_or(())?;
                let Some(i) = self.lookup(s, a)?.ok_or(())?.2 else {
                    // The scan may already include this rename.
                    return dest.map(|_| ()).ok_or(())
                };
                if dest.is_some_and(|j| j != i) { return Err(()) }
                if parent != s.parent(i) {
                    let mut ancestor = parent;
                    while ancestor != NONE {
                        if ancestor == i { return Err(()) }
                        ancestor = s.parent(ancestor);
                    }
                    if !s.set_parent(i, parent) { return Err(()) }
                    let children = self.extra.entry(parent).or_default();
                    if !children.contains(&i) { children.push(i); }
                }
                s.rename(i, name).map_err(|_| ())?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    lookup: Option<Children>,
    replay: Option<Vec<Event>>,
}

#[derive(Default)]
pub struct Watch {
    state: Mutex<State>,
    dirty: AtomicBool,
}

impl Watch {
    pub fn requested(&self) -> bool { self.dirty.load(Ordering::Acquire) }

    pub fn begin_scan(&self) {
        let mut state = self.state.lock().unwrap();
        self.dirty.store(false, Ordering::Release);
        state.replay = Some(Vec::new());
    }

    pub fn end_scan(&self) { self.state.lock().unwrap().replay = None }

    pub fn install(&self, shared: &Shared, mut seg: Segment, label: &str) {
        let drive = seg.drive;
        let mut state = self.state.lock().unwrap();
        state.lookup = None;
        if let Some(events) = state.replay.take().filter(|v| !v.is_empty()) {
            let mut lookup = Children::build(&seg);
            for e in events {
                if lookup.apply(&mut seg, &e).is_err() { self.dirty.store(true, Ordering::Release) }
            }
            state.lookup = Some(lookup);
        }
        let n = seg.live_count() as u64;
        let old = {
            let mut index = shared.index.write().unwrap_or_else(|e| e.into_inner());
            let old = index.put(seg);
            shared.index_changed();
            old
        };
        shared.set_status(drive, label, Some(n));
        drop(state);
        drop(old);
        shared.post(WM_INDEX_CHANGED);
    }

    fn flush(&self, shared: &Shared, drive: u8, events: Vec<Event>) {
        if events.is_empty() { return }
        // Preserve both halves of a transient add/delete for replay. The
        // scanner may have seen the item between those notifications.
        let mut state = self.state.lock().unwrap();
        if let Some(replay) = &mut state.replay {
            if replay.len() + events.len() <= LIMIT {
                replay.extend_from_slice(&events);
            } else {
                state.replay = None;
                self.dirty.store(true, Ordering::Release);
            }
        }
        let events = coalesce(events);
        if events.is_empty() { return }
        let lookup = state.lookup.get_or_insert_with(|| {
            let index = shared.index.read().unwrap_or_else(|e| e.into_inner());
            Children::build(index.seg(drive).unwrap())
        });
        for batch in events.split_inclusive(|e| matches!(e, Event::Delete(_))) {
            let (delete, edits) = match batch.split_last() {
                Some((Event::Delete(path), edits)) => (Some(path), edits),
                _ => (None, batch),
            };
            for edits in edits.chunks(WRITE_BATCH) {
                let mut index = shared.index.write().unwrap_or_else(|e| e.into_inner());
                let seg = index.seg_mut(drive).unwrap();
                for e in edits {
                    if lookup.apply(seg, e).is_err() { self.dirty.store(true, Ordering::Release) }
                }
                shared.index_changed();
            }
            if let Some(path) = delete {
                let items = {
                    let index = shared.index.read().unwrap_or_else(|e| e.into_inner());
                    lookup.delete_order(index.seg(drive).unwrap(), path)
                };
                match items {
                    Ok(items) => for items in items.rchunks(WRITE_BATCH) {
                        let mut index = shared.index.write().unwrap_or_else(|e| e.into_inner());
                        let seg = index.seg_mut(drive).unwrap();
                        for &i in items.iter().rev() { seg.delete(i); }
                        shared.index_changed();
                    },
                    Err(()) => self.dirty.store(true, Ordering::Release),
                }
            }
        }
        let n = shared.index.read().unwrap_or_else(|e| e.into_inner()).seg(drive).unwrap().live_count() as u64;
        if let Some(d) = shared.drives.lock().unwrap().iter_mut().find(|d| d.drive == drive) {
            d.items = n;
        }
        shared.post(WM_INDEX_CHANGED);
    }
}

pub fn start(shared: Arc<Shared>, drive: u8, job: Option<isize>) -> Arc<Watch> {
    let watch = Arc::new(Watch::default());
    let w = watch.clone();
    std::thread::spawn(move || {
        let mut failures = 0usize;
        let mut retry = Instant::now();
        let mut reconnect = false;
        loop {
            if !shared.cloud_live.load(Ordering::Acquire) {
                w.state.lock().unwrap().lookup = None;
                retry = Instant::now();
                failures = 0;
            } else if Instant::now() >= retry &&
                shared.index.read().unwrap_or_else(|e| e.into_inner()).seg(drive).is_some() {
                let start = Instant::now();
                if let Some(job) = job { w.session(&shared, drive, job, reconnect); }
                reconnect = true;
                if !shared.cloud_live.load(Ordering::Acquire) { continue }
                if start.elapsed() >= Duration::from_secs(600) { failures = 0 }
                if failures == 1 {
                    let path = crate::settings::app_dir().join("app.log");
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                        let _ = writeln!(f, "{}: watch worker repeatedly stopped, retrying", (b'A'+drive) as char);
                    }
                }
                retry = Instant::now() + Duration::from_secs([30, 120, 600][failures.min(2)]);
                failures += 1;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    watch
}

impl Watch {
    fn session(&self, shared: &Shared, drive: u8, job: isize, reconnect: bool) {
        let Ok(exe) = std::env::current_exe() else { return };
        let Ok(mut child) = Command::new(exe.with_file_name("qfind-watch-worker.exe"))
            .arg(format!("{}:\\", (b'A'+drive) as char))
            .stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW).spawn() else { return };
        if unsafe { AssignProcessToJobObject(job as _, child.as_raw_handle() as _) } != 0 {
            let stdout = child.stdout.take().unwrap();
            let (tx, rx) = mpsc::sync_channel(1024);
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() { break }
                }
            });
            self.listen(shared, drive, rx, reconnect);
        }
        let _ = child.kill();
        // TerminateProcess can return before a hung driver releases I/O.
        // Dropping the Windows child handle must not stall the supervisor.
    }

    fn listen(&self, shared: &Shared, drive: u8, rx: mpsc::Receiver<String>, mut reconnect: bool) {
        let mut last = Instant::now();
        let mut batch = Vec::new();
        let mut lost = false;
        let mut deadline = Instant::now() + BATCH;
        while shared.cloud_live.load(Ordering::Acquire) && last.elapsed() < Duration::from_secs(30) {
            let wait = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(line) => {
                    last = Instant::now();
                    if reconnect {
                        // Once monitoring is armed, close the gap left by downtime.
                        self.dirty.store(true, Ordering::Release);
                        reconnect = false;
                    }
                    if line != "H" && !lost {
                        match parse(&line) {
                            Some(e) if batch.len() < LIMIT => batch.push(e),
                            _ => {
                                lost = true;
                                batch.clear();
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= deadline {
                if lost { self.dirty.store(true, Ordering::Release) }
                self.flush(shared, drive, std::mem::take(&mut batch));
                lost = false;
                deadline = Instant::now() + BATCH;
            }
        }
        if lost { self.dirty.store(true, Ordering::Release) }
        self.flush(shared, drive, batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_batch() {
        assert_eq!(parse("A\td\t0\t116444736020000000\t한 글"), Some(Event::Add("한 글".into(), true, 0, 2)));
        assert_eq!(parse("N\ta\tb"), Some(Event::Rename("a".into(), "b".into())));
        for bad in ["O", "D\t", "M\tx\t0\ta", "D\t..\\a", "N\ta"] { assert_eq!(parse(bad), None) }
        let events = ["A\tf\t0\t0\tx", "M\t1\t0\ty", "M\t2\t0\tx", "D\tX", "M\t3\t0\tY"];
        assert_eq!(coalesce(events.into_iter().map(|s| parse(s).unwrap()).collect()),
                   vec![Event::Modify("Y".into(), 3, 0)]);
    }

    #[test]
    fn replay_and_subtree() {
        let shared = Shared::new(vec![]);
        let w = Watch::default();
        let snapshot = || {
            let mut s = Segment::new(2);
            s.push("folder", NONE, flag::DIR, 0, 0).unwrap();
            s.push("file", 0, 0, 0, 0).unwrap();
            s
        };
        w.install(&shared, snapshot(), "");
        w.begin_scan();
        let send = |line| w.flush(&shared, 2, vec![parse(line).unwrap()]);
        send("N\tfolder\tNew");
        send("M\t17\t0\tnew\\File");
        w.install(&shared, snapshot(), "");
        assert_eq!(shared.index.read().unwrap().seg(2).unwrap().size(1), 17);
        assert!(!w.requested());
        send("D\tnew");
        assert!(shared.index.read().unwrap().seg(2).unwrap().is_empty());
        send("A\tf\t0\t0\tmissing\\file");
        assert!(w.requested());
    }

    #[test]
    fn delayed_modifications_after_delete_are_harmless() {
        let shared = Shared::new(vec![]);
        let w = Watch::default();
        let snapshot = || {
            let mut s = Segment::new(2);
            s.push("folder", NONE, flag::DIR, 0, 0).unwrap();
            s.push("a", 0, 0, 0, 0).unwrap();
            s.push("b", 0, 0, 0, 0).unwrap();
            s
        };
        w.install(&shared, snapshot(), "");
        w.begin_scan();
        let send = |lines: &[&str]| w.flush(&shared, 2, lines.iter().map(|line| parse(line).unwrap()).collect());
        send(&["M\t4\t0\tfolder\\a", "D\tfolder\\a", "M\t5\t0\tfolder\\a"]);
        send(&["D\tfolder"]);
        send(&["M\t8\t0\tfolder\\b"]);
        assert!(!w.requested());
        assert!(shared.index.read().unwrap().seg(2).unwrap().is_empty());
        w.install(&shared, snapshot(), "");
        assert!(!w.requested());
        assert!(shared.index.read().unwrap().seg(2).unwrap().is_empty());
    }

    #[test]
    fn loss_requests_scan_without_partial_batch() {
        let shared = Shared::new(vec![]);
        shared.cloud_live.store(true, Ordering::Release);
        let w = Watch::default();
        w.install(&shared, Segment::new(2), "");
        for count in [1, LIMIT + 1] {
            w.begin_scan();
            let (tx, rx) = mpsc::channel();
            tx.send("H".into()).unwrap();
            for _ in 0..count { tx.send("A\tf\t1\t0\tx".into()).unwrap() }
            if count == 1 { tx.send("O".into()).unwrap() }
            drop(tx);
            w.listen(&shared, 2, rx, false);
            assert!(w.requested());
            assert!(shared.index.read().unwrap().seg(2).unwrap().is_empty());
        }
    }

    #[test]
    #[ignore = "synthetic memory measurement"]
    fn memory() {
        let mut s = Segment::new(2);
        for i in 0..40000 { s.push(&i.to_string(), NONE, flag::DIR, 0, 0).unwrap(); }
        for i in 0..40000 {
            for j in 0..15 { s.push(&j.to_string(), i, 0, 0, 0).unwrap(); }
        }
        let c = Children::build(&s);
        println!("{} slots, {} ranges, {} bytes", s.len(), c.ranges.len(),
                 std::mem::size_of_val(&c) + c.ranges.capacity()*std::mem::size_of::<(u32,u32,u32)>());
    }
}
