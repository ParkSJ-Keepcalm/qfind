use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{GetLastError, ERROR_NOTIFY_ENUM_DIR, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    Storage::FileSystem::*,
    System::IO::{GetOverlappedResultEx, OVERLAPPED},
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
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

fn report(root: &str, action: u32, path: String, old: Option<String>) {
    if action == FILE_ACTION_REMOVED {
        println!("D\t{path}");
        return;
    }
    let mut a: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileAttributesExW(
            wide(&format!("{root}\\{path}")).as_ptr(),
            GetFileExInfoStandard,
            (&mut a as *mut WIN32_FILE_ATTRIBUTE_DATA).cast(),
        )
    };
    if let Some(from) = old {
        println!("N\t{from}\t{path}");
        return;
    }
    if ok == 0 {
        // A transient file may already be gone. Never invent its type.
        let missing = std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound;
        if action != FILE_ACTION_MODIFIED || !missing {
            println!("O");
        }
        return;
    }
    let dir = a.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let size = if dir { 0 } else { (a.nFileSizeHigh as u64) << 32 | a.nFileSizeLow as u64 };
    let t = a.ftLastWriteTime;
    let time = (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
    let tag = if action == FILE_ACTION_MODIFIED { "M" } else if dir { "A\td" } else { "A\tf" };
    println!("{tag}\t{size}\t{time}\t{path}");
}

// FILE_NOTIFY_INFORMATION starts with three DWORDs followed by a UTF-16 name.
fn records(mut words: &[u32], mut bytes: usize, pair: &mut Pair, root: &str) -> Option<()> {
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
        pair.accept(action, path, |a, p, o| report(root, a, p, o));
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
    let root = std::env::args().nth(1).unwrap_or_else(|| fatal());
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
    let mut next_beat = Instant::now();
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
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
            if unsafe { GetOverlappedResultEx(h, &ov, &mut got, 250, 0) } != 0 { break }
            match unsafe { GetLastError() } {
                WAIT_TIMEOUT => {
                    if let Some(old) = pair.0.take() { println!("D\t{old}") }
                }
                ERROR_NOTIFY_ENUM_DIR => {
                    got = 0;
                    break;
                }
                _ => fatal(),
            }
        }
        if got == 0 || records(&buf, got as usize, &mut pair, root.trim_end_matches('\\')).is_none() {
            pair.0 = None;
            println!("O");
        }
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
