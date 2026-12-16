//! Does a drive deliver ReadDirectoryChangesW notifications?
//! Usage: rdcw_test <DIR> [listen_seconds]
//! Watches DIR (subtree), then creates, writes, renames and deletes
//! DIR\qfind-rdcw-test.tmp and prints every notification with its delay.
//! With listen_seconds > 0 it only listens (for changes made elsewhere,
//! e.g. uploaded from the web) and creates nothing.
//! Always exits by itself: a hung driver cannot keep it alive.

use std::os::windows::ffi::OsStrExt;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::*;

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: rdcw_test <DIR> [listen_seconds]");
    let listen: u64 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let start = Instant::now();
    // Hard stop, whatever the driver does.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(if listen > 0 { listen } else { 20 }));
        println!("END after {:.1}s", start.elapsed().as_secs_f64());
        std::process::exit(0);
    });
    let d = dir.clone();
    std::thread::spawn(move || unsafe {
        let h = CreateFileW(
            wide(&d).as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            println!("OPEN FAILED: {}", std::io::Error::last_os_error());
            return;
        }
        let mut buf = vec![0u32; 16384];
        loop {
            let mut got = 0u32;
            let ok = ReadDirectoryChangesW(
                h,
                buf.as_mut_ptr() as _,
                (buf.len() * 4) as u32,
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE,
                &mut got,
                std::ptr::null_mut(),
                None,
            );
            if ok == 0 {
                println!("RDCW FAILED: {}", std::io::Error::last_os_error());
                CloseHandle(h);
                return;
            }
            if got == 0 {
                println!("{:5.2}s OVERFLOW (buffer lost events)", start.elapsed().as_secs_f64());
                continue;
            }
            let base = buf.as_ptr() as *const u8;
            let mut off = 0usize;
            loop {
                let info = &*(base.add(off) as *const FILE_NOTIFY_INFORMATION);
                let n = info.FileNameLength as usize / 2;
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(info.FileName.as_ptr(), n));
                let what = match info.Action {
                    FILE_ACTION_ADDED => "ADDED",
                    FILE_ACTION_REMOVED => "REMOVED",
                    FILE_ACTION_MODIFIED => "MODIFIED",
                    FILE_ACTION_RENAMED_OLD_NAME => "RENAMED_FROM",
                    FILE_ACTION_RENAMED_NEW_NAME => "RENAMED_TO",
                    _ => "OTHER",
                };
                // Only our own test file is printed by name; others are
                // counted, so no private file names end up in the output.
                if name.contains("qfind-rdcw-test") {
                    println!("{:5.2}s {what} {name}", start.elapsed().as_secs_f64());
                } else {
                    println!("{:5.2}s {what} (other file)", start.elapsed().as_secs_f64());
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                off += info.NextEntryOffset as usize;
            }
        }
    });
    if listen > 0 {
        println!("listening {listen}s on {dir}");
        std::thread::park();
        return;
    }
    std::thread::sleep(Duration::from_millis(1500));
    let a = format!("{}\\qfind-rdcw-test.tmp", dir.trim_end_matches('\\'));
    let b = format!("{}\\qfind-rdcw-test-renamed.tmp", dir.trim_end_matches('\\'));
    let step = |label: &str, r: std::io::Result<()>| {
        println!("{:5.2}s do {label}: {}", start.elapsed().as_secs_f64(), r.map(|_| "ok".to_string()).unwrap_or_else(|e| e.to_string()));
    };
    step("create", std::fs::write(&a, b"qfind test"));
    std::thread::sleep(Duration::from_secs(3));
    step("rename", std::fs::rename(&a, &b));
    std::thread::sleep(Duration::from_secs(3));
    step("delete", std::fs::remove_file(&b).or_else(|_| std::fs::remove_file(&a)));
    std::thread::sleep(Duration::from_secs(8));
    println!("left behind: {} {}", std::path::Path::new(&a).exists(), std::path::Path::new(&b).exists());
    std::process::exit(0);
}
