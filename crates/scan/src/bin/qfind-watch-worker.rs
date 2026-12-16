use std::collections::{BTreeMap, HashMap};
use std::io;
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{GetLastError, ERROR_IO_INCOMPLETE, ERROR_NOTIFY_ENUM_DIR, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    Storage::FileSystem::*,
    System::IO::{GetOverlappedResultEx, OVERLAPPED},
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const RECHECK_LIMIT: usize = 2000;
const RECHECK_AT: [Duration; 3] = [
    Duration::from_secs(3), Duration::from_secs(15), Duration::from_secs(60),
];
type Metadata = (u64, u64);
type CheckKey = (Instant, u64);

struct Pending {
    key: CheckKey,
    step: usize,
    last: Option<Metadata>,
    stable: u8,
}

#[derive(Default)]
struct Rechecks {
    paths: HashMap<String, Pending>,
    stages: [BTreeMap<CheckKey, String>; RECHECK_AT.len()],
    sequence: u64,
}

impl Rechecks {
    fn remove(&mut self, path: &str) {
        if let Some(p) = self.paths.remove(path) {
            self.stages[p.step].remove(&p.key);
        }
    }

    fn enqueue(&mut self, path: String, now: Instant, last: Option<Metadata>) {
        self.remove(&path);
        if self.paths.len() == RECHECK_LIMIT {
            let (_, step) = self.stages.iter().enumerate()
                .filter_map(|(i, stage)| stage.first_key_value().map(|(key, _)| (*key, i)))
                .min().unwrap();
            let (_, oldest) = self.stages[step].pop_first().unwrap();
            self.paths.remove(&oldest);
        }
        let key = (now, self.sequence);
        self.sequence += 1;
        self.stages[0].insert(key, path.clone());
        self.paths.insert(path, Pending { key, step: 0, last, stable: 0 });
    }

    fn observed(&mut self, path: &str, meta: Metadata) {
        if let Some(p) = self.paths.get_mut(path) {
            if p.last != Some(meta) {
                p.last = Some(meta);
                p.stable = 0;
            }
        }
    }

    fn rename(&mut self, from: &str, to: String, now: Instant, file: bool) {
        self.remove(from);
        // The rename line carries no metadata for the target.
        if file { self.enqueue(to, now, None) } else { self.remove(&to) }
    }

    fn next_due(&self) -> Option<(Instant, usize)> {
        self.stages.iter().enumerate().filter_map(|(i, stage)| {
            stage.first_key_value().map(|(&(start, _), _)| (start + RECHECK_AT[i], i))
        }).min()
    }

    fn check(&mut self, now: Instant, stat: impl FnOnce(&str) -> Option<Metadata>,
             emit: impl FnOnce(&str, Metadata)) {
        let Some((_, step)) = self.next_due().filter(|&(due, _)| due <= now) else { return };
        let (key, path) = self.stages[step].pop_first().unwrap();
        let Some(meta) = stat(&path) else {
            self.paths.remove(&path);
            return;
        };
        let p = self.paths.get_mut(&path).unwrap();
        if p.last == Some(meta) {
            p.stable += 1;
        } else {
            emit(&path, meta);
            p.last = Some(meta);
            p.stable = 0;
        }
        p.step += 1;
        if p.stable == 2 || p.step == RECHECK_AT.len() {
            self.paths.remove(&path);
        } else {
            self.stages[p.step].insert(key, path);
        }
    }
}

#[derive(Default)]
struct Pair(Option<String>);

impl Pair {
    fn accept(&mut self, action: u32, path: String, mut emit: impl FnMut(u32, String, Option<String>)) {
        let old = self.0.take();
        if action == FILE_ACTION_RENAMED_NEW_NAME {
            emit(action, path, old);
            return;
        }
        if let Some(p) = old {
            emit(FILE_ACTION_REMOVED, p, None);
        }
        if action == FILE_ACTION_RENAMED_OLD_NAME {
            self.0 = Some(path);
        } else {
            emit(action, path, None);
        }
    }
}

fn stat(root: &str, path: &str) -> io::Result<(bool, Metadata)> {
    let mut a: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileAttributesExW(
            wide(&format!("{root}\\{path}")).as_ptr(),
            GetFileExInfoStandard,
            (&mut a as *mut WIN32_FILE_ATTRIBUTE_DATA).cast(),
        )
    };
    if ok == 0 { return Err(io::Error::last_os_error()) }
    let dir = a.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let size = if dir { 0 } else { (a.nFileSizeHigh as u64) << 32 | a.nFileSizeLow as u64 };
    let t = a.ftLastWriteTime;
    let time = (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
    Ok((dir, (size, time)))
}

fn report(root: &str, action: u32, path: String, old: Option<String>, pending: &mut Rechecks) {
    if action == FILE_ACTION_REMOVED {
        pending.remove(&path);
        println!("D\t{path}");
        return;
    }
    let data = stat(root, &path);
    if let Some(from) = old {
        println!("N\t{from}\t{path}");
        pending.rename(&from, path, Instant::now(), matches!(data, Ok((false, _))));
        return;
    }
    let (dir, (size, time)) = match data {
        Ok(data) => data,
        Err(err) => {
            // A transient file may already be gone. Never invent its type.
            if action != FILE_ACTION_MODIFIED || err.kind() != io::ErrorKind::NotFound {
                println!("O");
            }
            return;
        }
    };
    let modified = action == FILE_ACTION_MODIFIED;
    let tag = if modified { "M" } else if dir { "A\td" } else { "A\tf" };
    println!("{tag}\t{size}\t{time}\t{path}");
    if dir {
        pending.remove(&path);
    } else if !modified || size == 0 {
        pending.enqueue(path, Instant::now(), Some((size, time)));
    } else {
        pending.observed(&path, (size, time));
    }
}

// FILE_NOTIFY_INFORMATION starts with three DWORDs followed by a UTF-16 name.
fn records(mut words: &[u32], mut bytes: usize, pair: &mut Pair, root: &str,
           pending: &mut Rechecks) -> Option<()> {
    loop {
        let &[next, action, len, ..] = words else { return None };
        let end = 12 + len as usize;
        if end > bytes || len % 2 != 0 || len == 0 || !(1..=5).contains(&action) {
            return None;
        }
        let data = words.get(3..end.div_ceil(4))?;
        // The checked DWORD slice is aligned and contains the complete name.
        let name = unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u16>(), len as usize / 2) };
        let path = String::from_utf16(name).ok()?;
        if path.contains(['\t', '\r', '\n']) { return None }
        if action == FILE_ACTION_RENAMED_OLD_NAME { pending.remove(&path) }
        pair.accept(action, path, |a, p, o| report(root, a, p, o, pending));
        if next == 0 { return Some(()) }
        if next % 4 != 0 || (next as usize) < end { return None }
        bytes = bytes.checked_sub(next as usize)?;
        words = words.get(next as usize / 4..)?;
    }
}

fn fatal() -> ! {
    std::process::exit(2)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let root = args.next().unwrap_or_else(|| fatal());
    let root = if root.starts_with(r"\\?\") { root } else { format!(r"\\?\{root}") };
    let h = unsafe {
        CreateFileW(
            wide(&root).as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE { fatal() }
    let mut buf = vec![0u32; 16384];
    let mut pair = Pair::default();
    let mut pending = Rechecks::default();
    let mut next_beat = Instant::now();
    let root = root.trim_end_matches('\\');
    let check = |pending: &mut Rechecks| {
        pending.check(Instant::now(), |path| {
            let (dir, meta) = stat(root, path).ok()?;
            (!dir).then_some(meta)
        }, |path, (size, time)| println!("M\t{size}\t{time}\t{path}"));
    };
    let mut filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
    // With names only, the local integration test sees only the re-stat M.
    if args.next().as_deref() != Some("--names-only") {
        filter |= FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
    }
    loop {
        // One outstanding operation on this handle. Keep both allocations
        // stable through timeouts. Fatal errors terminate the entire worker.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            ReadDirectoryChangesW(
                h, buf.as_mut_ptr().cast(), 65536, 1, filter, std::ptr::null_mut(), &mut ov, None,
            )
        };
        if ok == 0 { fatal() }
        let mut got = 0;
        loop {
            if Instant::now() >= next_beat {
                println!("H");
                next_beat = Instant::now() + Duration::from_secs(5);
            }
            let wait = if pair.0.is_none() && pending.next_due().is_some_and(|(due, _)| due <= Instant::now()) {
                0
            } else { 250 };
            if unsafe { GetOverlappedResultEx(h, &ov, &mut got, wait, 0) } != 0 { break }
            match unsafe { GetLastError() } {
                ERROR_IO_INCOMPLETE if wait == 0 => check(&mut pending),
                WAIT_TIMEOUT => {
                    if let Some(old) = pair.0.take() {
                        report(root, FILE_ACTION_REMOVED, old, None, &mut pending);
                    }
                    check(&mut pending);
                }
                ERROR_NOTIFY_ENUM_DIR => {
                    got = 0;
                    break;
                }
                _ => fatal(),
            }
        }
        if got == 0 || records(&buf, got as usize, &mut pair, root, &mut pending).is_none() {
            pair.0 = None;
            pending = Rechecks::default();
            println!("O");
        }
        check(&mut pending);
    }
}

#[test]
fn rename_pair_and_orphans() {
    let mut p = Pair::default();
    let mut out = vec![];
    for (a, n) in [(4, "a"), (5, "b"), (4, "c"), (1, "d"), (5, "e")] {
        p.accept(a, n.into(), |a, n, o| out.push((a, n, o)));
    }
    assert_eq!(out, vec![
        (5, "b".into(), Some("a".into())),
        (2, "c".into(), None),
        (1, "d".into(), None),
        (5, "e".into(), None),
    ]);
}

#[test]
fn rechecks_compare_size_and_time_on_schedule() {
    let start = Instant::now();
    let at = |secs| start + Duration::from_secs(secs);
    let mut pending = Rechecks::default();
    pending.enqueue("file".into(), start, Some((0, 1)));
    let mut emitted = Vec::new();
    for (before, due, meta) in [(2, 3, (4, 1)), (14, 15, (4, 2)), (59, 60, (5, 2))] {
        pending.check(at(before), |_| panic!("early stat"), |_, _| unreachable!());
        pending.check(at(due), |path| { assert_eq!(path, "file"); Some(meta) },
                      |_, meta| emitted.push(meta));
    }
    assert_eq!(emitted, [(4, 1), (4, 2), (5, 2)]);
    assert!(pending.paths.is_empty());
    assert!(pending.next_due().is_none());
}

#[test]
fn rechecks_drop_after_two_stable_reads_or_stat_failure() {
    let now = Instant::now();
    let mut pending = Rechecks::default();
    pending.enqueue("stable".into(), now, Some((0, 1)));
    pending.enqueue("gone".into(), now, Some((0, 1)));
    pending.observed("stable", (4, 2));
    let unexpected = |_: &str, _| panic!("unchanged or missing file emitted an M");
    pending.check(now + RECHECK_AT[0], |_| Some((4, 2)), unexpected);
    assert_eq!(pending.paths["stable"].stable, 1);
    pending.check(now + RECHECK_AT[0], |path| { assert_eq!(path, "gone"); None }, unexpected);
    assert!(!pending.paths.contains_key("gone"));
    pending.check(now + RECHECK_AT[1], |_| Some((4, 2)), unexpected);
    assert!(pending.paths.is_empty());
    assert!(pending.next_due().is_none());
}

#[test]
fn rechecks_coalesce_and_cap_by_enqueue_order() {
    let start = Instant::now();
    let mut pending = Rechecks::default();
    pending.enqueue("oldest".into(), start, Some((0, 0)));
    pending.check(start + RECHECK_AT[0], |_| Some((0, 0)), |_, _| unreachable!());
    let now = start + RECHECK_AT[0];
    for i in 0..RECHECK_LIMIT { pending.enqueue(i.to_string(), now, Some((0, 0))) }
    assert!(!pending.paths.contains_key("oldest"));
    pending.enqueue("0".into(), now + Duration::from_secs(1), Some((0, 0)));
    pending.enqueue("extra".into(), now + Duration::from_secs(1), Some((0, 0)));
    assert!(pending.paths.contains_key("0"));
    assert!(!pending.paths.contains_key("1"));
    assert_eq!(pending.paths.len(), RECHECK_LIMIT);
    assert_eq!(pending.stages.iter().map(BTreeMap::len).sum::<usize>(), RECHECK_LIMIT);
    assert_eq!(pending.paths["0"].key.0, now + Duration::from_secs(1));
}

#[test]
fn rechecks_remove_deleted_paths_and_follow_file_renames() {
    let now = Instant::now();
    let mut pending = Rechecks::default();
    pending.enqueue("gone".into(), now, Some((0, 0)));
    pending.enqueue("from".into(), now, Some((0, 0)));
    pending.enqueue("to".into(), now, Some((0, 0)));
    pending.remove("gone");
    let renamed = now + Duration::from_secs(1);
    pending.rename("from", "to".into(), renamed, true);
    pending.rename("folder", "folder2".into(), renamed, false);
    assert_eq!(pending.paths.len(), 1);
    pending.check(now + RECHECK_AT[0], |_| panic!("old deadline"), |_, _| unreachable!());
    let mut modified = None;
    pending.check(renamed + RECHECK_AT[0], |path| { assert_eq!(path, "to"); Some((4, 2)) },
                  |path, meta| modified = Some((path.to_owned(), meta)));
    assert_eq!(modified, Some(("to".into(), (4, 2))));
}
