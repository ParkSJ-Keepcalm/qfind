//! qfind: the search window.
//!
//! Threads: UI (this file), search (searcher.rs), service follower
//! (sync.rs), cloud scanner supervisor (cloud.rs). Drawing uses only the
//! index and synthetic file types. Explicit shell actions may access files.

#![windows_subsystem = "windows"]

mod actions;
mod cloud;
mod content;
mod drag;
mod highlight;
mod history;
mod opens;
mod panel;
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
const ID_RESCAN: usize = 310;
const ID_EXIT: usize = 320;
const ID_HELP: usize = 330;
const ID_OPEN: usize = 340;
const ID_OPEN_FOLDER: usize = 341;
const ID_COPY_PATH: usize = 342;
const ID_COPY_NAME: usize = 343;
const ID_PROPERTIES: usize = 344;
const TIMER_REFRESH: usize = 1;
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
    hits: RefCell<Vec<Hit>>,
    /// Id of the newest request; results with another id are dropped.
    req_id: Cell<u64>,
    filters: Vec<HWND>,
    panel: Vec<panel::Control>,
    body: Cell<bool>,
    rename: RefCell<Option<(HWND, Hit, String)>>,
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
    rescan: mpsc::Sender<()>,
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
    let shared = Arc::new(Shared::new(states.clone()));
    let searcher = Searcher::start(shared.clone());
    shared.cloud_live.store(settings.cloud_live, Ordering::Release);
    let (rescan_tx, rescan_rx) = mpsc::channel();

    let ole = unsafe { windows_sys::Win32::System::Ole::OleInitialize(null()) >= 0 };
    let hwnd = create_window(ole, &states, shared.clone(), searcher, settings.clone(), rescan_tx);
    if hwnd.is_null() {
        if ole {
            unsafe { windows_sys::Win32::System::Ole::OleUninitialize() }
        }
        return;
    }
    shared.hwnd.store(hwnd as isize, Ordering::Release);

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
        ShowWindow(hwnd, if background { SW_HIDE } else { SW_SHOW });
        if let Some(u) = ui() {
            SetFocus(u.edit);
            history::arm(&u);
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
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
                windows_sys::Win32::System::Ole::OleUninitialize();
            }
            DeleteObject(u.font.get());
            if !u.row_font.get().is_null() {
                DeleteObject(u.row_font.get());
            }
        }
    }
}

fn create_window(
    ole: bool,
    drives: &[DriveState],
    shared: Arc<Shared>,
    searcher: Arc<Searcher>,
    settings: Settings,
    rescan: mpsc::Sender<()>,
) -> HWND {
    unsafe {
        let inst = GetModuleHandleW(null());
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES | ICC_DATE_CLASSES,
        };
        InitCommonControlsEx(&icc);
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
            WS_OVERLAPPEDWINDOW,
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
        let cue = w("파일·폴더 이름 또는 초성 검색 (예: 가정통신문, ㄱㅈㅌㅅ)");
        SendMessageW(edit, EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
        let list = child(
            "SysListView32",
            "",
            WS_TABSTOP | LVS_SHAREIMAGELISTS | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS,
            ID_LIST,
        );
        SetWindowTheme(list, w("Explorer").as_ptr(), null());
        SendMessageW(
            list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            0,
            (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP) as isize,
        );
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
            history: RefCell::new(history::History::load(settings.history)),
            displayed: RefCell::default(),
            terms: RefCell::default(),
            settings: RefCell::new(settings),
            hits: RefCell::new(Vec::new()),
            req_id: Cell::new(0),
            filters,
            panel,
            body: Cell::new(false),
            rename: RefCell::default(),
            all,
            types: RefCell::new(Types::new()),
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
        add_tray(hwnd);
        // Ctrl+Alt+F brings the window up from anywhere.
        u.hotkey_failed.set(RegisterHotKey(hwnd, HOTKEY_SHOW, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, b'F' as u32) == 0);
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
        for h in [u.edit, u.list, u.status, u.all]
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
        if u.icons_attached.get() {
            attach_icons(u)
        }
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
        let width = rc.right - 2 * m;
        MoveWindow(u.edit, m, m, width, eh, 1);
        let mut x = m;
        let y = m + eh + scale(u, 6);
        for (_, b) in &u.chips {
            MoveWindow(*b, x, y, cw, ch, 1);
            x += cw + scale(u, 4);
        }
        MoveWindow(u.all, x, y, scale(u, 48), ch, 1);
        let ly = y + ch + scale(u, 6);
        let panel = u.settings.borrow().panel;
        let pw = if panel { scale(u, font_px(u) * 22 + 48) } else { 0 };
        let height = (rc.bottom - sh - ly).max(0);
        MoveWindow(u.list, 0, ly, (rc.right - pw).max(0), height, 1);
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
    if u.rename.borrow().is_some() {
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
    let Some(r) = u.searcher.done.lock().unwrap().take() else { return };
    if r.id != u.req_id.get() {
        return; // an older request finished just before its cancel
    }
    if u.rename.borrow().is_some() {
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
    if count > 0 && !u.icons_attached.get() {
        attach_icons(u)
    }
    *u.hits.borrow_mut() = r.hits;
    unsafe {
        if fresh {
            SendMessageW(u.list, LVM_SETITEMCOUNT, count, 0);
            set_selection(u, None);
            if count > 0 {
                SendMessageW(u.list, LVM_ENSUREVISIBLE, 0, 0);
            }
        } else {
            SendMessageW(u.list, LVM_SETITEMCOUNT, count, (LVSICF_NOSCROLL | LVSICF_NOINVALIDATEALL) as isize);
            let pos = selected.and_then(|h| u.hits.borrow().iter().position(|x| *x == h));
            set_selection(u, pos);
            InvalidateRect(u.list, null(), 0);
        }
    }
    update_status(u);
    if fresh {
        history::results(u)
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
    selected_index(u).and_then(|i| u.hits.borrow().get(i).copied())
}

fn set_selection(u: &Ui, pos: Option<usize>) {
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
}

fn update_status(u: &Ui) {
    let n = u.hits.borrow().len();
    let mut text = format!("{}개   {:.0}ms", group(n as u64), u.last_millis.get());
    if let Some(note) = u.note.borrow().as_ref() {
        text.push_str("   ");
        text.push_str(note)
    }
    let mut states = String::new();
    if u.hotkey_failed.get() {
        states.push_str("Ctrl+Alt+F 등록 실패 (단축키 충돌 확인)   ")
    }
    let drives = u.shared.drives.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for d in drives {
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

/// Text for one cell; empty if the hit no longer exists (segment replaced
/// since the search ran; a refresh is on its way).
fn cell_text(u: &Ui, row: usize, col: i32) -> String {
    if col == 2 {
        return file_type(u, row).1;
    }
    let Some(h) = u.hits.borrow().get(row).copied() else { return String::new() };
    let index = u.shared.index.read().unwrap_or_else(|e| e.into_inner());
    let Some(seg) = index.seg(h.drive()) else { return String::new() };
    let idx = h.idx();
    if (idx as usize) >= seg.len() || !seg.is_live(idx) {
        return String::new();
    }
    match col {
        0 => seg.display_name(idx).to_string(),
        1 => seg.display_parent_path(idx).unwrap_or_default(),
        3 if !seg.is_dir(idx) => fmt_size(seg.size(idx)),
        4 => fmt_time(seg.mtime(idx)),
        _ => String::new(),
    }
}

fn full_path(u: &Ui, h: Hit) -> Option<String> {
    let index = u.shared.index.read().unwrap_or_else(|e| e.into_inner());
    let seg = index.seg(h.drive())?;
    ((h.idx() as usize) < seg.len() && seg.is_live(h.idx())).then(|| seg.display_path(h.idx()))?
}

fn open_selected(u: &Ui, folder: bool) {
    let Some(h) = selected_hit(u) else { return };
    let Some(path) = full_path(u, h) else { return };
    history::record(u);
    unsafe {
        if folder {
            let args = w(&format!("/select,\"{path}\""));
            ShellExecuteW(u.hwnd, w("open").as_ptr(), w("explorer.exe").as_ptr(), args.as_ptr(), null(), SW_SHOWNORMAL);
        } else {
            if ShellExecuteW(u.hwnd, w("open").as_ptr(), w(&path).as_ptr(), null(), null(), SW_SHOWNORMAL) as usize > 32
            {
                u.searcher.opens.lock().unwrap().record(path);
            }
        }
    }
}

/// Explorer's Properties dialog for the selected item (Alt+Enter).
/// The dialog is modeless and owned by the shell, so this returns at once.
fn show_properties(u: &Ui) {
    let Some(h) = selected_hit(u) else { return };
    let Some(path) = full_path(u, h) else { return };
    let file = w(&path);
    let verb = w("properties");
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST;
        info.hwnd = u.hwnd;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info);
    }
}

fn copy_text(u: &Ui, text: &str) {
    let data: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(u.hwnd) == 0 {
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
            }
        }
        CloseClipboard();
    }
}

fn copy_selected(u: &Ui, name_only: bool) {
    let Some(h) = selected_hit(u) else { return };
    let Some(path) = full_path(u, h) else { return };
    let text = if name_only { path.rsplit('\\').next().unwrap_or(&path).to_string() } else { path };
    copy_text(u, &text);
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
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, u.hwnd, null());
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

fn show_window(u: &Ui) {
    unsafe {
        ShowWindow(u.hwnd, SW_SHOW);
        if IsIconic(u.hwnd) != 0 {
            ShowWindow(u.hwnd, SW_RESTORE);
        }
        history::arm(u);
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
검색칸 선택 F3 / Ctrl+F / Alt+D · Enter로 목록 이동 · 더블클릭 또는 Enter로 열기
경로 더블클릭 Ctrl+Enter · 우클릭 → 속성 Alt+Enter / 경로 복사 Ctrl+C 또는 Ctrl+Shift+C
목록에서 끌어 놓기 · 우클릭 → 이름 바꾸기 F2 / 삭제 Delete (휴지통) · Shift+Delete 영구 삭제
창 닫기 Esc / Ctrl+W · 어디서나 Ctrl+Alt+F · 도구 → 클라우드 실시간 반영 / 다시 읽기 F5"#;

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
            if MessageBoxW(
                u.hwnd,
                w("자주 연 파일 기록도 지울까요?").as_ptr(),
                w("검색 기록 지우기").as_ptr(),
                MB_YESNO | MB_ICONQUESTION,
            ) == IDYES
            {
                if !u.searcher.opens.lock().unwrap().clear() {
                    MessageBoxW(
                        u.hwnd,
                        w("열기 기록을 지울 수 없습니다.").as_ptr(),
                        w("qfind").as_ptr(),
                        MB_ICONWARNING,
                    );
                }
                run_search(u, false)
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
            s.save();
            drop(s);
            if id == TOP {
                unsafe { always_on_top(u, top) }
            } else {
                run_search(u, true)
            }
            sync_controls(u);
        }
        actions::RENAME => actions::begin(u),
        actions::DELETE => actions::delete(u, false),
        actions::EDITOR if code == EN_KILLFOCUS => actions::finish(u, false),
        600..=670 => unsafe { panel::command(u, id, code) },
        STARTUP => {
            if !startup::set(!startup::enabled()) {
                unsafe {
                    MessageBoxW(
                        u.hwnd,
                        w("자동 실행 설정을 변경할 수 없습니다.").as_ptr(),
                        w("qfind").as_ptr(),
                        MB_ICONWARNING,
                    );
                }
            }
        }
        HISTORY | HIGHLIGHT => {
            {
                let mut s = u.settings.borrow_mut();
                if id == HISTORY {
                    s.history = !s.history
                } else {
                    s.highlight = !s.highlight
                }
                s.save();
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
                s.save();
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
            MessageBoxW(
                u.hwnd,
                w(concat!("qfind ", env!("CARGO_PKG_VERSION"), "\n파일·폴더 검색")).as_ptr(),
                w("qfind 정보").as_ptr(),
                MB_ICONINFORMATION,
            );
        },
        CONFIG => unsafe {
            let dir = settings::app_dir();
            let _ = std::fs::create_dir_all(&dir);
            ShellExecuteW(
                u.hwnd,
                w("open").as_ptr(),
                w(&dir.to_string_lossy()).as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
        },
        ID_LIVE => {
            let mut s = u.settings.borrow_mut();
            s.cloud_live = !s.cloud_live;
            u.shared.cloud_live.store(s.cloud_live, Ordering::Release);
            s.save();
            drop(s);
            sync_controls(u);
        }
        ID_RESCAN => {
            let _ = u.rescan.send(());
        }
        ID_HELP => unsafe {
            MessageBoxW(u.hwnd, w(HELP).as_ptr(), w("qfind 도움말").as_ptr(), MB_OK | MB_ICONINFORMATION);
        },
        ID_OPEN => open_selected(u, false),
        ID_OPEN_FOLDER => open_selected(u, true),
        ID_PROPERTIES => show_properties(u),
        ID_COPY_PATH => copy_selected(u, false),
        ID_COPY_NAME => copy_selected(u, true),
        ID_EXIT => unsafe {
            DestroyWindow(u.hwnd);
        },
        _ => {}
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
        LVN_GETEMPTYMARKUP => unsafe {
            let empty = &mut *(lparam as *mut NMLVEMPTYMARKUP);
            let drives = u.shared.drives.lock().unwrap_or_else(|e| e.into_inner());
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
        if u.rename.borrow().as_ref().is_some_and(|(h, _, _)| *h == msg.hwnd) {
            if matches!(key, VK_RETURN | VK_ESCAPE) {
                actions::finish(&u, key == VK_RETURN);
                return true;
            }
            return false;
        }
        if ctrl && alt {
            return false;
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
    let Some(u) = ui() else { return DefWindowProcW(hwnd, msg, wparam, lparam) };
    match msg {
        WM_INITMENUPOPUP => {
            let bar = GetMenu(hwnd);
            let menu = wparam as HMENU;
            if menu == GetSubMenu(GetSubMenu(bar, 1), 5) {
                history::fill(&u, menu)
            }
            if menu == GetSubMenu(bar, 3) {
                CheckMenuItem(menu, STARTUP as u32, if startup::enabled() { MF_CHECKED } else { MF_UNCHECKED });
            }
            0
        }
        WM_TIMER if wparam == history::TIMER => {
            history::tick(&u);
            0
        }
        WM_SHOWWINDOW => {
            if wparam == 0 {
                history::cancel(&u)
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SIZE => {
            if wparam == SIZE_MINIMIZED as usize {
                history::cancel(&u)
            } else {
                history::arm(&u)
            }
            layout(&u);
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
        m if m == WM_INDEX_CHANGED => {
            on_index_changed(&u);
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
                    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, null());
                    DestroyMenu(m);
                    match cmd {
                        1 => show_window(&u),
                        2 => {
                            DestroyWindow(hwnd);
                        }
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
        WM_EXITSIZEMOVE | WM_ENDSESSION => {
            remember(&u);
            u.settings.borrow().save();
            0
        }
        WM_CLOSE => {
            remember(&u);
            u.settings.borrow().save();
            // Closing the window keeps qfind in the tray (index stays warm).
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_DESTROY => {
            remember(&u);
            u.settings.borrow().save();
            remove_tray(hwnd);
            UnregisterHotKey(hwnd, HOTKEY_SHOW);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
