use super::*;
use std::ffi::c_void;
use std::process::{Child, Command};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows_sys::Win32::System::ProcessStatus::*;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::UI::Accessibility::*;

const FIXTURE: &str = "QFIND_UIA_FIXTURE";
const SET_ROWS: u32 = WM_APP + 40;
const IID_ACCESSIBLE: GUID = GUID::from_u128(0x618736e0_3c3d_11cf_810c_00aa00389b71);
const CLSID_AUTOMATION: GUID = GUID::from_u128(0xff48dba4_60ef_4201_aa87_54103eef594e);
const IID_AUTOMATION: GUID = GUID::from_u128(0x30cbe57d_d9d0_452a_ab13_7ac5ac4825ee);

unsafe extern "system" fn fixture_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        SET_ROWS => {
            let list = GetDlgItem(hwnd, ID_LIST as i32);
            SendMessageW(list, LVM_SETITEMCOUNT, wp, 0);
            SendMessageW(list, LVM_GETITEMCOUNT, 0, 0)
        }
        WM_NOTIFY if (*(lp as *const NMHDR)).code == LVN_GETDISPINFOW => {
            let info = &mut *(lp as *mut NMLVDISPINFOW);
            if info.item.mask & LVIF_TEXT != 0 && info.item.cchTextMax > 0 {
                let text = "Synthetic row".encode_utf16().take(info.item.cchTextMax as usize - 1);
                for (i, c) in text.chain(Some(0)).enumerate() {
                    *info.item.pszText.add(i) = c;
                }
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[test]
fn accessibility_fixture() {
    if std::env::var_os(FIXTURE).is_none() { return; }
    // The real app window registers with the watchdog. Keep it in the
    // fixture process so it cannot interfere with the watchdog's own test.
    app_list_input_and_restore();
    unsafe {
        succeeded(OleInitialize(null()));
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES,
        };
        assert_ne!(InitCommonControlsEx(&icc), 0);
        let inst = GetModuleHandleW(null());
        assert!(register(inst), "{}", std::io::Error::last_os_error());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(fixture_proc);
        wc.hInstance = inst;
        wc.lpszClassName = w!("qfind.test.uia");
        assert_ne!(RegisterClassW(&wc), 0);
        let top = CreateWindowExW(WS_EX_NOACTIVATE, wc.lpszClassName, w!("qfind UIA test"),
            WS_OVERLAPPEDWINDOW, 10, 10, 480, 260, null_mut(), null_mut(), inst, null());
        assert!(!top.is_null());
        let child = |class, title, style, x, y, width, id| {
            let hwnd = CreateWindowExW(0, class, title, WS_CHILD | WS_VISIBLE | style,
                x, y, width, 25, top, id as HMENU, inst, null());
            assert!(!hwnd.is_null());
            hwnd
        };
        let edit = child(w!("Edit"), w!("search"), ES_AUTOHSCROLL as u32, 0, 0, 300, ID_EDIT);
        let filter = child(w!("Button"), w!("filter"), BS_AUTOCHECKBOX as u32, 310, 0, 100, ID_CHIP);
        let list = create(top, inst);
        assert!(!list.is_null());
        SetWindowPos(list, null_mut(), 0, 30, 440, 150, SWP_NOZORDER | SWP_NOACTIVATE);
        let status = child(w!("msctls_statusbar32"), w!("Ready"), 0, 0, 180, 440, ID_STATUS);
        for i in 0..5 {
            let mut col: LVCOLUMNW = std::mem::zeroed();
            col.mask = LVCF_TEXT | LVCF_WIDTH;
            col.cx = 80;
            let mut label = super::super::w("Column");
            col.pszText = label.as_mut_ptr();
            assert_eq!(SendMessageW(list, LVM_INSERTCOLUMNW, i, &col as *const _ as isize), i as LRESULT);
        }
        ShowWindow(top, SW_SHOWNOACTIVATE);
        UpdateWindow(top);
        UpdateWindow(list);
        println!("Explorer theme handle present: {}", GetWindowTheme(list) != 0);
        let handles = [top, list, edit, filter, status].map(|h| h as usize);
        let client = std::thread::spawn(move || {
            let result = std::panic::catch_unwind(|| walk(handles));
            PostMessageW(handles[0] as HWND, WM_CLOSE, 0, 0);
            if let Err(panic) = result { std::panic::resume_unwind(panic); }
        });
        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        client.join().unwrap();
        OleUninitialize();
    }
}

// windows-sys provides the API functions. These test-only vtable calls use
// the interface layouts from UIAutomationClient.h and oleacc.h.
type Raw = *mut c_void;
struct Com(Raw);

impl Com {
    unsafe fn get(call: impl FnOnce(*mut Raw) -> HRESULT) -> Self {
        let mut ptr = null_mut();
        succeeded(call(&mut ptr));
        assert!(!ptr.is_null());
        Self(ptr)
    }

    unsafe fn method<T: Copy>(&self, slot: usize) -> T {
        let vtable = *self.0.cast::<*const Raw>();
        std::mem::transmute_copy(&*vtable.add(slot))
    }

    unsafe fn element(&self, hwnd: HWND) -> Self {
        let from_handle: unsafe extern "system" fn(Raw, HWND, *mut Raw) -> HRESULT = self.method(6);
        Self::get(|out| from_handle(self.0, hwnd, out))
    }

    unsafe fn descendants(&self, condition: &Self) -> (Duration, Vec<(i32, HWND)>) {
        let find_all: unsafe extern "system" fn(Raw, TreeScope, Raw, *mut Raw) -> HRESULT = self.method(6);
        let start = Instant::now();
        let found = Self::get(|out| find_all(self.0, TreeScope_Descendants, condition.0, out));
        let elapsed = start.elapsed();
        let len: unsafe extern "system" fn(Raw, *mut i32) -> HRESULT = found.method(3);
        let get: unsafe extern "system" fn(Raw, i32, *mut Raw) -> HRESULT = found.method(4);
        let mut count = 0;
        succeeded(len(found.0, &mut count));
        assert!((0..64).contains(&count), "unexpected UIA descendant count {count}");
        let elements = (0..count).map(|i| {
            let item = Self::get(|out| get(found.0, i, out));
            let control_type: unsafe extern "system" fn(Raw, *mut i32) -> HRESULT = item.method(21);
            let native_hwnd: unsafe extern "system" fn(Raw, *mut HWND) -> HRESULT = item.method(36);
            let mut kind = 0;
            let mut hwnd = null_mut();
            succeeded(control_type(item.0, &mut kind));
            succeeded(native_hwnd(item.0, &mut hwnd));
            (kind, hwnd)
        }).collect();
        (elapsed, elements)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            let release: unsafe extern "system" fn(Raw) -> u32 = self.method(2);
            release(self.0);
        }
    }
}

fn succeeded(hr: HRESULT) {
    assert!(hr >= 0, "accessibility HRESULT {hr:#010x}");
}

unsafe fn walk([top, list, edit, filter, status]: [usize; 5]) {
    succeeded(CoInitializeEx(null(), COINIT_MULTITHREADED as u32));
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) { unsafe { CoUninitialize(); } }
    }
    let _apartment = Apartment;
    let top = top as HWND;
    let list = list as HWND;
    let automation = Com::get(|out| CoCreateInstance(&CLSID_AUTOMATION, null_mut(),
        CLSCTX_INPROC_SERVER, &IID_AUTOMATION, out));
    let true_condition: unsafe extern "system" fn(Raw, *mut Raw) -> HRESULT = automation.method(21);
    let condition = Com::get(|out| true_condition(automation.0, out));
    let root = automation.element(top);
    let list_element = automation.element(list);
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    let check = || {
        let (elapsed, descendants) = root.descendants(&condition);
        assert!(elapsed < Duration::from_secs(1), "UIA walk took {elapsed:?}");
        for hwnd in [list as usize, edit, filter, status] {
            assert!(descendants.iter().any(|&(_, child)| child as usize == hwnd), "missing HWND {hwnd:#x}");
        }
        let (_, list_children) = list_element.descendants(&condition);
        // Only real control HWNDs such as the header, or generic non-client
        // elements such as scrollbars, can appear under qfind.list.
        assert!(list_children.len() <= 16, "{list_children:?}");
        assert!(list_children.iter().any(|&(kind, hwnd)| kind == UIA_HeaderControlTypeId && hwnd == header),
            "{list_children:?}");
        assert!(!list_children.iter().any(|&(kind, _)|
            kind == UIA_ListItemControlTypeId || kind == UIA_DataItemControlTypeId));
        let accessible = Com::get(|out| AccessibleObjectFromWindow(list, OBJID_CLIENT as u32, &IID_ACCESSIBLE, out));
        let child_count: unsafe extern "system" fn(Raw, *mut i32) -> HRESULT = accessible.method(8);
        let mut msaa_children = 0;
        succeeded(child_count(accessible.0, &mut msaa_children));
        assert!((0..=4).contains(&msaa_children), "MSAA child count {msaa_children}");
        (elapsed, descendants.len(), list_children.len(), msaa_children)
    };
    assert_eq!(SendMessageW(top, SET_ROWS, 256, 0), 256);
    let small = check();
    let before = memory();
    assert_eq!(SendMessageW(top, SET_ROWS, 3_000_000, 0), 3_000_000);
    let first = check();
    let warmed = memory();
    let mut timings = vec![first.0];
    assert_eq!((first.1, first.2, first.3), (small.1, small.2, small.3));
    for _ in 1..20 {
        let large = check();
        timings.push(large.0);
        assert_eq!((large.1, large.2, large.3), (small.1, small.2, small.3));
    }
    let after = memory();
    timings.sort_unstable();
    println!("256 rows: {small:?}; 3M rows: middle two {:?} and {:?}, max {:?} over 20 top FindAll calls",
        timings[9], timings[10], timings[19]);
    println!("private/peak commit bytes: {before:?} -> {warmed:?} -> {after:?}");
    for (start, limit) in [(before, 2 * 1024 * 1024), (warmed, 1024 * 1024)] {
        assert!(after.0.saturating_sub(start.0) < limit, "private bytes {start:?} -> {after:?}");
        assert!(after.1.saturating_sub(start.1) < limit, "peak commit {start:?} -> {after:?}");
    }
}

unsafe fn memory() -> (usize, usize) {
    let mut data: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
    let cb = std::mem::size_of_val(&data) as u32;
    assert_ne!(K32GetProcessMemoryInfo(GetCurrentProcess(), (&mut data as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), cb), 0);
    (data.PrivateUsage, data.PeakPagefileUsage)
}

struct Fixture(Child);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn descendant_walk_is_bounded() {
    let mut fixture = Fixture(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "results_list::tests::accessibility_fixture", "--nocapture"])
        .env(FIXTURE, "1").spawn().unwrap());
    let start = Instant::now();
    while fixture.0.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(10), "UIA fixture timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(fixture.0.wait().unwrap().success());
}

fn app_list_input_and_restore() {
    let name = super::super::w(&format!("qfind-list-test-{}", std::process::id()));
    let desktop = unsafe {
        CreateDesktopW(name.as_ptr(), null(), null(), 0,
            DESKTOP_CREATEWINDOW | DESKTOP_CREATEMENU | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS, null())
    } as usize;
    assert_ne!(desktop, 0, "{}", std::io::Error::last_os_error());
    let result = std::thread::spawn(move || unsafe {
        assert_ne!(SetThreadDesktop(desktop as _), 0);
        let mut seg = qfind_core::segment::Segment::new(2);
        let dir = seg.push("qfind-uia-fixture", qfind_core::segment::NONE, qfind_core::segment::flag::DIR, 0, 0).unwrap();
        seg.push("alpha.txt", dir, 0, 20, 0).unwrap();
        seg.push("beta.txt", dir, 0, 10, 0).unwrap();
        let drives = [DriveState { drive: 2, status: "synthetic".into(), items: 3 }];
        let shared = Arc::new(Shared::new(drives.to_vec()));
        shared.index.write().unwrap().put(seg);
        let searcher = Searcher::start(shared.clone(), jobs::OpenSnapshot::default());
        let (replies, completed) = jobs::Replies::new(shared.clone());
        let (disk, disk_stub) = mpsc::channel();
        let (desktop, desktop_stub) = mpsc::channel();
        let (rescan, _rescan_stub) = mpsc::channel();
        let settings = Settings { spacious: true, preview: false, history: false, sort: 0, ..Settings::default() };
        let hwnd = create_window(true, &drives, shared, searcher, settings, 0, rescan,
            history::History::default(), replies, completed, disk, desktop);
        assert!(!hwnd.is_null());
        let u = ui().unwrap();
        let list = u.list;
        let tools = GetSubMenu(GetMenu(hwnd), 3);
        let tabs_checked = || GetMenuState(tools, ID_EXPLORER_TABS as u32, MF_BYCOMMAND) & MF_CHECKED != 0;
        assert!(tabs_checked());
        for enabled in [false, true] {
            SendMessageW(hwnd, WM_COMMAND, ID_EXPLORER_TABS, 0);
            assert_eq!(tabs_checked(), enabled);
            assert_eq!(u.settings.borrow().explorer_tabs, enabled);
            let saved = disk_stub.try_iter().filter_map(|job| match job {
                jobs::Disk::Settings(s) => Some(s.explorer_tabs),
                _ => None,
            }).last();
            assert_eq!(saved, Some(enabled));
        }
        let wait = Instant::now();
        while u.searcher.done.lock().unwrap().is_none() {
            assert!(wait.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        on_results(&u);
        ShowWindow(hwnd, SW_SHOW);
        SetActiveWindow(hwnd);
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        assert_eq!(SendMessageW(header, HDM_GETITEMCOUNT, 0, 0), 5);
        assert_eq!(SendMessageW(list, LVM_GETITEMCOUNT, 0, 0), 3);
        assert_eq!(SendMessageW(list, LVM_GETEXTENDEDLISTVIEWSTYLE, 0, 0) as u32
            & (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP),
            LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP);
        let mut custom: NMLVCUSTOMDRAW = std::mem::zeroed();
        custom.nmcd.hdr = NMHDR { hwndFrom: list, idFrom: ID_LIST, code: NM_CUSTOMDRAW };
        custom.nmcd.dwDrawStage = CDDS_PREPAINT;
        assert_eq!(SendMessageW(hwnd, WM_NOTIFY, ID_LIST, &custom as *const _ as isize), CDRF_NOTIFYITEMDRAW as isize);
        let mut bounds = std::mem::zeroed();
        GetWindowRect(hwnd, &mut bounds);
        SendMessageW(hwnd, WM_DPICHANGED, GetDpiForWindow(hwnd) as usize, &bounds as *const _ as isize);
        assert_eq!(SendMessageW(list, WM_GETFONT, 0, 0), u.row_font.get() as isize);
        assert!(!u.row_font.get().is_null());
        // Rendering on a separate desktop can run without theme data.
        assert_eq!(SetWindowTheme(list, w!("Explorer"), null()), S_OK);

        let key = |target, vk| {
            let msg = MSG { hwnd: target, message: WM_KEYDOWN, wParam: vk as usize, lParam: 0,
                time: 0, pt: POINT { x: 0, y: 0 } };
            handle_key(&msg)
        };
        SetFocus(u.edit);
        assert!(key(u.edit, VK_DOWN));
        assert_eq!(GetFocus(), list);
        assert_eq!(selected_index(&u), Some(0));
        // A folder row opens the folder itself. Ctrl+Enter reveals it in its parent.
        use jobs::{OpenTarget, Shell};
        assert!(matches!(open_job(&u, false),
            Some(Shell::Open { target: OpenTarget::Item(path, 0), tabs: true })
                if path == r"C:\qfind-uia-fixture"));
        assert!(matches!(open_job(&u, true),
            Some(Shell::Open { target: OpenTarget::Location(_), tabs: true })));
        SendMessageW(hwnd, WM_COMMAND, ID_EXPLORER_TABS, 0);
        for location in [false, true] {
            assert!(matches!(open_job(&u, location), Some(Shell::Open { tabs: false, .. })));
        }
        SendMessageW(hwnd, WM_COMMAND, ID_EXPLORER_TABS, 0);
        assert!(!key(list, VK_DOWN));
        SendMessageW(list, WM_KEYDOWN, VK_DOWN as usize, 0);
        assert_eq!(selected_index(&u), Some(1));
        assert!(matches!(open_job(&u, false),
            Some(Shell::Open { target: OpenTarget::Item(_, 0), tabs: false })));
        assert!(matches!(open_job(&u, true),
            Some(Shell::Open { target: OpenTarget::Location(path), tabs: true })
                if path == r"C:\qfind-uia-fixture\alpha.txt"));
        let mut keys = [0; 256];
        assert_ne!(GetKeyboardState(keys.as_mut_ptr()), 0);
        let mut ctrl = keys;
        ctrl[VK_CONTROL as usize] |= 0x80;
        assert_ne!(SetKeyboardState(ctrl.as_ptr()), 0);
        let copied = key(list, b'C' as u16);
        SetKeyboardState(keys.as_ptr());
        assert!(copied);
        let jobs::Desktop::Copy(_, path) = desktop_stub.try_iter().last().unwrap() else { panic!("Ctrl+C did not queue a copy") };
        assert_eq!(path, r"C:\qfind-uia-fixture\alpha.txt");
        assert!(key(list, VK_F2));
        assert!(u.rename.borrow().is_some());
        assert!(key(GetFocus(), VK_ESCAPE));
        assert!(u.rename.borrow().is_none());
        u.file_operation.set(true);
        assert!(key(list, VK_DELETE));
        assert_eq!(u.notice.get(), Some("이전 파일 작업을 처리 중입니다. 잠시 후 다시 시도하세요"));
        u.file_operation.set(false);

        let drag = NMHDR { hwndFrom: list, idFrom: ID_LIST, code: LVN_BEGINDRAG };
        SendMessageW(hwnd, WM_NOTIFY, ID_LIST, &drag as *const _ as isize);
        assert!(u.drag_pending.get(), "drag preparation was not queued");
        let click = NMHEADERW {
            hdr: NMHDR { hwndFrom: header, idFrom: GetDlgCtrlID(header) as usize, code: HDN_ITEMCLICKW },
            iItem: 3, iButton: 0, pitem: null_mut(),
        };
        SendMessageW(list, WM_NOTIFY, click.hdr.idFrom, &click as *const _ as isize);
        assert_eq!(u.settings.borrow().sort, 3);

        let retain = || {
            assert!(u.hidden_since.get().is_none());
            SendMessageW(hwnd, WM_TIMER, TIMER_HIDDEN, 0);
            assert!(u.results_state.get() == ResultsState::Retained);
            assert_eq!(SendMessageW(list, LVM_GETITEMCOUNT, 0, 0), 3);
        };
        SendMessageW(hwnd, WM_CLOSE, 0, 0);
        assert_eq!(IsWindowVisible(hwnd), 0);
        retain();
        SetWindowPos(hwnd, null_mut(), 0, 0, 0, 0, SWP_SHOWWINDOW | SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER);
        assert_ne!(IsWindowVisible(hwnd), 0);
        ShowWindow(hwnd, SW_MINIMIZE);
        assert_ne!(IsIconic(hwnd), 0);
        retain();
        assert_ne!(SendMessageW(hwnd, WM_QUERYOPEN, 0, 0), 0);
        SendMessageW(hwnd, WM_SYSCOMMAND, SC_RESTORE as usize, 0);
        assert_eq!(IsIconic(hwnd), 0);
        retain();
        DestroyWindow(hwnd);
        DeleteObject(u.font.get());
        DeleteObject(u.row_font.get());
    }).join();
    assert_ne!(unsafe { CloseDesktop(desktop as _) }, 0);
    result.unwrap();
}
