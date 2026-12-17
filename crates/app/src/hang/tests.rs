use super::*;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::ProcessStatus::*;
use windows_sys::Win32::System::StationsAndDesktops::*;

#[test]
fn dump_child() {
    if let (Ok(pid), Some(path)) = (std::env::var("QFIND_TEST_DUMP_PID"), std::env::var_os("QFIND_TEST_DUMP_PATH")) {
        let result = super::dump_child(pid.parse().unwrap(), Path::new(&path));
        std::process::exit(result.err().unwrap_or(0) as i32);
    }
}

#[test]
fn wait_child() {
    if std::env::var_os("QFIND_TEST_WAIT_CHILD").is_some() {
        std::thread::sleep(Duration::from_millis(4650));
    }
}

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("qfind-hang-test-{}-{}", std::process::id(), now_ms()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

const BLOCK: u32 = WM_APP + 31;
const MODAL: u32 = WM_APP + 32;
const EXIT: u32 = WM_APP + 33;
const TIMER_MENU: usize = 1;
const TIMER_DIALOG: usize = 2;

thread_local! {
    static FIXTURE: std::cell::RefCell<Option<mpsc::Sender<(u32, u64)>>> = const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn fixture(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if acknowledge(msg) { return 0; }
    let _mark = message(msg, None);
    match msg {
        BLOCK => {
            let _mark = enter(Area::Test);
            let child = OpenProcess(SYNCHRONIZE, 0, wp as u32);
            let wait = if child.is_null() { WAIT_FAILED } else {
                let wait = WaitForSingleObject(child, 6000);
                CloseHandle(child);
                wait
            };
            let _ = FIXTURE.with_borrow(|f| f.as_ref().unwrap().send((BLOCK, u64::from(wait))));
            0
        }
        MODAL => {
            let start = now_ms();
            SetTimer(hwnd, wp, 4100, None);
            if wp == TIMER_MENU {
                let menu = CreatePopupMenu();
                AppendMenuW(menu, MF_STRING, 1, windows_sys::core::w!("Test"));
                crate::popup_menu(menu, TPM_RETURNCMD | TPM_NONOTIFY, 10, 10, hwnd);
                DestroyMenu(menu);
            } else {
                crate::message_box(hwnd, windows_sys::core::w!("Test"), windows_sys::core::w!("qfind watchdog test"), MB_OK);
            }
            KillTimer(hwnd, wp);
            let _ = FIXTURE.with_borrow(|f| f.as_ref().unwrap().send((MODAL, now_ms() - start)));
            0
        }
        WM_TIMER if wp == TIMER_MENU => {
            EndMenu();
            0
        }
        WM_TIMER if wp == TIMER_DIALOG => {
            let dialog = GetWindow(hwnd, GW_ENABLEDPOPUP);
            if !dialog.is_null() && dialog != hwnd { EndDialog(dialog, IDOK as isize); }
            0
        }
        EXIT => {
            DestroyWindow(hwnd);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[test]
fn detects_window_hang_and_ignores_modal_loops() {
    let temp = Temp::new();
    let dir = temp.0.clone();
    let exe = std::env::current_exe().unwrap();
    let (ready, window) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let mut wait_child = Command::new(&exe);
    wait_child.args(["--exact", "hang::tests::wait_child"]).env("QFIND_TEST_WAIT_CHILD", "1")
        .creation_flags(CREATE_NO_WINDOW).stdout(Stdio::null()).stderr(Stdio::null());
    // Keep native popup tests on a desktop separate from the user's windows.
    let name = crate::w(&format!("qfind-hang-test-{}", std::process::id()));
    let desktop = unsafe {
        CreateDesktopW(name.as_ptr(), null(), null(), 0,
            DESKTOP_CREATEWINDOW | DESKTOP_CREATEMENU | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS |
                DESKTOP_HOOKCONTROL, null())
    } as usize;
    assert_ne!(desktop, 0, "{}", io::Error::last_os_error());
    let thread = std::thread::spawn(move || unsafe {
        assert_ne!(SetThreadDesktop(desktop as _), 0, "{}", io::Error::last_os_error());
        let probe = Probe::install();
        assert!(!probe.0.is_null(), "{}", io::Error::last_os_error());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(fixture);
        wc.hInstance = GetModuleHandleW(null());
        wc.lpszClassName = windows_sys::core::w!("qfind.test.hang");
        assert_ne!(RegisterClassW(&wc), 0);
        let hwnd = CreateWindowExW(0, wc.lpszClassName, wc.lpszClassName, WS_OVERLAPPEDWINDOW,
            0, 0, 200, 100, null_mut(), null_mut(), wc.hInstance, null());
        assert!(!hwnd.is_null(), "{}", io::Error::last_os_error());
        attach(hwnd);
        FIXTURE.with_borrow_mut(|f| *f = Some(done));
        let watch = start(dir, exe).unwrap();
        ready.send((hwnd as usize, watch)).unwrap();
        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    });

    let (hwnd, watch) = window.recv_timeout(Duration::from_secs(3)).unwrap();
    let hwnd = hwnd as HWND;
    let post = |msg, wp| assert_ne!(unsafe { PostMessageW(hwnd, msg, wp, 0) }, 0);
    for day in 1..=5 {
        fs::write(temp.0.join(format!("qfind-hang-200001{day:02}-000000.dmp")), b"old").unwrap();
        // Seed sequential creation times for the retention order.
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(temp.0.join("unrelated.dmp"), b"keep").unwrap();
    let mut child = wait_child.spawn().unwrap();
    let pid = child.id();
    post(BLOCK, pid as usize);
    assert_eq!(finished.recv_timeout(Duration::from_secs(8)).unwrap(), (BLOCK, WAIT_OBJECT_0 as u64));
    assert!(child.wait().unwrap().success());
    let until = Instant::now() + Duration::from_secs(12);
    let log = loop {
        if let Ok(log) = fs::read_to_string(temp.0.join("hang.log")) {
            if log.contains("recovered") { break log; }
        }
        assert!(Instant::now() < until, "missing recovery");
        std::thread::sleep(Duration::from_millis(25));
    };
    println!("{log}");
    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(log.contains("[test wait] msg=0x801F"), "{log}");
    let name = std::env::current_exe().unwrap();
    let image = name.file_name().unwrap().to_string_lossy();
    assert!(log.contains("process-wait(") && log.contains(&format!("thread(pid={pid},")) &&
        log.contains(&format!("image={image},")), "{log}");
    let mut names: Vec<_> = fs::read_dir(&temp.0).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort_unstable();
    assert_eq!(names.len(), 7, "{names:?}");
    assert_eq!(names[1], "qfind-hang-20000102-000000.dmp");
    let new_dump = fs::read(temp.0.join(&names[5])).unwrap();
    assert_eq!(&new_dump[..4], b"MDMP");
    for modal in [TIMER_MENU, TIMER_DIALOG] {
        post(MODAL, modal);
        let (_, elapsed) = finished.recv_timeout(Duration::from_secs(8)).unwrap();
        println!("modal {modal}: {elapsed} ms");
        assert!(elapsed >= 4000, "modal {modal} exited after {elapsed} ms");
    }
    assert_eq!(fs::read_to_string(temp.0.join("hang.log")).unwrap(), log);
    post(EXIT, 0);
    thread.join().unwrap();
    watch.join().unwrap();
    assert_ne!(unsafe { CloseDesktop(desktop as _) }, 0);
}

fn memory() -> (usize, usize) {
    unsafe {
        let mut mem: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        let cb = std::mem::size_of_val(&mem) as u32;
        assert_ne!(GetProcessMemoryInfo(GetCurrentProcess(), (&mut mem as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), cb), 0);
        (mem.PrivateUsage, mem.WorkingSetSize)
    }
}

fn thread_ticks(thread: HANDLE) -> u64 {
    unsafe {
        let [mut created, mut exited, mut kernel, mut user] = std::mem::zeroed::<[FILETIME; 4]>();
        assert_ne!(GetThreadTimes(thread, &mut created, &mut exited, &mut kernel, &mut user), 0);
        let ticks = |f: FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
        ticks(kernel) + ticks(user)
    }
}

#[test]
#[ignore = "opt-in idle cost measurement"]
fn idle_cost() {
    let temp = Temp::new();
    let _probe = Probe::install();
    let before = memory();
    let ui_tid = unsafe { GetCurrentThreadId() };
    let watch = start(temp.0.clone(), std::env::current_exe().unwrap()).unwrap();
    let ui = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, ui_tid) };
    assert!(!ui.is_null());
    let watch_handle = watch.as_raw_handle();
    let start = now_ms();
    let mut msg = unsafe { std::mem::zeroed() };
    let mut warm = None;
    unsafe { SetTimer(null_mut(), 0, 12000, None) };
    loop {
        unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if msg.message == WM_TIMER { break; }
        if warm.is_none() && now_ms() - start >= 1000 {
            warm = Some((now_ms(), thread_ticks(watch_handle), thread_ticks(ui)));
        }
    }
    let (start, watch_ticks, ui_ticks) = warm.unwrap();
    let after = memory();
    let elapsed = now_ms() - start;
    let watch_cpu = (thread_ticks(watch_handle) - watch_ticks) as f64 / 10_000.;
    let ui_cpu = (thread_ticks(ui) - ui_ticks) as f64 / 10_000.;
    unsafe { CloseHandle(ui) };
    println!("elapsed_ms={elapsed} watch_cpu_ms={watch_cpu:.3} ui_cpu_ms={ui_cpu:.3} private_delta={} working_set_delta={}",
        after.0 as isize - before.0 as isize, after.1 as isize - before.1 as isize);
    assert!(after.0.saturating_sub(before.0) < 1024 * 1024);
    assert!(!temp.0.join("hang.log").exists());
}
