//! Cloud drives: scanned by qfind-scan-worker, a child process we can kill.
//!
//! The provider's filesystem driver can hang (that is what froze Everything),
//! so nothing here ever touches a cloud drive from the app process itself.
//! The worker writes a snapshot file; we load it and swap the segment in.

use crate::model::Shared;
use crate::settings::app_dir;
use qfind_core::store;
use std::io::{BufRead, BufReader};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

/// Kill the worker after this long without a progress line.
const STALL: Duration = Duration::from_secs(30);

/// Local time as HH:MM, for "최신 14:05".
fn clock() -> String {
    let mut st: windows_sys::Win32::Foundation::SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut st) };
    format!("{:02}:{:02}", st.wHour, st.wMinute)
}

pub fn cache_path(drive: u8) -> PathBuf {
    app_dir().join("cloud").join(format!("{}.idx", (b'A' + drive) as char))
}

/// A job that kills its processes when the app exits, even if it crashes.
pub fn kill_on_close_job() -> Option<isize> {
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        (ok != 0).then_some(job as isize)
    }
}

/// Load cached lists right away, then rescan every drive in turn, forever.
/// `wake` lets the UI ask for an immediate rescan.
pub fn run(shared: Arc<Shared>, drives: Vec<u8>, minutes: u32, wake: mpsc::Receiver<()>) {
    for &d in &drives {
        load_cache(&shared, d, "이전 목록 사용");
    }
    let job = kill_on_close_job();
    let worker = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("qfind-scan-worker.exe")));
    loop {
        for &d in &drives {
            match &worker {
                Some(w) if w.exists() => scan_one(&shared, d, w, job),
                _ => shared.set_status(d, "설치 파일 오류(재설치 필요)", None),
            }
        }
        // Sleep until the next round or an explicit request.
        let _ = wake.recv_timeout(Duration::from_secs(minutes as u64 * 60));
        while wake.try_recv().is_ok() {}
    }
}

fn load_cache(shared: &Shared, drive: u8, label: &str) -> bool {
    match store::load(&cache_path(drive)) {
        Ok(Some((vol, _))) if vol.seg.drive == drive => {
            let n = vol.seg.live_count() as u64;
            let old = shared.index.write().unwrap_or_else(|e| e.into_inner()).put(vol.seg);
            drop(old);
            shared.index_changed();
            shared.set_status(drive, label, Some(n));
            true
        }
        _ => false,
    }
}

fn scan_one(shared: &Shared, drive: u8, worker: &PathBuf, job: Option<isize>) {
    let root = format!("{}:\\", (b'A' + drive) as char);
    let out = cache_path(drive);
    let _ = std::fs::create_dir_all(out.parent().unwrap());
    shared.set_status(drive, "읽는 중", None);
    let child = Command::new(worker)
        .arg(&root)
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(_) => {
            shared.set_status(drive, "설치 파일 오류(재설치 필요)", None);
            return;
        }
    };
    if let Some(j) = job {
        unsafe { AssignProcessToJobObject(j as _, child.as_raw_handle() as _) };
    }
    // Read progress lines on their own thread; the watchdog below only
    // looks at when the last one came.
    let (tx, rx) = mpsc::channel::<String>();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut last = Instant::now();
    let mut done = false;
    let mut suspect = false;
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(line) => {
                last = Instant::now();
                if let Some(n) = line.strip_prefix("P ") {
                    shared.set_status(drive, format!("새로 읽는 중({}개)",crate::group(n.trim().parse().unwrap_or(0))), None);
                } else if line.starts_with("S ") {
                    // Printed before the final D line.
                    suspect = true;
                } else if line.starts_with("D ") {
                    done = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last.elapsed() > STALL {
                    // A hung driver: kill and keep the previous list.
                    let _ = child.kill();
                    shared.set_status(drive, "연결 지연(이전 목록 사용)", None);
                    return;
                }
            }
        }
    }
    let status = child.wait();
    let ok = status.map(|s| s.success()).unwrap_or(false);
    if ok && suspect {
        // The worker refused to replace a good list with a doubtful one.
        shared.set_status(drive, "목록 불완전(이전 목록 유지)", None);
    } else if ok && done {
        load_cache(shared, drive, &format!("{} 기준", clock()));
    } else {
        shared.set_status(drive, "갱신 실패(이전 목록 유지)", None);
    }
}
