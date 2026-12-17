//! Window-thread diagnostics. Only a missed probe enters the reporting path.
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering::Relaxed};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, SYNCHRONIZE};
use windows_sys::Win32::System::Diagnostics::Debug::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const PING: u32 = WM_APP + 30;
const POLL_MS: u32 = 500;
const HANG_MS: u64 = 3000;
const DUMP_TIMEOUT_MS: u32 = 10_000;
const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DUMP_ARG: &str = "--write-hang-dump";

static BREADCRUMB: AtomicU64 = AtomicU64::new(0);
static ACK: AtomicU64 = AtomicU64::new(0);
static WINDOW: AtomicIsize = AtomicIsize::new(0);

#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Area {
    Window = 1,
    Startup,
    Ole,
    Edit,
    Drag,
    Menu,
    Dialog,
    Tray,
    Show,
    Dpi,
    Accessibility,
    Hotkey,
    Shutdown,
    #[cfg(test)]
    Test,
}

fn label(area: u32) -> &'static str {
    match area {
        1 => "window",
        2 => "window startup",
        3 => "OLE",
        4 => "ime/edit",
        5 => "drag",
        6 => "context menu",
        7 => "dialog",
        8 => "tray",
        9 => "show window",
        10 => "monitor/DPI",
        11 => "accessibility",
        12 => "hotkey",
        13 => "shutdown settings",
        #[cfg(test)]
        14 => "test wait",
        _ => "message loop",
    }
}

pub struct Mark(u64);

pub fn enter(area: Area) -> Mark {
    let old = BREADCRUMB.load(Relaxed);
    BREADCRUMB.store((area as u64) << 32 | old as u32 as u64, Relaxed);
    Mark(old)
}

pub fn message(msg: u32, area: Option<Area>) -> Mark {
    let old = BREADCRUMB.load(Relaxed);
    let area = area.map_or(old >> 32, |area| area as u64);
    BREADCRUMB.store(area << 32 | u64::from(msg), Relaxed);
    Mark(old)
}

impl Drop for Mark {
    fn drop(&mut self) { BREADCRUMB.store(self.0, Relaxed); }
}

pub fn directory() -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    base.is_absolute().then(|| base.join("qfind").join("hang"))
}

pub fn attach(hwnd: HWND) { WINDOW.store(hwnd as isize, Relaxed); }

fn now_ms() -> u64 {
    let mut ticks = 0;
    unsafe { QueryUnbiasedInterruptTime(&mut ticks) };
    ticks / 10_000
}

pub fn acknowledge(msg: u32) -> bool {
    if msg != PING { return false; }
    ACK.store(now_ms(), Relaxed);
    true
}

unsafe extern "system" fn get_message(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wp == PM_REMOVE as usize {
        // Native modal loops can remove the probe without dispatching it.
        let msg = &mut *(lp as *mut MSG);
        if acknowledge(msg.message) {
            msg.message = WM_NULL;
            msg.hwnd = null_mut();
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

pub struct Probe(HHOOK);

impl Probe {
    pub fn install() -> Self {
        unsafe {
            let mut msg = std::mem::zeroed();
            PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
            Self(SetWindowsHookExW(WH_GETMESSAGE, Some(get_message), null_mut(), GetCurrentThreadId()))
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        attach(null_mut());
        if !self.0.is_null() { unsafe { UnhookWindowsHookEx(self.0) }; }
    }
}

// WCT uses these callbacks to identify COM waits. Register before the STA starts.
pub fn register_wct_com() {
    unsafe {
        let ole = GetModuleHandleW(windows_sys::core::w!("ole32.dll"));
        if ole.is_null() { return; }
        let call = GetProcAddress(ole, windows_sys::core::s!("CoGetCallState"));
        let activation = GetProcAddress(ole, windows_sys::core::s!("CoGetActivationState"));
        if let (Some(call), Some(activation)) = (call, activation) {
            RegisterWaitChainCOMCallback(
                std::mem::transmute::<_, PCOGETCALLSTATE>(Some(call)),
                std::mem::transmute::<_, PCOGETACTIVATIONSTATE>(Some(activation)),
            );
        }
    }
}

pub fn start(dir: PathBuf, exe: PathBuf) -> io::Result<std::thread::JoinHandle<()>> {
    let tid = unsafe { GetCurrentThreadId() };
    let thread = unsafe { OpenThread(SYNCHRONIZE, 0, tid) };
    if thread.is_null() { return Err(io::Error::last_os_error()); }
    let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
    ACK.store(0, Relaxed);
    std::thread::Builder::new().name("hang watchdog".into()).stack_size(256 * 1024)
        .spawn(move || watch(&dir, &exe, tid, thread))
}

fn watch(dir: &Path, exe: &Path, tid: u32, thread: OwnedHandle) {
    let mut pending = None;
    let mut posted = false;
    let mut episode = None;
    let mut stopped = false;
    loop {
        let now = now_ms();
        if let Some(sent) = pending {
            let ack = ACK.load(Relaxed);
            if ack >= sent {
                if let Some((stamp, mark)) = episode.take() {
                    append(dir, local_time().0, mark, ack - sent, &format!("recovered episode={stamp}"));
                }
                pending = None;
                posted = false;
            } else if episode.is_none() && now.saturating_sub(sent) >= HANG_MS {
                if stopped { return; }
                let mark = BREADCRUMB.load(Relaxed);
                episode = Some((report(dir, exe, tid, mark, now - sent), mark));
                continue;
            }
        }
        if stopped { return; }
        if !posted {
            ACK.store(0, Relaxed);
            let hwnd = WINDOW.load(Relaxed) as HWND;
            posted = unsafe {
                (!hwnd.is_null() && PostMessageW(hwnd, PING, 0, 0) != 0)
                    || PostThreadMessageW(tid, PING, 0, 0) != 0
            };
            // A full queue can reject even the probe. Retry it without resetting the deadline.
            pending.get_or_insert(now.max(1));
        }
        stopped = unsafe { WaitForSingleObject(thread.as_raw_handle(), POLL_MS) } != WAIT_TIMEOUT;
    }
}

fn local_time() -> (String, String) {
    let mut time = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut time) };
    let SYSTEMTIME { wYear: y, wMonth: m, wDay: d, wHour: h, wMinute: min, wSecond: s, .. } = time;
    (format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02}"), format!("{y:04}{m:02}{d:02}-{h:02}{min:02}{s:02}"))
}

fn append(dir: &Path, time: String, mark: u64, elapsed: u64, detail: &str) {
    let line = format!("{time} qfind/{VERSION} [{}] msg=0x{:04X} seconds={:.3} {detail}\r\n",
        label((mark >> 32) as u32), mark as u32, elapsed as f64 / 1000.0);
    if let Ok(mut log) = OpenOptions::new().create(true).append(true).open(dir.join("hang.log")) {
        let _ = log.write_all(line.as_bytes());
    }
}

fn report(dir: &Path, exe: &Path, tid: u32, mark: u64, elapsed: u64) -> String {
    let (time, stamp) = local_time();
    let chain = wait_chain(tid);
    if fs::create_dir_all(dir).is_ok() {
        append(dir, time, mark, elapsed, &format!("hang episode={stamp} wct={chain}"));
        let path = dir.join(format!("qfind-hang-{stamp}.dmp"));
        if let Err(code) = launch_dump(exe, &path) {
            append(dir, local_time().0, mark, elapsed, &format!("dump_error=0x{code:08X} episode={stamp}"));
        }
        prune(dir);
    }
    stamp
}

#[allow(non_upper_case_globals)]
fn wait_chain(tid: u32) -> String {
    unsafe {
        let session = OpenThreadWaitChainSession(0, None);
        if session.is_null() { return format!("error=0x{:08X}", GetLastError()); }
        let mut count = WCT_MAX_NODE_COUNT;
        let mut nodes = [std::mem::zeroed(); WCT_MAX_NODE_COUNT as usize];
        let mut cycle = 0;
        let flags = WCT_OUT_OF_PROC_FLAG | WCT_OUT_OF_PROC_COM_FLAG | WCT_OUT_OF_PROC_CS_FLAG;
        let ok = GetThreadWaitChain(session, 0, flags, tid, &mut count, nodes.as_mut_ptr(), &mut cycle);
        let error = if ok == 0 { GetLastError() } else { ERROR_SUCCESS };
        CloseThreadWaitChainSession(session);
        let mut chain = Vec::new();
        if error != ERROR_SUCCESS {
            chain.push(format!("error=0x{error:08X}"));
            if !matches!(error, ERROR_MORE_DATA | ERROR_TOO_MANY_THREADS) { return chain.join(""); }
        }
        for node in nodes.iter().take(count as usize).filter(|n| n.ObjectType != 0) {
            let kind = match node.ObjectType {
                WctCriticalSectionType => "critical-section",
                WctSendMessageType => "send-message",
                WctMutexType => "mutex",
                WctAlpcType => "alpc",
                WctComType => "com",
                WctThreadWaitType => "thread-wait",
                WctProcessWaitType => "process-wait",
                WctThreadType => "thread",
                WctComActivationType => "com-activation",
                WctSocketIoType => "socket-io",
                WctSmbIoType => "smb-io",
                _ => "unknown",
            };
            let status = node.ObjectStatus;
            chain.push(if node.ObjectType == WctThreadType {
                let t = node.Anonymous.ThreadObject;
                format!("{kind}(pid={},tid={},image={},status={status})", t.ProcessId, t.ThreadId, image_name(t.ProcessId))
            } else {
                format!("{kind}(status={status})")
            });
        }
        if cycle != 0 { chain.push("cycle".into()); }
        chain.join(" > ")
    }
}

fn image_name(pid: u32) -> String {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() { return "?".into(); }
        let mut buf = [0u16; 1024];
        let len = process_image(process, &mut buf);
        CloseHandle(process);
        let Ok(len) = len else { return "?".into(); };
        let name = buf[..len].rsplit(|c| matches!(*c, 47 | 92)).next().unwrap_or_default();
        String::from_utf16_lossy(name).replace(char::is_control, "?")
    }
}

fn process_image(process: HANDLE, buf: &mut [u16]) -> Result<usize, u32> {
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        Err(unsafe { GetLastError() })
    } else {
        Ok(len as usize)
    }
}

fn error_code(error: io::Error) -> u32 {
    error.raw_os_error().map_or(ERROR_GEN_FAILURE, |code| code as u32)
}

fn launch_dump(exe: &Path, path: &Path) -> Result<(), u32> {
    let partial = path.with_extension("partial");
    let pid = std::process::id().to_string();
    let mut cmd = Command::new(exe);
    cmd.creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(not(test))]
    cmd.arg(DUMP_ARG).arg(pid).arg(&partial);
    #[cfg(test)]
    cmd.args(["--exact", "hang::tests::dump_child"])
        .env("QFIND_TEST_DUMP_PID", pid).env("QFIND_TEST_DUMP_PATH", &partial);
    // DbgHelp runs outside the hung process, including when the UI holds the loader lock.
    let mut child = cmd.spawn().map_err(error_code)?;
    let wait = unsafe { WaitForSingleObject(child.as_raw_handle(), DUMP_TIMEOUT_MS) };
    let code = match wait {
        WAIT_OBJECT_0 => child.wait().map_err(error_code)?.code().unwrap_or(ERROR_GEN_FAILURE as i32) as u32,
        WAIT_TIMEOUT => ERROR_TIMEOUT,
        _ => unsafe { GetLastError() },
    };
    if wait != WAIT_OBJECT_0 {
        let _ = child.kill();
    }
    if code == 0 {
        let from: Vec<_> = partial.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
            let code = unsafe { GetLastError() };
            let _ = fs::remove_file(&partial);
            return Err(code);
        }
        return Ok(());
    }
    let _ = fs::remove_file(&partial);
    Err(code)
}

pub fn dump_child(pid: u32, path: &Path) -> Result<(), u32> {
    type WriteDump = unsafe extern "system" fn(
        HANDLE, u32, HANDLE, MINIDUMP_TYPE, *const MINIDUMP_EXCEPTION_INFORMATION,
        *const MINIDUMP_USER_STREAM_INFORMATION, *const MINIDUMP_CALLBACK_INFORMATION,
    ) -> BOOL;
    let dump: WriteDump = unsafe {
        let library = LoadLibraryExW(windows_sys::core::w!("dbghelp.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() { return Err(GetLastError()); }
        let Some(proc) = GetProcAddress(library, windows_sys::core::s!("MiniDumpWriteDump")) else {
            return Err(GetLastError());
        };
        std::mem::transmute(proc)
    };
    let process = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if process.is_null() { return Err(unsafe { GetLastError() }); }
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let mut image = vec![0; 32_768];
    let len = process_image(process.as_raw_handle(), &mut image)?;
    let target = std::ffi::OsString::from_wide(&image[..len]);
    if Path::new(&target) != std::env::current_exe().map_err(error_code)? {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let file = OpenOptions::new().write(true).create_new(true).open(path).map_err(error_code)?;
    let flags = MiniDumpNormal | MiniDumpWithThreadInfo | MiniDumpWithUnloadedModules;
    let ok = unsafe {
        dump(process.as_raw_handle(), pid, file.as_raw_handle(), flags, null(), null(), null())
    };
    if ok == 0 { Err(unsafe { GetLastError() }) } else { Ok(()) }
}

fn prune(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut dumps: Vec<_> = entries.filter_map(Result::ok).filter_map(|entry| {
        let name = entry.file_name();
        let stamp = name.to_str()?.strip_prefix("qfind-hang-")?.strip_suffix(".dmp")?;
        let (date, time) = stamp.split_once('-')?;
        if date.len() != 8 || time.len() != 6 || !date.bytes().chain(time.bytes()).all(|b| b.is_ascii_digit()) {
            return None;
        }
        let meta = entry.metadata().ok()?;
        meta.is_file().then(|| (meta.created().ok(), name))
    }).collect();
    dumps.sort_unstable_by(|a, b| b.cmp(a));
    for (_, name) in dumps.into_iter().skip(5) {
        let _ = fs::remove_file(dir.join(name));
    }
}

#[cfg(test)]
mod tests;
