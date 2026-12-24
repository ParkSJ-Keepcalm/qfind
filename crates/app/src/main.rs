//! qfind: the search window.
//!
//! Threads: UI (this file), search (searcher.rs), service follower
//! (sync.rs), cloud scanner supervisor (cloud.rs). Drawing uses only the
//! index and synthetic file types. Preview and explicit shell actions use workers.

#![windows_subsystem = "windows"]

mod actions;
mod cloud;
mod content;
mod drag;
mod explorer_tabs;
mod hang;
mod highlight;
mod history;
mod hits;
mod jobs;
mod opens;
mod panel;
mod preview;
mod preview_file;
mod preview_image;
mod results_list;
mod startup;
mod view;
mod watch;
use view::*;
mod model;
mod searcher;
mod settings;
mod sync;

use model::{DriveState, Shared, WM_INDEX_CHANGED, WM_RESULTS, WM_SHOW_ME, WM_STATUS, WM_TRAY};
use qfind_core::query::{ChosungRule, SearchOptions};
use qfind_core::search::Hit;
use qfind_core::segment::FILETIME_1970;
use searcher::{Request, Searcher};
use settings::Settings;
use std::cell::{Cell, RefCell};
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "qfind.main";
const ID_EDIT: usize = 100;
const ID_LIST: usize = 101;
const ID_STATUS: usize = 102;
const ID_CHIP: usize = 200; // + drive number
const ID_RULE_A: usize = 300;
const ID_RULE_B: usize = 301;
const ID_RULE_C: usize = 302;
const ID_LIVE: usize = 311;
const ID_EXPLORER_TABS: usize = 312;
const ID_RESCAN: usize = 310;
const ID_EXIT: usize = 320;
const ID_HELP: usize = 330;
const ID_HANG_FOLDER: usize = 331;
const ID_OPEN: usize = 340;
const ID_OPEN_FOLDER: usize = 341;
const ID_COPY_PATH: usize = 342;
const ID_COPY_NAME: usize = 343;
const ID_PROPERTIES: usize = 344;
const TIMER_REFRESH: usize = 1;
const TIMER_RETRY: usize = 3;
const TIMER_NOTICE: usize = 4;
const TIMER_HIDDEN: usize = 6;
const HIDDEN_IDLE: Duration = Duration::from_secs(10);
// Claude's tests showed unexplained memory behavior; revisit after 0.2.3.
const RELEASE_HIDDEN_RESULTS: bool = false;
const RETRY_PAINT: u8 = 1;
const RETRY_STATUS: u8 = 2;
const RETRY_RESULTS: u8 = 4;
const HOTKEY_SHOW: i32 = 1;

/// The embedded app icon (resource 1, see qfind.rc) at the system's large
/// or small icon size; the stock icon if the resource is missing.
fn app_icon(small: bool) -> HICON {
    unsafe {
        let (cx, cy) = if small {
            (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON))
        } else {
            (GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON))
        };
        let inst = GetModuleHandleW(null());
        let h = LoadImageW(inst, 1 as *const u16, IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR);
        if h.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            h as HICON
        }
    }
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

struct Ui {
    hwnd: HWND,
    edit: HWND,
    list: HWND,
    status: HWND,
    chips: Vec<(u8, HWND)>,
    font: Cell<HFONT>,
    shared: Arc<Shared>,
    searcher: Arc<Searcher>,
    settings: RefCell<Settings>,
    hits: RefCell<hits::Hits>,
    hidden_since: Cell<Option<Instant>>,
    results_state: Cell<ResultsState>,
    /// Id of the newest request; results with another id are dropped.
    req_id: Cell<u64>,
    filters: Vec<HWND>,
    panel: Vec<panel::Control>,
    preview: preview::Pane,
    preview_toggle: HWND,
    body: Cell<bool>,
    rename: RefCell<Option<(HWND, Hit, u64, String)>>,
    file_operation: Cell<bool>,
    quit_after_operation: Cell<bool>,
    drag_pending: Cell<bool>,
    drag_cancelled: Cell<bool>,
    drag_worker: std::cell::OnceCell<Option<drag::Worker>>,
    replies: jobs::Replies,
    completed: mpsc::Receiver<jobs::Reply>,
    disk: mpsc::Sender<jobs::Disk>,
    desktop: mpsc::Sender<jobs::Desktop>,
    shell: mpsc::SyncSender<jobs::Shell>,
    open_epoch: Cell<u64>,
    startup_enabled: Cell<bool>,
    type_requests: mpsc::SyncSender<Option<String>>,
    rows: RefCell<Rows>,
    drive_status: RefCell<Vec<DriveState>>,
    retry: Cell<u8>,
    notice: Cell<Option<&'static str>>,
    all: HWND,
    types: RefCell<Types>,
    note: RefCell<Option<String>>,
    row_font: Cell<HFONT>,
    dpi: Cell<i32>,
    hotkey_failed: Cell<bool>,
    ole: bool,
    icons_attached: Cell<bool>,
    terms: RefCell<highlight::Terms>,
    history: RefCell<history::History>,
    displayed: RefCell<String>,
    /// Version of the index our current hits were computed from.
    hits_version: Cell<u64>,
    generations: Cell<[u64; 26]>,
    last_refresh: Cell<Instant>,
    last_typed: Cell<Instant>,
    last_millis: Cell<f64>,
    rescan: mpsc::Sender<Option<u8>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultsState {
    Retained,
    Released,
    Restoring,
}

thread_local! {
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

fn ui() -> Option<Rc<Ui>> {
    UI.with(|u| u.borrow().clone())
}

fn main() {
    // Setup runs this short-lived process with the desktop user's token.
    if let Some(arg) = std::env::args().nth(1) {
        if arg == hang::DUMP_ARG {
            let mut args = std::env::args_os().skip(2);
            let pid = args.next().and_then(|s| s.to_str()?.parse().ok());
            let path = args.next().map(std::path::PathBuf::from);
            let result = pid.zip(path).filter(|(_, path)| {
                path.parent() == hang::directory().as_deref()
                    && path.extension().is_some_and(|ext| ext == "partial")
            })
                .ok_or(ERROR_INVALID_PARAMETER).and_then(|(pid, path)| hang::dump_child(pid, &path));
            std::process::exit(result.err().unwrap_or(0) as i32);
        }
        if matches!(arg.as_str(), "--enable-autostart" | "--disable-autostart" | "--cleanup-user") {
            if !startup::set(arg == "--enable-autostart") {
                std::process::exit(1);
            }
            if arg == "--cleanup-user" {
                let Some(base) = std::env::var_os("APPDATA") else { std::process::exit(2) };
                let dir = std::path::PathBuf::from(base).join("qfind");
                if !dir.is_absolute()
                    || std::fs::remove_dir_all(dir).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound)
                {
                    std::process::exit(2);
                }
            } else if !settings::path().is_file() {
                // Mark first run complete so it won't override an unchecked box.
                Settings::default().save();
                if !settings::path().is_file() {
                    std::process::exit(3);
                }
            }
            return;
        }
    }
    let background = std::env::args().any(|a| a == "--background");
    unsafe {
        // One window per user session: a second start just shows the first.
        let mutex_name = w("Local\\qfind-app");
        CreateMutexW(null(), 0, mutex_name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let other = FindWindowW(w(CLASS).as_ptr(), null());
            if !other.is_null() {
                PostMessageW(other, WM_SHOW_ME, 0, 0);
            }
            return;
        }
    }

    let settings = Settings::load();
    if matches!(settings::path().try_exists(), Ok(false)) {
        startup::set(true);
        settings.save();
    }
    // Describing a drive can hang on a broken cloud driver: drives::list
    // gives each one its own deadline.
    let infos = qfind_win::drives::list(Duration::from_secs(3));
    let mut local = Vec::new();
    let mut cloud = Vec::new();
    let mut states = Vec::new();
    for d in &infos {
        let is_local = d.kind == qfind_win::drives::DriveKind::LocalNtfs;
        if is_local {
            local.push(d.drive);
        } else {
            cloud.push(d.drive);
        }
        states.push(DriveState {
            drive: d.drive,
            status: if is_local { "연결 중".into() } else { "대기".into() },
            items: 0,
        });
    }
    let history = history::History::load(settings.history);
    let diagnostics = hang::directory().zip(std::env::current_exe().ok());
    hang::register_wct_com();
    let (desktop, desktop_stopped) = jobs::desktop();
    let disk_thread = std::thread::Builder::new().name("window".into()).spawn(move || {
        let startup = hang::enter(hang::Area::Startup);
        let _probe = hang::Probe::install();
        let _watchdog = diagnostics.and_then(|(dir, exe)| hang::start(dir, exe).ok());
        run_window(background, settings, history, states, local, cloud, desktop, startup)
    }).unwrap().join().unwrap();
    let _ = disk_thread.join();
    let _ = desktop_stopped.recv_timeout(Duration::from_millis(250));
}

fn run_window(
    background: bool, settings: Settings, history: history::History, states: Vec<DriveState>,
    local: Vec<u8>, cloud: Vec<u8>, desktop: mpsc::Sender<jobs::Desktop>, startup: hang::Mark,
) -> std::thread::JoinHandle<()> {
    let shared = Arc::new(Shared::new(states.clone()));
    let opens = jobs::OpenSnapshot::default();
    let searcher = Searcher::start(shared.clone(), opens.clone());
    let (replies, completed) = jobs::Replies::new(shared.clone());
    let (disk, disk_thread) = jobs::disk(replies.clone(), opens);
    shared.cloud_live.store(settings.cloud_live, Ordering::Release);
    let (rescan_tx, rescan_rx) = mpsc::channel();

    let ole = unsafe {
        let _mark = hang::enter(hang::Area::Ole);
        windows_sys::Win32::System::Ole::OleInitialize(null()) >= 0
    };
    let local_mask = local.iter().fold(0, |mask, &drive| mask | 1 << drive);
    let hwnd = create_window(ole, &states, shared.clone(), searcher, settings.clone(), local_mask, rescan_tx,
        history, replies, completed, disk.clone(), desktop);
    if hwnd.is_null() {
        if ole {
            unsafe { windows_sys::Win32::System::Ole::OleUninitialize() }
        }
        let _ = disk.send(jobs::Disk::Quit);
        return disk_thread;
    }
    shared.hwnd.store(hwnd as isize, Ordering::Release);
    // Jobs and the initial search can finish before the window is published.
    shared.post(jobs::WM_JOBS);
    shared.post(WM_RESULTS);

    {
        let s = shared.clone();
        std::thread::Builder::new().name("sync".into()).spawn(move || sync::run(s, local)).unwrap();
    }
    if !cloud.is_empty() {
        let s = shared.clone();
        let minutes = settings.cloud_minutes;
        std::thread::Builder::new()
            .name("cloud".into())
            .spawn(move || cloud::run(s, cloud, minutes, rescan_rx))
            .unwrap();
    }

    unsafe {
        {
            let _mark = hang::enter(hang::Area::Show);
            ShowWindow(hwnd, if background { SW_HIDE } else { SW_SHOW });
        }
        if let Some(u) = ui() {
            if background { arm_hidden(&u); }
            SetFocus(u.edit);
            history::arm(&u);
            preview::changed(&u, false);
        }
        drop(startup);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if hang::acknowledge(msg.message) { continue; }
            let _mark = hang::message(msg.message, Some(hang::Area::Window));
            if msg.message == WM_LBUTTONUP {
                if let Some(u) = ui() { u.drag_cancelled.set(true); }
            }
            if (msg.message == WM_KEYDOWN || (msg.message == WM_SYSKEYDOWN && msg.lParam & (1 << 29) != 0))
                && handle_key(&msg)
            {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if let Some(u) = ui() {
            if ole {
                let _mark = hang::enter(hang::Area::Ole);
                windows_sys::Win32::System::Ole::OleUninitialize();
            }
            DeleteObject(u.font.get());
            if !u.row_font.get().is_null() {
                DeleteObject(u.row_font.get());
            }
        }
    }
    let _ = disk.send(jobs::Disk::Quit);
    disk_thread
}

fn create_window(
    ole: bool,
    drives: &[DriveState],
    shared: Arc<Shared>,
    searcher: Arc<Searcher>,
    settings: Settings,
    local_mask: u32,
    rescan: mpsc::Sender<Option<u8>>,
    history: history::History,
    replies: jobs::Replies,
    completed: mpsc::Receiver<jobs::Reply>,
    disk: mpsc::Sender<jobs::Disk>,
    desktop: mpsc::Sender<jobs::Desktop>,
) -> HWND {
    unsafe {
        let inst = GetModuleHandleW(null());
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES | ICC_DATE_CLASSES,
        };
        InitCommonControlsEx(&icc);
        if !results_list::register(inst) {
            return null_mut();
        }
        let class = w(CLASS);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: inst,
            hIcon: app_icon(false),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_WINDOW + 1) as usize as HBRUSH,
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            w("qfind").as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1100,
            700,
            null_mut(),
            build_menu(drives),
            inst,
            null(),
        );
        if hwnd.is_null() {
            return hwnd;
        }
        hang::attach(hwnd);
        let child = |class: &str, text: &str, style: u32, id: usize| {
            CreateWindowExW(
                0,
                w(class).as_ptr(),
                w(text).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                0,
                0,
                hwnd,
                id as HMENU,
                inst,
                null(),
            )
        };
        let edit = child("EDIT", "", WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32, ID_EDIT);
        watch_edit(edit);
        let preview_toggle = child("BUTTON", "미리보기", (BS_CHECKBOX | BS_PUSHLIKE) as u32, preview::TOGGLE);
        let cue = w("파일·폴더 이름 또는 초성 검색 (예: 가정통신문, ㄱㅈㅌㅅ)");
        SendMessageW(edit, EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
        let list = results_list::create(hwnd, inst);
        if list.is_null() {
            hang::attach(null_mut());
            DestroyWindow(hwnd);
            return null_mut();
        }
        let status = child("msctls_statusbar32", "", SBARS_SIZEGRIP, ID_STATUS);
        let mut chips = Vec::new();
        for d in drives {
            let text = drive_label(d);
            let b =
                child("BUTTON", &text, WS_TABSTOP | (BS_AUTOCHECKBOX | BS_PUSHLIKE) as u32, ID_CHIP + d.drive as usize);
            chips.push((d.drive, b));
        }
        let mut filters = Vec::new();
        for (i, (label, _)) in FILTERS.iter().enumerate() {
            filters.push(child("BUTTON", label, BS_AUTOCHECKBOX as u32, FILTER + i));
        }
        let panel = panel::create(hwnd, child, &filters, &settings);
        let all = child("BUTTON", "전체", 0, ALL);
        let [left, top, right, bottom] = settings.window;
        if (350..=32767).contains(&right.saturating_sub(left)) && (200..=32767).contains(&bottom.saturating_sub(top)) {
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = std::mem::size_of_val(&wp) as u32;
            wp.showCmd = SW_HIDE as u32;
            wp.rcNormalPosition = RECT { left, top, right, bottom };
            SetWindowPlacement(hwnd, &wp);
        }
        let now = Instant::now();
        let u = Rc::new(Ui {
            hwnd,
            edit,
            list,
            status,
            chips,
            font: Cell::new(null_mut()),
            shared,
            searcher,
            history: RefCell::new(history),
            shell: jobs::shell(disk.clone()),
            open_epoch: Cell::new(0),
            startup_enabled: Cell::new(false),
            type_requests: start_types(replies.clone()),
            replies,
            completed,
            disk,
            desktop,
            rows: RefCell::default(),
            drive_status: RefCell::new(drives.to_vec()),
            retry: Cell::new(0),
            notice: Cell::new(None),
            file_operation: Cell::new(false),
            quit_after_operation: Cell::new(false),
            drag_pending: Cell::new(false),
            drag_cancelled: Cell::new(false),
            drag_worker: std::cell::OnceCell::new(),
            displayed: RefCell::default(),
            terms: RefCell::default(),
            settings: RefCell::new(settings),
            hits: RefCell::default(),
            hidden_since: Cell::new(None),
            results_state: Cell::new(ResultsState::Retained),
            req_id: Cell::new(0),
            filters,
            panel,
            preview: preview::Pane::new(local_mask),
            preview_toggle,
            body: Cell::new(false),
            rename: RefCell::default(),
            all,
            types: RefCell::new(Types::default()),
            note: RefCell::new(None),
            row_font: Cell::new(null_mut()),
            dpi: Cell::new(96),
            hotkey_failed: Cell::new(false),
            ole,
            icons_attached: Cell::new(false),
            hits_version: Cell::new(0),
            generations: Cell::default(),
            last_refresh: Cell::new(now),
            last_typed: Cell::new(now - Duration::from_secs(60)),
            last_millis: Cell::new(0.0),
            rescan,
        });
        UI.with(|cell| *cell.borrow_mut() = Some(u.clone()));
        add_columns(&u);
        apply_dpi(&u);
        sync_controls(&u);
        if u.settings.borrow().top {
            always_on_top(&u, true)
        }
        update_sort_arrow(&u);
        let _ = u.desktop.send(jobs::Desktop::Tray(hwnd as usize, true));
        // Ctrl+Alt+F brings the window up from anywhere.
        {
            let _mark = hang::enter(hang::Area::Hotkey);
            u.hotkey_failed.set(RegisterHotKey(hwnd, HOTKEY_SHOW, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, b'F' as u32) == 0);
        }
        run_search(&u, true);
        hwnd
    }
}

fn add_columns(u: &Ui) {
    for (i, name) in COLS.iter().enumerate() {
        let text = w(name);
        let mut c: LVCOLUMNW = unsafe { std::mem::zeroed() };
        c.mask = LVCF_TEXT | LVCF_WIDTH | LVCF_FMT | LVCF_SUBITEM;
        c.fmt = if i == 3 { LVCFMT_RIGHT } else { LVCFMT_LEFT };
        c.cx = 0;
        c.pszText = text.as_ptr() as *mut u16;
        c.iSubItem = i as i32;
        unsafe { SendMessageW(u.list, LVM_INSERTCOLUMNW, i, &c as *const _ as isize) };
    }
}

fn scale(u: &Ui, px: i32) -> i32 {
    let dpi = unsafe { GetDpiForWindow(u.hwnd) }.max(96) as i32;
    px * dpi / 96
}

fn font_px(u: &Ui) -> i32 {
    [12, 13, 15][u.settings.borrow().font]
}
fn apply_dpi(u: &Ui) {
    let _mark = hang::enter(hang::Area::Dpi);
    unsafe {
        u.dpi.set(GetDpiForWindow(u.hwnd) as i32);
        let old = u.font.get();
        let old_row = u.row_font.get();
        let make = |px| {
            CreateFontW(
                -scale(u, px),
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                1, // DEFAULT_CHARSET
                0,
                0,
                5, // CLEARTYPE_QUALITY
                0,
                w("Malgun Gothic").as_ptr(),
            )
        };
        let font = make(font_px(u));
        // Let report view measure a larger font, then draw with the original at item prepaint.
        let row = if u.settings.borrow().spacious { make(font_px(u) + 4) } else { null_mut() };
        u.row_font.set(row);
        u.font.set(font);
        for h in [u.edit, u.list, u.status, u.all, u.preview_toggle]
            .into_iter()
            .chain(u.panel.iter().map(|c| c.hwnd))
            .chain(u.chips.iter().map(|c| c.1))
        {
            SendMessageW(h, WM_SETFONT, if h == u.list && !row.is_null() { row } else { font } as usize, 1);
        }
        if !old_row.is_null() {
            DeleteObject(old_row);
        }
        widths(u);
        if !old.is_null() {
            DeleteObject(old);
        }
    }
    layout(u);
}

fn layout(u: &Ui) {
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(u.hwnd, &mut rc);
        let m = scale(u, 8);
        let eh = scale(u, font_px(u) + 12);
        let ch = scale(u, font_px(u) + 10);
        let cw = scale(u, font_px(u) * 7 + 12);
        SendMessageW(u.status, WM_SIZE, 0, 0);
        let mut src: RECT = std::mem::zeroed();
        GetWindowRect(u.status, &mut src);
        let sh = src.bottom - src.top;
        let width = (rc.right - 2 * m).max(0);
        let bw = width.min(scale(u, 90));
        MoveWindow(u.edit, m, m, (width - bw - m).max(0), eh, 1);
        MoveWindow(u.preview_toggle, rc.right - m - bw, m, bw, eh, 1);
        let mut x = m;
        let y = m + eh + scale(u, 6);
        for (_, b) in &u.chips {
            MoveWindow(*b, x, y, cw, ch, 1);
            x += cw + scale(u, 4);
        }
        MoveWindow(u.all, x, y, scale(u, 48), ch, 1);
        let ly = y + ch + scale(u, 6);
        let (panel, preview) = { let s = u.settings.borrow(); (s.panel, s.preview) };
        let pw = if panel { scale(u, font_px(u) * 22 + 48) } else { 0 };
        let pw = if preview { pw.min((rc.right - scale(u, 240)).max(rc.right / 2)) } else { pw };
        let height = (rc.bottom - sh - ly).max(0);
        let left = (rc.right - pw).max(0);
        let pane = if preview { u.preview.window(u.hwnd) } else { preview::close(u); null_mut() };
        if pane.is_null() {
            MoveWindow(u.list, 0, ly, left, height, 1);
        } else {
            let (lw, lh, px, py, vw, vh) = if left >= scale(u, 560) {
                let vw = scale(u, 320);
                (left - vw, height, left - vw, ly, vw, height)
            } else {
                let vh = height / 2;
                (left, height - vh, 0, ly + height - vh, left, vh)
            };
            let flags = SWP_NOACTIVATE | SWP_NOZORDER;
            let batch = BeginDeferWindowPos(2);
            let batch = if batch.is_null() { batch } else { DeferWindowPos(batch, u.list, null_mut(), 0, ly, lw, lh, flags) };
            let batch = if batch.is_null() { batch } else { DeferWindowPos(batch, pane, null_mut(), px, py, vw, vh, flags | SWP_SHOWWINDOW) };
            if batch.is_null() || EndDeferWindowPos(batch) == 0 {
                MoveWindow(u.list, 0, ly, lw, lh, 1);
                SetWindowPos(pane, null_mut(), px, py, vw, vh, flags | SWP_SHOWWINDOW);
            }
            InvalidateRect(pane, null(), 0);
        }
        panel::layout(u, rc.right - pw + m, ly, (pw - 2 * m).max(0), height);
        update_status(u);
    }
}

fn drive_mask(u: &Ui) -> u32 {
    let mut mask = 0u32;
    for (d, b) in &u.chips {
        if unsafe { SendMessageW(*b, BM_GETCHECK, 0, 0) } == BST_CHECKED as isize {
            mask |= 1 << d;
        }
    }
    mask
}

fn edit_text(u: &Ui) -> String {
    control_text(u.edit)
}
fn control_text(edit: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(edit).max(0) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
        String::from_utf16_lossy(&buf[..got])
    }
}

/// Send the current query. `new_query`: the user changed something (reset
/// the scroll position when results come); otherwise a refresh after the
/// index changed (keep position and selection).
fn run_search(u: &Ui, new_query: bool) {
    if u.results_state.get() == ResultsState::Released { return; }
    let id = u.req_id.get() + if new_query { 1_000_000 } else { 1 };
    u.req_id.set(id);
    if new_query {
        unsafe {
            KillTimer(u.hwnd, TIMER_REFRESH);
            history::cancel(u);
        }
    }
    let s = u.settings.borrow();
    let (filters, folders, impossible) = filtered(panel::restrictions(u, &s), &s);
    u.last_refresh.set(Instant::now());
    u.searcher.submit(Request {
        id,
        text: edit_text(u),
        filters,
        paths: s.paths,
        exact: s.exact,
        body: u.body.get(),
        frequent: s.frequent,
        folders,
        mask: if impossible { 0 } else { drive_mask(u) },
        sort: s.sort,
        descending: s.descending,
        opts: SearchOptions { chosung_rule: u.settings.borrow().chosung },
    });
    if new_query {
        u.last_typed.set(Instant::now());
        NEW_QUERY_PENDING.with(|c| c.set(true));
    }
}

thread_local! {
    static NEW_QUERY_PENDING: Cell<bool> = const { Cell::new(false) };
}

/// How long to wait before re-running the current search after the index
/// changed. None = run it now.
///
/// Why it matters: on a busy disk the service sends changes several times a
/// second. Re-running a 1.9 M item search (5-10 ms, 150 ms with an empty
/// query and full sort) on every batch wastes CPU and makes the list jump
/// under the user's cursor; waiting too long shows stale results.
fn refresh_delay(since_last_refresh: Duration, since_last_typed: Duration, results: usize) -> Option<Duration> {
    // TODO(human): decide the refresh policy. The inputs are the time since
    // the last search ran, the time since the user last typed or clicked,
    // and how many results are on screen. Placeholder: at most once a second.
    let _ = (since_last_typed, results);
    let min = Duration::from_secs(1);
    (since_last_refresh < min).then(|| min - since_last_refresh)
}

// Keep a multi-selection stable during a drag. Retry the refresh after
// selection collapses, without scanning the result set to remap every hit.
fn defer_for_selection(u: &Ui) -> bool {
    unsafe {
        if !NEW_QUERY_PENDING.with(Cell::get) && SendMessageW(u.list, LVM_GETSELECTEDCOUNT, 0, 0) > 1 {
            SetTimer(u.hwnd, TIMER_REFRESH, 1000, None);
            return true;
        }
    }
    false
}
fn on_index_changed(u: &Ui) {
    if u.results_state.get() != ResultsState::Retained || u.rename.borrow().is_some() {
        return;
    }
    if defer_for_selection(u) {
        return;
    }
    if u.body.get() || !content::split_query(&edit_text(u)).1.is_empty() {
        return;
    }
    let delay = refresh_delay(u.last_refresh.get().elapsed(), u.last_typed.get().elapsed(), u.hits.borrow().len());
    unsafe {
        match delay {
            None => {
                KillTimer(u.hwnd, TIMER_REFRESH);
                run_search(u, false);
            }
            Some(d) => {
                SetTimer(u.hwnd, TIMER_REFRESH, d.as_millis().clamp(10, 60_000) as u32, None);
            }
        }
    }
}

fn on_results(u: &Ui) {
    let result = match u.searcher.done.try_lock() {
        Ok(mut done) => done.take(),
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().take(),
        Err(std::sync::TryLockError::WouldBlock) => {
            retry_ui(u, RETRY_RESULTS);
            return;
        }
    };
    let Some(r) = result else { return };
    if r.id != u.req_id.get() || u.results_state.get() == ResultsState::Released {
        return; // an older request finished just before its cancel
    }
    if u.rename.borrow().is_some() {
        return;
    }
    if r.progress {
        *u.note.borrow_mut() = r.note;
        update_status(u);
        return;
    }
    if defer_for_selection(u) {
        return;
    }
    let fresh = NEW_QUERY_PENDING.with(|c| c.replace(false));
    if fresh {
        let query = edit_text(u);
        if *u.displayed.borrow() != query {
            *u.terms.borrow_mut() = highlight::Terms::parse(&query);
            *u.displayed.borrow_mut() = query;
        }
    }
    let selected = if fresh {
        None
    } else {
        selected_hit(u).filter(|h| u.generations.get()[h.drive() as usize] == r.generations[h.drive() as usize])
    };
    let count = r.hits.len();
    u.last_millis.set(r.millis);
    u.hits_version.set(r.version);
    u.generations.set(r.generations);
    *u.note.borrow_mut() = r.note;
    *u.hits.borrow_mut() = r.hits;
    u.preview.updating_list.set(true);
    unsafe {
        if fresh {
            SendMessageW(u.list, LVM_SETITEMCOUNT, count, 0);
            set_selection(u, None);
            if count > 0 {
                SendMessageW(u.list, LVM_ENSUREVISIBLE, 0, 0);
            }
        } else {
            SendMessageW(u.list, LVM_SETITEMCOUNT, count, (LVSICF_NOSCROLL | LVSICF_NOINVALIDATEALL) as isize);
            let pos = selected.and_then(|h| u.hits.borrow().position(h));
            set_selection(u, pos);
            InvalidateRect(u.list, null(), 0);
        }
    }
    u.preview.updating_list.set(false);
    preview::changed(u, true);
    update_status(u);
    if fresh && u.results_state.get() != ResultsState::Restoring {
        history::results(u)
    }
    if u.results_state.replace(ResultsState::Retained) == ResultsState::Restoring {
        show_window(u);
    }
    // Index changed while we searched: go again (refresh_delay paces it).
    if u.shared.version.load(Ordering::Acquire) != r.version {
        on_index_changed(u);
    }
}

fn selected_index(u: &Ui) -> Option<usize> {
    let i = unsafe { SendMessageW(u.list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize) };
    (i >= 0).then_some(i as usize)
}

fn selected_hit(u: &Ui) -> Option<Hit> {
    selected_index(u).and_then(|i| u.hits.borrow().get(i))
}

fn set_selection(u: &Ui, pos: Option<usize>) {
    let updating = u.preview.updating_list.replace(true);
    unsafe {
        let mut it: LVITEMW = std::mem::zeroed();
        it.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
        it.state = 0;
        SendMessageW(u.list, LVM_SETITEMSTATE, usize::MAX, &it as *const _ as isize);
        if let Some(p) = pos {
            it.state = LVIS_SELECTED | LVIS_FOCUSED;
            SendMessageW(u.list, LVM_SETITEMSTATE, p, &it as *const _ as isize);
        }
    }
    u.preview.updating_list.set(updating);
    preview::changed(u, false);
}

fn update_status(u: &Ui) {
    let n = u.hits.borrow().len();
    let mut text = format!("{}개   {:.0}ms", group(n as u64), u.last_millis.get());
    if let Some(note) = u.notice.get().or(u.note.borrow().as_deref()) {
        text.push_str("   ");
        text.push_str(note)
    }
    let mut states = String::new();
    if u.hotkey_failed.get() {
        states.push_str("Ctrl+Alt+F 등록 실패 (단축키 충돌 확인)   ")
    }
    match u.shared.drives.try_lock() {
        Ok(drives) => u.drive_status.replace(drives.clone()),
        Err(std::sync::TryLockError::Poisoned(e)) => u.drive_status.replace(e.into_inner().clone()),
        Err(std::sync::TryLockError::WouldBlock) => {
            retry_ui(u, RETRY_STATUS);
            Vec::new()
        }
    };
    for d in u.drive_status.borrow().iter() {
        states.push_str(&format!("   {}: {}", (b'A' + d.drive) as char, d.status));
        if d.items > 0 && !d.status.contains("읽는 중") {
            states.push_str(&format!(" {}", group(d.items)));
        }
    }
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(u.status, &mut r);
        let mut size: SIZE = std::mem::zeroed();
        let label = w(&text);
        let dc = GetDC(u.status);
        let old = SelectObject(dc, u.font.get());
        GetTextExtentPoint32W(dc, label.as_ptr(), label.len() as i32 - 1, &mut size);
        SelectObject(dc, old);
        ReleaseDC(u.status, dc);
        let parts = [(size.cx + scale(u, 24)).min(r.right * 3 / 4), -1];
        SendMessageW(u.status, SB_SETPARTS, 2, parts.as_ptr() as isize);
        SendMessageW(u.status, SB_SETTEXTW, 0, label.as_ptr() as isize);
        SendMessageW(u.status, SB_SETTEXTW, 1, w(&states).as_ptr() as isize);
    }
}

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn fmt_size(size: u64) -> String {
    if size >= 1 << 30 {
        return format!("{:.1} GB", size as f64 / 1073741824.);
    }
    if size >= 1 << 20 {
        return format!("{:.1} MB", size as f64 / 1048576.);
    }
    format!("{} KB", group(size.div_ceil(1024)))
}

fn fmt_time(secs: u32) -> String {
    if secs == 0 {
        return String::new();
    }
    unsafe {
        let t = secs as u64 * 10_000_000 + FILETIME_1970;
        let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
        let mut local: FILETIME = std::mem::zeroed();
        let mut st: SYSTEMTIME = std::mem::zeroed();
        if windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime(&ft, &mut local) == 0
            || windows_sys::Win32::System::Time::FileTimeToSystemTime(&local, &mut st) == 0
        {
            return String::new();
        }
        format!("{:04}-{:02}-{:02} {:02}:{:02}", st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute)
    }
}

fn retry_ui(u: &Ui, request: u8) {
    let pending = u.retry.get();
    u.retry.set(pending | request);
    if pending == 0 {
        unsafe { SetTimer(u.hwnd, TIMER_RETRY, 50, None) };
    }
}

fn notice(u: &Ui, text: &'static str) {
    u.notice.set(Some(text));
    update_status(u);
    unsafe { SetTimer(u.hwnd, TIMER_NOTICE, 3000, None) };
}

fn index_busy(u: &Ui) {
    notice(u, "색인을 갱신하는 중입니다. 잠시 후 다시 시도하세요");
}

fn lookup_path(shared: &Shared, h: Hit, generation: u64) -> Result<Option<String>, model::Busy> {
    Ok(lookup_item(shared, h, generation)?.map(|(path, _)| path))
}

fn lookup_item(shared: &Shared, h: Hit, generation: u64) -> Result<Option<(String, bool)>, model::Busy> {
    shared.try_index(|index| {
        let segment = model::live_segment(index, h, generation)?;
        Some((segment.display_path(h.idx())?, segment.is_dir(h.idx())))
    })
}

fn selected_item(u: &Ui) -> Option<(String, bool)> {
    let h = selected_hit(u)?;
    let generation = u.generations.get()[h.drive() as usize];
    match lookup_item(&u.shared, h, generation) {
        Ok(item) => item,
        Err(model::Busy) => {
            index_busy(u);
            None
        }
    }
}

fn launch(u: &Ui, action: jobs::Shell) {
    if u.shell.try_send(action).is_err() {
        notice(u, "탐색기가 처리 중입니다. 잠시 후 다시 시도하세요");
    }
}

fn open_job(u: &Ui, location: bool) -> Option<jobs::Shell> {
    let (path, is_dir) = selected_item(u)?;
    let tabs = (location || is_dir) && u.settings.borrow().explorer_tabs;
    let target = if location {
        jobs::OpenTarget::Location(path)
    } else {
        jobs::OpenTarget::Item(path, u.open_epoch.get())
    };
    Some(jobs::Shell::Open { target, tabs })
}

fn open_selected(u: &Ui, location: bool) {
    let Some(job) = open_job(u, location) else { return };
    history::record(u);
    launch(u, job);
}

fn show_properties(u: &Ui) {
    let Some((path, _)) = selected_item(u) else { return };
    launch(u, jobs::Shell::Properties(path));
}

fn save_settings(u: &Ui, settings: &Settings) {
    let _ = u.disk.send(jobs::Disk::Settings(settings.clone()));
}

fn on_jobs(u: &Ui) {
    while let Ok(reply) = u.completed.try_recv() {
        match reply {
            jobs::Reply::OpensChanged => on_index_changed(u),
            jobs::Reply::OpensCleared(ok) => {
                if !ok { notice(u, "열기 기록을 지울 수 없습니다."); }
                run_search(u, false);
            }
            jobs::Reply::Startup(enabled) => {
                u.startup_enabled.set(enabled);
                unsafe { CheckMenuItem(GetSubMenu(GetMenu(u.hwnd), 3), STARTUP as u32,
                    if enabled { MF_CHECKED } else { MF_UNCHECKED }); }
            }
            jobs::Reply::Warning(text) => notice(u, text),
            jobs::Reply::Renamed => run_search(u, false),
            jobs::Reply::Deleted(items) => actions::deleted(u, items),
            jobs::Reply::OperationDone => {
                u.file_operation.set(false);
                if u.quit_after_operation.get() {
                    exit_window(u);
                    return;
                }
            }
            jobs::Reply::Drag(data) => drag::ready(u, data),
            jobs::Reply::Type(key, images, icon, text) => type_ready(u, key, images, icon, text),
            jobs::Reply::Preview(id, result) => preview::ready(u, id, result),
        }
    }
}

fn copy_text(hwnd: HWND, text: &str) {
    let data: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return;
        }
        EmptyClipboard();
        let bytes = data.len() * 2;
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if !mem.is_null() {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
                GlobalUnlock(mem);
                if SetClipboardData(13 /* CF_UNICODETEXT */, mem as HANDLE).is_null() {
                    GlobalFree(mem);
                }
            } else {
                GlobalFree(mem);
            }
        }
        CloseClipboard();
    }
}

fn copy_selected(u: &Ui, name_only: bool) {
    let Some((path, _)) = selected_item(u) else { return };
    let text = if name_only { path.rsplit('\\').next().unwrap_or(&path).to_string() } else { path };
    let _ = u.desktop.send(jobs::Desktop::Copy(u.hwnd as usize, text));
}

fn context_menu(u: &Ui) {
    if selected_index(u).is_none() {
        return;
    }
    unsafe {
        let m = CreatePopupMenu();
        AppendMenuW(m, MF_STRING, ID_OPEN, w("열기\tEnter").as_ptr());
        AppendMenuW(m, MF_STRING, ID_OPEN_FOLDER, w("파일 위치 열기\tCtrl+Enter").as_ptr());
        AppendMenuW(m, MF_SEPARATOR, 0, null());
        AppendMenuW(m, MF_STRING, ID_COPY_PATH, w("전체 경로 복사\tCtrl+C").as_ptr());
        AppendMenuW(m, MF_STRING, ID_COPY_NAME, w("이름 복사").as_ptr());
        AppendMenuW(m, MF_SEPARATOR, 0, null());
        AppendMenuW(m, MF_STRING, actions::RENAME, w("이름 바꾸기\tF2").as_ptr());
        AppendMenuW(m, MF_STRING, actions::DELETE, w("삭제\tDelete").as_ptr());
        AppendMenuW(m, MF_STRING, ID_PROPERTIES, w("속성\tAlt+Enter").as_ptr());
        let mut pt: POINT = std::mem::zeroed();
        GetCursorPos(&mut pt);
        let cmd = popup_menu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, u.hwnd);
        DestroyMenu(m);
        if cmd != 0 {
            on_command(u, cmd as usize, 0);
        }
    }
}

fn update_sort_arrow(u: &Ui) {
    let (col, desc) = {
        let s = u.settings.borrow();
        (s.sort, s.descending)
    };
    unsafe {
        let header = SendMessageW(u.list, LVM_GETHEADER, 0, 0) as HWND;
        for i in 0..5 {
            let mut item: HDITEMW = std::mem::zeroed();
            item.mask = HDI_FORMAT;
            SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as isize);
            item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
            if i == col {
                item.fmt |= if desc { HDF_SORTDOWN } else { HDF_SORTUP };
            }
            SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as isize);
        }
    }
}

fn arm_hidden(u: &Ui) {
    if RELEASE_HIDDEN_RESULTS && u.results_state.get() == ResultsState::Retained && u.hidden_since.get().is_none() {
        u.hidden_since.set(Some(Instant::now()));
        unsafe { SetTimer(u.hwnd, TIMER_HIDDEN, HIDDEN_IDLE.as_millis() as u32, None); }
    }
}

fn disarm_hidden(u: &Ui) {
    u.hidden_since.set(None);
    unsafe { KillTimer(u.hwnd, TIMER_HIDDEN); }
}

fn release_hidden(u: &Ui) {
    let Some(since) = u.hidden_since.get() else { return };
    if since.elapsed() < HIDDEN_IDLE { return; }
    disarm_hidden(u);
    unsafe {
        if IsWindowVisible(u.hwnd) != 0 && IsIconic(u.hwnd) == 0 { return; }
        KillTimer(u.hwnd, TIMER_REFRESH);
    }
    u.results_state.set(ResultsState::Released);
    let id = u.req_id.get() + 1;
    u.req_id.set(id);
    u.searcher.release(id);
    actions::finish(u, false);
    preview::pause(u);
    u.hits.take();
    u.rows.take();
    u.types.take();
    u.note.take();
    u.terms.take();
    u.displayed.take();
    unsafe {
        SendMessageW(u.list, LVM_SETITEMCOUNT, 0, 0);
        if u.icons_attached.replace(false) {
            SendMessageW(u.list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, 0);
        }
    }
}

fn show_window(u: &Ui) {
    let _mark = hang::enter(hang::Area::Show);
    disarm_hidden(u);
    match u.results_state.get() {
        ResultsState::Released => {
            u.results_state.set(ResultsState::Restoring);
            run_search(u, true);
            return;
        }
        ResultsState::Restoring => return,
        ResultsState::Retained => {}
    }
    unsafe {
        ShowWindow(u.hwnd, SW_SHOW);
        if IsIconic(u.hwnd) != 0 {
            ShowWindow(u.hwnd, SW_RESTORE);
        }
        history::arm(u);
        preview::changed(u, false);
        SetForegroundWindow(u.hwnd);
        SetFocus(u.edit);
        SendMessageW(u.edit, EM_SETSEL, 0, -1);
    }
}

fn add_tray(hwnd: HWND) {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = app_icon(true);
        let tip = w("qfind 파일 검색 (Ctrl+Alt+F)");
        let n = tip.len().min(nid.szTip.len());
        nid.szTip[..n].copy_from_slice(&tip[..n]);
        Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn remove_tray(hwnd: HWND) {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

const HELP: &str = r#"클릭으로 하기                                      직접 입력하기
검색칸에 이름 또는 초성 쓰기                 가정 통신문  /  ㄱㅈㅌㅅ
검색 → 초성 규칙에서 시작 위치 선택       학교 ㄱㅈ|계획 (학교와 둘 중 하나)
오른쪽 → 또는 / 여러 글자 / 한 글자         보고서|계획서  /  보고*.hwp  /  제?회.*
파일 종류 여러 개 체크 / 확장자 제외       *.hwp | *.hwpx  /  ext:pdf;hwp  /  !ext:tmp
찾을 대상 → 파일만 / 폴더만                  file:  /  folder:
폴더 경로까지 검색 / 제외할 낱말            2학년\평가  /  !임시 !사본
정확히 일치 (초성 변환 끄기)                 "ㄱㅈ"  /  "학교 계획"
문서 내용도 검색 (다시 시작하면 꺼짐)     content:평가  /  내용:평가
한글·PDF·텍스트는 느릴 수 있어요. 3,000개 이하로 좁히세요. 미다운로드 문서는 건너뜁니다.
수정한 날짜 → 오늘 / 어제 / 최근 7일       dm:today  /  dm:yesterday  /  dm:last7days
이번 주 / 이번 달 / 올해                         dm:thisweek  /  dm:thismonth  /  dm:thisyear
기간 지정 → 달력 두 개 (양 끝 포함)         dm:2026-12-01..2026-12-16  /  dm:2026-12-01
dm: 대신 datemodified: 또는 date-modified:도 됩니다.
크기 → 범위·초과·미만과 단위 선택 후 넣기   size:1mb..10mb  /  size:>100mb  /  size:<1kb
● 조건과 검색칸은 모두 적용됩니다. 날짜·크기가 0이면 해당 조건에서 빠집니다. 필터 초기화로 해제하세요.
검색 → 최근 검색 (F4, Alt+↓, Ctrl+↑/↓) → 기록 지우기에서 열기 기록도 지울 수 있습니다.
검색 → 자주 연 파일을 위에 표시 (이름 오름차순 앞 2,000개) · 보기 → 항상 위 (Ctrl+T)
보기 → 미리보기 창 또는 검색칸 옆 미리보기 버튼 · Alt+P
검색칸 선택 F3 / Ctrl+F / Alt+D · Enter로 목록 이동 · 더블클릭 또는 Enter로 열기
경로 더블클릭 Ctrl+Enter · 우클릭 → 속성 Alt+Enter / 경로 복사 Ctrl+C 또는 Ctrl+Shift+C
목록에서 끌어 놓기 · 우클릭 → 이름 바꾸기 F2 / 삭제 Delete (휴지통) · Shift+Delete 영구 삭제
창 닫기 Esc / Ctrl+W · 어디서나 Ctrl+Alt+F · 클라우드 변경은 30분마다 반영, 바로 보려면 도구 → 다시 읽기 F5
멈춤 기록은 도움말 → 멈춤 기록 폴더 열기에서 볼 수 있습니다."#;

const LIVE_WARNING: &str = "클라우드 실시간 반영은 기본으로 꺼져 있습니다.\n\n\
파일이 아주 많은 구글 드라이브 같은 클라우드 드라이브를 계속 감시하면 \
드라이브 프로그램에 부담이 가서 컴퓨터 전체가 멈출 수 있습니다.\n\n\
켜지 않아도 클라우드 변경은 30분마다, 또는 도구 → 다시 읽기(F5)로 반영됩니다.\n\n\
그래도 켜시겠습니까?";

unsafe fn always_on_top(u: &Ui, on: bool) {
    SetWindowPos(
        u.hwnd,
        if on { HWND_TOPMOST } else { HWND_NOTOPMOST },
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
}

fn on_command(u: &Ui, id: usize, code: u32) {
    match id {
        ID_EDIT if code == EN_CHANGE => {
            history::changed(u);
            run_search(u, true)
        }
        RECENT..=549 => history::choose(u, id),
        ERASE => unsafe {
            history::clear(u);
            if message_box(
                u.hwnd,
                w("자주 연 파일 기록도 지울까요?").as_ptr(),
                w("검색 기록 지우기").as_ptr(),
                MB_YESNO | MB_ICONQUESTION,
            ) == IDYES
            {
                let epoch = u.open_epoch.get() + 1;
                u.open_epoch.set(epoch);
                let _ = u.disk.send(jobs::Disk::ClearOpens(epoch));
            }
        },
        TOP | FREQUENT => {
            let mut s = u.settings.borrow_mut();
            if id == TOP {
                s.top = !s.top
            } else {
                s.frequent = !s.frequent
            }
            let top = s.top;
            save_settings(u, &s);
            drop(s);
            if id == TOP {
                unsafe { always_on_top(u, top) }
            } else {
                run_search(u, true)
            }
            sync_controls(u);
        }
        actions::RENAME => actions::begin(u),
        preview::TOGGLE if code == 0 => {
            {
                let mut s = u.settings.borrow_mut();
                s.preview = !s.preview;
                save_settings(u, &s);
            }
            sync_preview(u, u.settings.borrow().preview);
            layout(u);
            preview::changed(u, false);
        }
        actions::DELETE => actions::delete(u, false),
        actions::EDITOR if code == EN_KILLFOCUS => actions::finish(u, false),
        600..=670 => unsafe { panel::command(u, id, code) },
        STARTUP => {
            let _ = u.disk.send(jobs::Disk::ToggleStartup);
        }
        HISTORY | HIGHLIGHT => {
            {
                let mut s = u.settings.borrow_mut();
                if id == HISTORY {
                    s.history = !s.history
                } else {
                    s.highlight = !s.highlight
                }
                save_settings(u, &s);
            }
            if id == HISTORY {
                if u.settings.borrow().history {
                    history::results(u)
                } else {
                    history::clear(u)
                }
            } else {
                unsafe {
                    InvalidateRect(u.list, null(), 1);
                }
            }
            sync_controls(u);
        }
        200..=225
        | ID_RULE_A..=ID_RULE_C
        | FILTER..=CLEAR
        | KIND..=422
        | FONT..=432
        | SPACE..=441
        | 451..=454
        | PANEL
        | SORT..=DESC
        | ALL
            if code == 0 =>
        {
            remember(u);
            {
                let mut s = u.settings.borrow_mut();
                match id {
                    ALL => s.drives_off = 0,
                    200..=225 => s.drives_off ^= 1 << (id - ID_CHIP),
                    ID_RULE_A => s.chosung = ChosungRule::Anywhere,
                    ID_RULE_B => s.chosung = ChosungRule::WordStart,
                    ID_RULE_C => s.chosung = ChosungRule::ShortAtWordStart,
                    CLEAR => s.filters = 0,
                    FILTER..=409 => s.filters ^= 1 << (id - FILTER),
                    KIND..=422 => s.kind = id - KIND,
                    FONT..=432 => s.font = id - FONT,
                    SPACE..=441 => s.spacious = id != SPACE,
                    451..=454 => s.hidden ^= 1 << (id - COLUMN),
                    PANEL => s.panel = !s.panel,
                    DESC => s.descending = !s.descending,
                    SORT..=474 => {
                        let by = id - SORT;
                        s.descending = if s.sort == by { !s.descending } else { by >= 3 };
                        s.sort = by;
                    }
                    _ => return,
                }
                save_settings(u, &s);
            }
            sync_controls(u);
            match id {
                FONT..=441 => apply_dpi(u),
                451..=454 => widths(u),
                PANEL => layout(u),
                _ => {
                    if (SORT..=DESC).contains(&id) {
                        update_sort_arrow(u)
                    }
                    unsafe {
                        SetFocus(u.edit);
                    }
                    run_search(u, true);
                }
            }
        }
        CLOSE => unsafe {
            SendMessageW(u.hwnd, WM_CLOSE, 0, 0);
        },
        ABOUT => unsafe {
            message_box(
                u.hwnd,
                w(concat!("qfind ", env!("CARGO_PKG_VERSION"), "\n파일·폴더 검색")).as_ptr(),
                w("qfind 정보").as_ptr(),
                MB_ICONINFORMATION,
            );
        },
        CONFIG => launch(u, jobs::Shell::Config),
        ID_HANG_FOLDER => launch(u, jobs::Shell::HangFolder),
        ID_LIVE => {
            let turning_on = !u.settings.borrow().cloud_live;
            if turning_on && unsafe {
                message_box(
                    u.hwnd,
                    w(LIVE_WARNING).as_ptr(),
                    w("클라우드 실시간 반영").as_ptr(),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                )
            } != IDYES
            {
                return;
            }
            let mut s = u.settings.borrow_mut();
            s.cloud_live = !s.cloud_live;
            u.shared.cloud_live.store(s.cloud_live, Ordering::Release);
            save_settings(u, &s);
            drop(s);
            sync_controls(u);
        }
        ID_EXPLORER_TABS => {
            let mut s = u.settings.borrow_mut();
            s.explorer_tabs = !s.explorer_tabs;
            save_settings(u, &s);
            drop(s);
            sync_controls(u);
        }
        ID_RESCAN => {
            let _ = u.rescan.send(None);
        }
        ID_HELP => unsafe {
            message_box(u.hwnd, w(HELP).as_ptr(), w("qfind 도움말").as_ptr(), MB_OK | MB_ICONINFORMATION);
        },
        ID_OPEN => open_selected(u, false),
        ID_OPEN_FOLDER => open_selected(u, true),
        ID_PROPERTIES => show_properties(u),
        ID_COPY_PATH => copy_selected(u, false),
        ID_COPY_NAME => copy_selected(u, true),
        ID_EXIT => exit_window(u),
        _ => {}
    }
}

fn exit_window(u: &Ui) {
    if u.file_operation.get() {
        u.quit_after_operation.set(true);
        notice(u, "파일 작업이 끝나면 qfind를 종료합니다");
    } else {
        unsafe { DestroyWindow(u.hwnd) };
    }
}

fn on_notify(u: &Ui, lparam: LPARAM) -> LRESULT {
    let hdr = unsafe { &*(lparam as *const NMHDR) };
    if matches!(hdr.idFrom, 630 | 631) && hdr.code == DTN_DATETIMECHANGE {
        unsafe { panel::command(u, hdr.idFrom, 0) }
        return 0;
    }
    if hdr.idFrom != ID_LIST {
        return 0;
    }
    match hdr.code {
        LVN_ITEMCHANGED if !u.preview.hwnd.get().is_null() => {
            let nm = unsafe { &*(lparam as *const NMLISTVIEW) };
            if nm.uChanged & LVIF_STATE != 0 && (nm.uNewState ^ nm.uOldState) & LVIS_FOCUSED != 0 {
                preview::changed(u, false);
            }
        }
        LVN_GETEMPTYMARKUP => unsafe {
            let empty = &mut *(lparam as *mut NMLVEMPTYMARKUP);
            let drives = u.drive_status.borrow();
            let note = u.note.borrow();
            let label = if let Some(message) = note.as_deref() {
                message
            } else if drives.iter().any(|d| d.status.starts_with("검색 중단")) {
                "내 컴퓨터 검색 기능이 꺼져 있습니다. 설치를 확인하거나 PC를 다시 시작해 주세요."
            } else if drives.iter().any(|d| d.items == 0 && (d.status == "대기" || d.status.contains("읽는 중"))) {
                "클라우드 목록을 처음 만드는 중입니다(수 분 소요). 끝나면 자동으로 검색됩니다."
            } else {
                return 0;
            };
            empty.dwFlags = EMF_CENTERED;
            let label = w(label);
            let n = label.len().min(empty.szMarkup.len() - 1);
            empty.szMarkup[..n].copy_from_slice(&label[..n]);
            empty.szMarkup[n] = 0;
            return 1;
        },
        LVN_BEGINDRAG => drag::begin(u),
        NM_CUSTOMDRAW if !u.row_font.get().is_null() || highlight::active(u) => unsafe {
            let cd = &*(lparam as *const NMLVCUSTOMDRAW);
            match cd.nmcd.dwDrawStage {
                CDDS_PREPAINT => return CDRF_NOTIFYITEMDRAW as isize,
                CDDS_ITEMPREPAINT => {
                    let mut flags = CDRF_DODEFAULT;
                    if !u.row_font.get().is_null() {
                        SelectObject(cd.nmcd.hdc, u.font.get());
                        flags |= CDRF_NEWFONT;
                    }
                    if highlight::active(u) {
                        flags |= CDRF_NOTIFYSUBITEMDRAW;
                    }
                    return flags as isize;
                }
                stage if stage == (CDDS_ITEMPREPAINT | CDDS_SUBITEM) => {
                    if highlight::draw(u, cd) {
                        return CDRF_SKIPDEFAULT as isize;
                    }
                }
                _ => {}
            }
        },
        LVN_GETDISPINFOW => {
            let info = unsafe { &mut *(lparam as *mut NMLVDISPINFOW) };
            if info.item.mask & LVIF_IMAGE != 0 && info.item.iSubItem == 0 {
                info.item.iImage = file_type(u, info.item.iItem as usize).0;
            }
            if info.item.mask & LVIF_TEXT != 0 && info.item.cchTextMax > 0 {
                let text = cell_text(u, info.item.iItem as usize, info.item.iSubItem);
                let max = info.item.cchTextMax as usize - 1;
                let mut n = 0;
                for (i, c) in text.encode_utf16().take(max).enumerate() {
                    unsafe { *info.item.pszText.add(i) = c };
                    n = i + 1;
                }
                unsafe { *info.item.pszText.add(n) = 0 };
            }
        }
        NM_DBLCLK => {
            let nm = unsafe { &*(lparam as *const NMITEMACTIVATE) };
            // NMITEMACTIVATE.iItem can be -1 for a click outside the label.
            let mut hit: LVHITTESTINFO = unsafe { std::mem::zeroed() };
            hit.pt = nm.ptAction;
            let row = unsafe { SendMessageW(u.list, LVM_SUBITEMHITTEST, 0, &mut hit as *mut _ as isize) };
            if row >= 0 {
                set_selection(u, Some(row as usize));
                open_selected(u, hit.iSubItem == 1);
            }
        }
        NM_RCLICK => context_menu(u),
        LVN_COLUMNCLICK => {
            let nm = unsafe { &*(lparam as *const NMLISTVIEW) };
            if (0..5).contains(&nm.iSubItem) {
                on_command(u, SORT + nm.iSubItem as usize, 0)
            }
        }
        _ => {}
    }
    0
}

/// Keys handled before normal dispatch. Returns true if consumed.
fn handle_key(msg: &MSG) -> bool {
    let Some(u) = ui() else { return false };
    let key = msg.wParam as u16;
    let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) } < 0;
    let in_edit = msg.hwnd == u.edit;
    let in_list = msg.hwnd == u.list;
    unsafe {
        let shift = GetKeyState(VK_SHIFT as i32) < 0;
        let alt = GetKeyState(VK_MENU as i32) < 0;
        if u.rename.borrow().as_ref().is_some_and(|(h, _, _, _)| *h == msg.hwnd) {
            if matches!(key, VK_RETURN | VK_ESCAPE) {
                actions::finish(&u, key == VK_RETURN);
                return true;
            }
            return false;
        }
        if ctrl && alt {
            return false;
        }
        if alt && !shift && key == VK_P {
            if msg.lParam & (1 << 30) == 0 { on_command(&u, preview::TOGGLE, 0); }
            return true;
        }
        if !shift && ((alt && key == VK_D) || (!alt && ((ctrl && key == VK_F) || (!ctrl && key == VK_F3)))) {
            SetFocus(u.edit);
            SendMessageW(u.edit, EM_SETSEL, 0, -1);
            return true;
        }
        if !shift && ctrl && matches!(key, VK_T | VK_W) {
            if msg.lParam & (1 << 30) == 0 {
                on_command(&u, if key == VK_T { TOP } else { CLOSE }, 0)
            }
            return true;
        }
        if in_list && !ctrl && !alt && (key == VK_DELETE || (key == VK_F2 && !shift)) {
            if msg.lParam & (1 << 30) == 0 {
                if key == VK_DELETE {
                    actions::delete(&u, shift)
                } else {
                    actions::begin(&u)
                }
            }
            return true;
        }
        // Alt+Enter arrives as WM_SYSKEYDOWN; consume it so it does not beep.
        if msg.message == WM_SYSKEYDOWN && key == VK_RETURN && (in_list || in_edit) {
            if selected_index(&u).is_some() {
                show_properties(&u);
            }
            return true;
        }
        if msg.message == WM_SYSKEYDOWN && (!in_edit || key != VK_DOWN) {
            return false;
        }
        match key {
            VK_F4 | VK_DOWN if in_edit && (key == VK_F4 || msg.message == WM_SYSKEYDOWN) => {
                history::popup(&u);
                true
            }
            VK_UP | VK_DOWN if in_edit && ctrl => {
                history::step(&u, key == VK_UP);
                true
            }
            VK_ESCAPE => {
                SendMessageW(u.hwnd, WM_CLOSE, 0, 0);
                true
            }
            VK_F5 => {
                on_command(&u, ID_RESCAN, 0);
                true
            }
            VK_RETURN if in_list || (in_edit && ctrl && selected_index(&u).is_some()) => {
                open_selected(&u, ctrl);
                true
            }
            VK_RETURN | VK_DOWN | VK_TAB if in_edit => {
                if !u.hits.borrow().is_empty() {
                    SetFocus(u.list);
                    if selected_index(&u).is_none() {
                        set_selection(&u, Some(0));
                        SendMessageW(u.list, LVM_ENSUREVISIBLE, 0, 0);
                    }
                }
                true
            }
            VK_UP if in_list && selected_index(&u) == Some(0) => {
                SetFocus(u.edit);
                true
            }
            VK_TAB => {
                SetFocus(if in_edit { u.list } else { u.edit });
                true
            }
            k if in_list && ctrl && k == b'C' as u16 => {
                copy_selected(&u, false);
                true
            }
            _ => false,
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if hang::acknowledge(msg) { return 0; }
    let area = match msg {
        WM_GETOBJECT => Some(hang::Area::Accessibility),
        WM_INITMENUPOPUP => Some(hang::Area::Menu),
        WM_DPICHANGED => Some(hang::Area::Dpi),
        WM_TRAY => Some(hang::Area::Tray),
        WM_HOTKEY => Some(hang::Area::Hotkey),
        WM_SHOWWINDOW | WM_CLOSE => Some(hang::Area::Show),
        WM_QUERYENDSESSION => Some(hang::Area::Shutdown),
        _ => None,
    };
    let _mark = hang::message(msg, area);
    let Some(u) = ui() else { return DefWindowProcW(hwnd, msg, wparam, lparam) };
    match msg {
        WM_INITMENUPOPUP => {
            let bar = GetMenu(hwnd);
            let menu = wparam as HMENU;
            if menu == GetSubMenu(GetSubMenu(bar, 1), 5) {
                history::fill(&u, menu)
            }
            if menu == GetSubMenu(bar, 3) {
                CheckMenuItem(menu, STARTUP as u32, if u.startup_enabled.get() { MF_CHECKED } else { MF_UNCHECKED });
                let _ = u.disk.send(jobs::Disk::ReadStartup);
            }
            0
        }
        WM_TIMER if wparam == history::TIMER => {
            history::tick(&u);
            0
        }
        WM_TIMER if wparam == preview::TIMER => {
            preview::tick(&u);
            0
        }
        WM_TIMER if wparam == TIMER_HIDDEN => {
            release_hidden(&u);
            0
        }
        WM_SHOWWINDOW => {
            if wparam == 0 {
                history::cancel(&u);
                preview::pause(&u);
                arm_hidden(&u);
            } else if IsIconic(hwnd) == 0 {
                disarm_hidden(&u);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_WINDOWPOSCHANGING if u.results_state.get() != ResultsState::Retained => {
            let pos = &mut *(lparam as *mut WINDOWPOS);
            if pos.flags & SWP_SHOWWINDOW != 0 {
                pos.flags &= !SWP_SHOWWINDOW;
                show_window(&u);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_WINDOWPOSCHANGED => {
            let pos = &*(lparam as *const WINDOWPOS);
            if pos.flags & SWP_HIDEWINDOW != 0 && IsWindowVisible(hwnd) == 0 {
                history::cancel(&u);
                preview::pause(&u);
                arm_hidden(&u);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_QUERYOPEN if u.results_state.get() != ResultsState::Retained => {
            show_window(&u);
            0
        }
        WM_SYSCOMMAND if wparam & 0xfff0 == SC_RESTORE as usize
            && u.results_state.get() != ResultsState::Retained => {
            show_window(&u);
            0
        }
        WM_SIZE => {
            if wparam == SIZE_MINIMIZED as usize {
                history::cancel(&u);
                preview::pause(&u);
                arm_hidden(&u);
            } else {
                if IsWindowVisible(hwnd) != 0 { disarm_hidden(&u); }
                history::arm(&u)
            }
            layout(&u);
            preview::changed(&u, false);
            0
        }
        WM_DPICHANGED => {
            remember(&u);
            let r = &*(lparam as *const RECT);
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            apply_dpi(&u);
            0
        }
        WM_CTLCOLORSTATIC if GetDlgCtrlID(lparam as HWND) == panel::NOTE as i32 => {
            SetTextColor(wparam as HDC, GetSysColor(COLOR_GRAYTEXT));
            SetBkColor(wparam as HDC, GetSysColor(COLOR_WINDOW));
            GetSysColorBrush(COLOR_WINDOW) as isize
        }
        WM_COMMAND => {
            on_command(&u, wparam & 0xffff, ((wparam >> 16) & 0xffff) as u32);
            0
        }
        WM_NOTIFY => on_notify(&u, lparam),
        WM_TIMER if wparam == TIMER_REFRESH => {
            KillTimer(hwnd, TIMER_REFRESH);
            if u.rename.borrow().is_none()
                && !u.body.get()
                && !defer_for_selection(&u)
                && content::split_query(&edit_text(&u)).1.is_empty()
            {
                run_search(&u, false);
            }
            0
        }
        WM_TIMER if wparam == TIMER_RETRY => {
            KillTimer(hwnd, TIMER_RETRY);
            let retry = u.retry.replace(0);
            if retry & RETRY_STATUS != 0 { update_status(&u); }
            if retry & RETRY_RESULTS != 0 { on_results(&u); }
            if retry & RETRY_PAINT != 0 { InvalidateRect(u.list, null(), 0); }
            0
        }
        WM_TIMER if wparam == TIMER_NOTICE => {
            KillTimer(hwnd, TIMER_NOTICE);
            u.notice.set(None);
            update_status(&u);
            0
        }
        jobs::WM_JOBS => {
            on_jobs(&u);
            0
        }
        m if m == WM_INDEX_CHANGED => {
            InvalidateRect(u.list, null(), 0);
            on_index_changed(&u);
            preview::changed(&u, true);
            update_status(&u);
            0
        }
        m if m == WM_RESULTS => {
            on_results(&u);
            0
        }
        m if m == WM_STATUS => {
            if u.hits.borrow().is_empty() {
                InvalidateRect(u.list, null(), 1);
            }
            update_status(&u);
            0
        }
        m if m == WM_SHOW_ME => {
            show_window(&u);
            0
        }
        m if m == WM_TRAY => {
            match lparam as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_window(&u),
                WM_RBUTTONUP => {
                    let m = CreatePopupMenu();
                    AppendMenuW(m, MF_STRING, 1, w("열기").as_ptr());
                    AppendMenuW(m, MF_STRING, 2, w("끝내기").as_ptr());
                    let mut pt: POINT = std::mem::zeroed();
                    GetCursorPos(&mut pt);
                    SetForegroundWindow(hwnd);
                    let cmd = popup_menu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, hwnd);
                    DestroyMenu(m);
                    match cmd {
                        1 => show_window(&u),
                        2 => exit_window(&u),
                        _ => {}
                    }
                }
                _ => {}
            }
            0
        }
        WM_HOTKEY => {
            if IsWindowVisible(hwnd) != 0 && GetForegroundWindow() == hwnd {
                SendMessageW(hwnd, WM_CLOSE, 0, 0);
            } else {
                show_window(&u);
            }
            0
        }
        WM_EXITSIZEMOVE => {
            remember(&u);
            save_settings(&u, &u.settings.borrow());
            0
        }
        WM_QUERYENDSESSION => {
            // Queue this before WM_ENDSESSION, after which logoff may terminate us.
            remember(&u);
            save_settings(&u, &u.settings.borrow());
            1
        }
        WM_CLOSE => {
            remember(&u);
            save_settings(&u, &u.settings.borrow());
            // Closing the window keeps qfind in the tray (index stays warm).
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_DESTROY => {
            hang::attach(null_mut());
            u.shared.hwnd.store(0, Ordering::Release);
            preview::pause(&u);
            remember(&u);
            save_settings(&u, &u.settings.borrow());
            let _ = u.desktop.send(jobs::Desktop::Tray(hwnd as usize, false));
            UnregisterHotKey(hwnd, HOTKEY_SHOW);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn popup_menu(menu: HMENU, flags: u32, x: i32, y: i32, hwnd: HWND) -> BOOL {
    let _mark = hang::enter(hang::Area::Menu);
    TrackPopupMenu(menu, flags, x, y, 0, hwnd, null())
}

unsafe fn message_box(hwnd: HWND, text: *const u16, title: *const u16, flags: u32) -> i32 {
    let _mark = hang::enter(hang::Area::Dialog);
    MessageBoxW(hwnd, text, title, flags)
}

unsafe fn watch_edit(hwnd: HWND) {
    SetWindowSubclass(hwnd, Some(edit_proc), 1, 0);
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _: usize, _: usize) -> LRESULT {
    let area = if msg == WM_GETOBJECT { hang::Area::Accessibility } else { hang::Area::Edit };
    let _mark = hang::message(msg, Some(area));
    if msg == WM_NCDESTROY { RemoveWindowSubclass(hwnd, Some(edit_proc), 1); }
    DefSubclassProc(hwnd, msg, wp, lp)
}
