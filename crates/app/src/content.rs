//! `content:낱말` search: look inside hwp/hwpx/pdf/txt files.
//!
//! Text comes from qfind-content-worker, a child process (a hostile or
//! huge file can only hang or crash that process). Each file gets at most
//! FILE_LIMIT; the whole search at most SEARCH_LIMIT. Extracted text is
//! kept in a small cache so typing more letters does not reopen files.

use qfind_core::query::BodyGroup;
use qfind_core::search::Hit;
use qfind_core::text::fold;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

const FILE_LIMIT: Duration = Duration::from_secs(10);
const SEARCH_LIMIT: Duration = Duration::from_secs(30);
const CACHE_BYTES: usize = 32 << 20;
/// Above this many candidate files we ask the user to narrow the search.
pub const MAX_CANDIDATES: usize = 3000;

pub const EXTS: [&str; 7] = ["hwp", "hwpx", "pdf", "txt", "md", "csv", "log"];

/// A file to look into.
pub struct Candidate {
    pub hit: Hit,
    pub satisfied: Vec<usize>,
    pub path: String,
    pub size: u64,
    pub mtime: u32,
}

pub struct Outcome {
    pub hits: Vec<Hit>,
    pub checked: usize,
    /// Cloud-only files we did not download.
    pub skipped_cloud: usize,
    pub timed_out: bool,
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    next_id: u64,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

enum Text {
    Ok(Box<str>),
    Cloud,
    Fail,
}

pub struct ContentSearch {
    worker: Option<Worker>,
    job: Option<isize>,
    cache: HashMap<String, (u64, u32, Box<str>)>,
    cache_bytes: usize,
}

impl ContentSearch {
    pub fn new() -> ContentSearch {
        ContentSearch { worker: None, job: crate::cloud::kill_on_close_job(), cache: HashMap::new(), cache_bytes: 0 }
    }

    pub fn release(&mut self) {
        self.worker = None;
        self.cache = HashMap::new();
        self.cache_bytes = 0;
    }

    fn spawn(&mut self) -> Option<&mut Worker> {
        if self.worker.is_none() {
            let exe = std::env::current_exe().ok()?.parent()?.join("qfind-content-worker.exe");
            let mut child = Command::new(exe)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
                .spawn()
                .ok()?;
            if let Some(j) = self.job {
                unsafe { AssignProcessToJobObject(j as _, child.as_raw_handle() as _) };
            }
            let stdin = child.stdin.take()?;
            let stdout = child.stdout.take()?;
            let (tx, lines) = mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            self.worker = Some(Worker { child, stdin, lines, next_id: 1 });
        }
        self.worker.as_mut()
    }

    /// Ask the worker for one file's text. None = cancelled.
    fn extract(&mut self, path: &str, cancel: &AtomicBool, deadline: Instant) -> Option<Text> {
        let Some(w) = self.spawn() else { return Some(Text::Fail) };
        let id = w.next_id;
        w.next_id += 1;
        if writeln!(w.stdin, "{id}\t{path}").and_then(|_| w.stdin.flush()).is_err() {
            self.worker = None;
            return Some(Text::Fail);
        }
        let until = (Instant::now() + FILE_LIMIT).min(deadline);
        loop {
            if cancel.load(Ordering::Relaxed) {
                // The worker is busy with a file nobody wants now; a fresh
                // one is cheaper than waiting for it.
                self.worker = None;
                return None;
            }
            let w = self.worker.as_mut()?;
            match w.lines.recv_timeout(Duration::from_millis(50)) {
                Ok(line) => {
                    let mut parts = line.splitn(3, '\t');
                    if parts.next() != Some(&id.to_string()) {
                        continue; // answer to an abandoned request
                    }
                    return Some(match (parts.next(), parts.next()) {
                        (Some("OK"), Some(text)) => Text::Ok(fold(text).into_boxed_str()),
                        (Some("ERR"), Some("CloudPlaceholder")) => Text::Cloud,
                        _ => Text::Fail,
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < until => {}
                Err(_) => {
                    self.worker = None; // hung or crashed on this file
                    return Some(Text::Fail);
                }
            }
        }
    }

    /// Keep the candidates whose text contains every needle (already folded).
    pub fn filter(&mut self, cands: Vec<Candidate>, needles: &[BodyGroup], cancel: &AtomicBool) -> Option<Outcome> {
        let deadline = Instant::now() + SEARCH_LIMIT;
        let mut out = Outcome { hits: Vec::new(), checked: 0, skipped_cloud: 0, timed_out: false };
        for c in cands {
            if Instant::now() >= deadline {
                out.timed_out = true;
                break;
            }
            let cached = match self.cache.get(&c.path) {
                Some((size, mtime, text)) if *size == c.size && *mtime == c.mtime => Some(text.clone()),
                _ => None,
            };
            let text = match cached {
                Some(t) => t,
                None => match self.extract(&c.path, cancel, deadline)? {
                    Text::Ok(t) => {
                        self.remember(&c, &t);
                        t
                    }
                    Text::Cloud => {
                        out.skipped_cloud += 1;
                        continue;
                    }
                    Text::Fail => {
                        out.checked += 1;
                        continue;
                    }
                },
            };
            out.checked += 1;
            if needles
                .iter()
                .enumerate()
                .all(|(i, g)| c.satisfied.contains(&i) || g.words.iter().any(|n| text.contains(n.as_str())))
            {
                out.hits.push(c.hit);
            }
        }
        Some(out)
    }

    fn remember(&mut self, c: &Candidate, text: &str) {
        if text.len() > CACHE_BYTES / 4 {
            return;
        }
        if self.cache_bytes + text.len() > CACHE_BYTES {
            // Simple and bounded: start over rather than track recency.
            self.cache.clear();
            self.cache_bytes = 0;
        }
        self.cache_bytes += text.len();
        if let Some(old) = self.cache.insert(c.path.clone(), (c.size, c.mtime, text.into())) {
            self.cache_bytes -= old.2.len();
        }
    }
}

/// Split `content:` terms off the query text. Returns (rest, folded needles).
pub fn split_query(text: &str) -> (String, Vec<BodyGroup>) {
    if !text.contains(':') {
        return (text.to_owned(), vec![]);
    }
    // Leave incomplete IME input and trailing spaces intact on name-only searches.
    if !text.contains("내용:") && !text.to_ascii_lowercase().contains("content:") {
        return (text.to_owned(), vec![]);
    }
    qfind_core::query::body_words(text, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_content_terms() {
        let (rest, n) = split_query("ext:hwp 2학년 content:체험학습 내용:안전");
        assert_eq!(rest, "ext:hwp 2학년");
        assert_eq!(n[0].words, ["체험학습"]);
        assert_eq!(n[1].words, ["안전"]);
    }
}
