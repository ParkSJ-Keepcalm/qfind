use super::*;
use crate::preview_file::{Body, Kind};
use std::sync::atomic::AtomicBool;

const CLASS: &str = "qfind.preview";
pub const TOGGLE: usize = 461;
pub const TIMER: usize = 5;
const DEBOUNCE: u64 = 150;

#[derive(PartialEq, Eq)]
struct Item {
    name: String,
    path: Option<String>,
    dir: bool,
    size: u64,
    time: u32,
    ext: String,
}

enum Display {
    Empty,
    Card(Option<&'static str>),
    Body(Body),
}

pub struct Pane {
    pub hwnd: Cell<HWND>,
    pub updating_list: Cell<bool>,
    local_drives: u32,
    target: Cell<Option<(Hit, u64)>>,
    index_version: Cell<u64>,
    due: Cell<Option<Instant>>,
    id: Cell<u64>,
    running: RefCell<Option<Arc<AtomicBool>>>,
    waiting: Cell<Option<Kind>>,
    item: RefCell<Option<Item>>,
    display: RefCell<Display>,
    scroll: Cell<i32>,
}

impl Pane {
    pub fn new(local_drives: u32) -> Self {
        Self {
            hwnd: Cell::new(null_mut()),
            updating_list: Cell::new(false),
            local_drives,
            target: Cell::new(None),
            index_version: Cell::new(0),
            due: Cell::new(None),
            id: Cell::new(0),
            running: RefCell::new(None),
            waiting: Cell::new(None),
            item: RefCell::new(None),
            display: RefCell::new(Display::Empty),
            scroll: Cell::new(0),
        }
    }

    pub unsafe fn window(&self, parent: HWND) -> HWND {
        if self.hwnd.get().is_null() {
            let inst = GetModuleHandleW(null());
            let class = w(CLASS);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst,
                lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            self.hwnd.set(CreateWindowExW(
                WS_EX_CLIENTEDGE,
                class.as_ptr(),
                w("미리보기 창").as_ptr(),
                WS_CHILD | WS_VSCROLL,
                0,
                0,
                0,
                0,
                parent,
                null_mut(),
                inst,
                null(),
            ));
            if !self.hwnd.get().is_null() {
                ShowScrollBar(self.hwnd.get(), SB_VERT, 0);
            }
        }
        self.hwnd.get()
    }

    fn active(&self, u: &Ui) -> bool {
        !self.hwnd.get().is_null() && unsafe { IsWindowVisible(u.hwnd) != 0 && IsIconic(u.hwnd) == 0 }
    }

    fn invalidate_request(&self) {
        self.id.set(self.id.get().wrapping_add(1));
        if let Some(cancel) = self.running.borrow().as_ref() {
            cancel.store(true, Ordering::Release);
        }
        self.waiting.set(None);
    }

    fn show(&self, display: Display) {
        let scrollable = matches!(display, Display::Card(_) | Display::Body(Body::Text(_)));
        *self.display.borrow_mut() = display;
        self.scroll.set(0);
        unsafe {
            let hwnd = self.hwnd.get();
            if !hwnd.is_null() {
                ShowScrollBar(hwnd, SB_VERT, scrollable as i32);
                InvalidateRect(hwnd, null(), 0);
            }
        }
    }

    fn reset(&self, u: &Ui) {
        unsafe {
            KillTimer(u.hwnd, TIMER);
        }
        self.due.set(None);
        self.invalidate_request();
        self.item.borrow_mut().take();
        if !matches!(*self.display.borrow(), Display::Empty) || self.target.get().is_none() {
            self.show(Display::Empty);
        }
    }
}

pub fn pause(u: &Ui) {
    if !u.preview.hwnd.get().is_null() {
        u.preview.target.set(None);
        u.preview.reset(u);
    }
}

pub unsafe fn close(u: &Ui) {
    pause(u);
    let hwnd = u.preview.hwnd.replace(null_mut());
    if !hwnd.is_null() {
        if GetFocus() == hwnd {
            SetFocus(u.edit);
        }
        DestroyWindow(hwnd);
    }
}

fn arm(u: &Ui, ms: u64) {
    u.preview.due.set(Some(Instant::now() + Duration::from_millis(ms)));
    unsafe {
        SetTimer(u.hwnd, TIMER, ms as u32, None);
    }
}

pub fn changed(u: &Ui, refresh: bool) {
    let p = &u.preview;
    if !p.active(u) || p.updating_list.get() {
        return;
    }
    let row = unsafe { SendMessageW(u.list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize) };
    let target = (row >= 0)
        .then(|| u.hits.borrow().get(row as usize))
        .flatten()
        .map(|hit| (hit, u.generations.get()[hit.drive() as usize]));
    if p.target.replace(target) != target {
        p.reset(u);
        if target.is_some() {
            unsafe {
                InvalidateRect(p.hwnd.get(), null(), 0);
            }
            arm(u, DEBOUNCE);
        }
    } else if refresh
        && target.is_some()
        && p.due.get().is_none()
        && p.index_version.get() != u.shared.version.load(Ordering::Acquire)
    {
        arm(u, DEBOUNCE);
    }
}

pub fn tick(u: &Ui) {
    let p = &u.preview;
    let Some(due) = p.due.get() else { return };
    if let Some(left) = due.checked_duration_since(Instant::now()) {
        unsafe {
            SetTimer(u.hwnd, TIMER, (left.as_millis() + 1) as u32, None);
        }
        return;
    }
    unsafe {
        KillTimer(u.hwnd, TIMER);
    }
    p.due.set(None);
    let Some((hit, generation)) = p.target.get().filter(|_| p.active(u)) else {
        return;
    };
    let version = u.shared.version.load(Ordering::Acquire);
    let item = u.shared.try_index(|index| {
        let seg = model::live_segment(index, hit, generation)?;
        let i = hit.idx();
        let name = seg.display_name(i);
        let dir = seg.is_dir(i);
        let ext = if dir {
            String::new()
        } else {
            name.rsplit_once('.')
                .map_or(String::new(), |(_, e)| e.to_ascii_lowercase())
        };
        Some(Item {
            name,
            path: seg.display_path(i),
            dir,
            size: seg.size(i),
            time: seg.mtime(i),
            ext,
        })
    });
    let Ok(item) = item else {
        arm(u, 50);
        return;
    };
    p.index_version.set(version);
    if *p.item.borrow() == item {
        return;
    }
    p.invalidate_request();
    let Some(item) = item else {
        p.item.borrow_mut().take();
        p.show(Display::Empty);
        return;
    };
    let reason = preview_file::drive_reason(p.local_drives & (1 << hit.drive()) == 0);
    let kind = preview_file::classify(&item.ext);
    if reason.is_none() && kind != Kind::Other && item.path.is_some() {
        p.waiting.set(Some(kind));
    }
    *p.item.borrow_mut() = Some(item);
    p.show(Display::Card(reason));
    start(u);
}

fn start(u: &Ui) {
    let p = &u.preview;
    if p.running.borrow().is_some() || !p.active(u) {
        return;
    }
    let Some(kind) = p.waiting.take() else { return };
    let Some((hit, _)) = p.target.get() else { return };
    let path = p.item.borrow().as_ref().and_then(|item| item.path.clone()).unwrap();
    let mut area: RECT = unsafe { std::mem::zeroed() };
    unsafe {
        GetClientRect(p.hwnd.get(), &mut area);
    }
    let pad = scale(u, 12) * 2;
    let bounds = ((area.right - pad).max(1) as u32, (area.bottom - pad).max(1) as u32);
    let id = p.id.get();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let replies = u.replies.clone();
    // A single in-flight reply bounds the queue even if the UI has not received WM_JOBS yet.
    let worker = std::thread::Builder::new().name("preview".into()).spawn(move || {
        let result = if flag.load(Ordering::Acquire) {
            Err("")
        } else {
            preview_file::read(&path, hit.drive(), kind, bounds, || flag.load(Ordering::Acquire))
        };
        replies.post(jobs::Reply::Preview(
            id,
            if flag.load(Ordering::Acquire) { Err("") } else { result },
        ));
    });
    if worker.is_ok() {
        *p.running.borrow_mut() = Some(cancelled);
    } else {
        p.show(Display::Card(Some("미리보기를 시작할 수 없습니다")));
    }
}

fn accepts(current: u64, reply: u64) -> bool {
    current == reply
}

pub fn ready(u: &Ui, id: u64, result: Result<Body, &'static str>) {
    let p = &u.preview;
    p.running.borrow_mut().take();
    if p.active(u) && accepts(p.id.get(), id) {
        p.show(match result {
            Ok(body) => Display::Body(body),
            Err(reason) => Display::Card(Some(reason)),
        });
    } else {
        drop(result);
    }
    start(u);
}

fn info(item: &Item, reason: Option<&str>) -> String {
    let path = item.path.as_deref().unwrap_or("—");
    let size = if item.dir {
        "—".into()
    } else if item.size < 1024 {
        format!("{} B", item.size)
    } else {
        fmt_size(item.size)
    };
    let date = if item.time == 0 {
        "—".into()
    } else {
        fmt_time(item.time)
    };
    let kind = if item.dir {
        "폴더".into()
    } else if item.ext.is_empty() {
        "파일".into()
    } else {
        format!("{} 파일", item.ext.to_ascii_uppercase())
    };
    let mut text = format!(
        "이름\n{}\n\n경로\n{path}\n\n크기  {size}\n수정 날짜  {date}\n종류  {kind}",
        item.name
    );
    if let Some(reason) = reason {
        text.push_str("\n\n");
        text.push_str(reason);
    }
    text
}

fn scroll_info(mask: u32) -> SCROLLINFO {
    SCROLLINFO {
        cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
        fMask: mask,
        ..unsafe { std::mem::zeroed() }
    }
}

unsafe fn paint(u: &Ui, hwnd: HWND) {
    let p = &u.preview;
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut r: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut r);
    FillRect(dc, &ps.rcPaint, GetSysColorBrush(COLOR_WINDOW));
    let pad = scale(u, 12);
    if r.right > 2 * pad && r.bottom > 2 * pad {
        r.left += pad;
        r.top += pad;
        r.right -= pad;
        r.bottom -= pad;
        let display = p.display.borrow();
        let item = p.item.borrow();
        match &*display {
            Display::Body(Body::Image(bitmap)) => draw_image(dc, r, bitmap),
            other => {
                let card;
                let text = match other {
                    Display::Body(Body::Text(text)) => {
                        if text.is_empty() {
                            "빈 파일입니다"
                        } else {
                            text
                        }
                    }
                    Display::Card(reason) => {
                        card = info(item.as_ref().unwrap(), *reason);
                        &card
                    }
                    _ if p.target.get().is_some() => "미리보기를 준비하는 중입니다",
                    _ => "목록에서 파일이나 폴더를 선택하세요",
                };
                let text: Vec<_> = text
                    .encode_utf16()
                    .map(|unit| if unit == 0 { 0xfffd } else { unit })
                    .collect();
                let old_font = SelectObject(dc, u.font.get());
                SetTextColor(dc, GetSysColor(COLOR_WINDOWTEXT));
                SetBkMode(dc, TRANSPARENT as i32);
                let flags = DT_NOPREFIX | DT_WORDBREAK | DT_EDITCONTROL | DT_EXPANDTABS;
                let mut measure = r;
                let height = DrawTextW(dc, text.as_ptr(), text.len() as i32, &mut measure, flags | DT_CALCRECT);
                let page = (r.bottom - r.top).max(1);
                let pos = p.scroll.get().clamp(0, (height - page).max(0));
                p.scroll.set(pos);
                if !matches!(other, Display::Empty) {
                    let mut si = scroll_info(SIF_RANGE | SIF_PAGE | SIF_POS | SIF_DISABLENOSCROLL);
                    si.nMax = (height - 1).max(0);
                    si.nPage = page as u32;
                    si.nPos = pos;
                    SetScrollInfo(hwnd, SB_VERT, &si, 1);
                }
                IntersectClipRect(dc, r.left, r.top, r.right, r.bottom);
                r.top -= pos;
                r.bottom = r.top + height;
                DrawTextW(dc, text.as_ptr(), text.len() as i32, &mut r, flags);
                SelectObject(dc, old_font);
            }
        }
    }
    EndPaint(hwnd, &ps);
}

unsafe fn draw_image(dc: HDC, r: RECT, b: &preview_image::Bitmap) {
    let (width, height) =
        preview_image::fit(b.source_size, ((r.right - r.left) as u32, (r.bottom - r.top) as u32));
    let (width, height) = (width as i32, height as i32);
    let mut info: BITMAPINFO = std::mem::zeroed();
    info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = b.width as i32;
    info.bmiHeader.biHeight = -(b.height as i32);
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    SetStretchBltMode(dc, HALFTONE);
    StretchDIBits(
        dc,
        (r.left + r.right - width) / 2,
        (r.top + r.bottom - height) / 2,
        width,
        height,
        0,
        0,
        b.width as i32,
        b.height as i32,
        b.pixels.as_ptr().cast(),
        &info,
        DIB_RGB_COLORS,
        SRCCOPY,
    );
}

unsafe fn scroll(u: &Ui, hwnd: HWND, code: i32, wheel: i32) {
    let mut si = scroll_info(SIF_ALL);
    if GetScrollInfo(hwnd, SB_VERT, &mut si) == 0 {
        return;
    }
    let step = scale(u, font_px(u) + 4);
    let pos = u.preview.scroll.get();
    let next = match code {
        SB_LINEUP => pos - step,
        SB_LINEDOWN => pos + step,
        SB_PAGEUP => pos - si.nPage as i32,
        SB_PAGEDOWN => pos + si.nPage as i32,
        SB_TOP => 0,
        SB_BOTTOM => si.nMax,
        SB_THUMBPOSITION | SB_THUMBTRACK => si.nTrackPos,
        _ => pos + wheel * step / WHEEL_DELTA as i32,
    }
    .clamp(0, (si.nMax + 1 - si.nPage as i32).max(0));
    if pos != next {
        u.preview.scroll.set(next);
        InvalidateRect(hwnd, null(), 0);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let area = (msg == WM_GETOBJECT).then_some(hang::Area::Accessibility);
    let _mark = hang::message(msg, area);
    let Some(u) = ui() else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    match msg {
        WM_PAINT => paint(&u, hwnd),
        WM_ERASEBKGND => return 1,
        WM_SIZE => {
            InvalidateRect(hwnd, null(), 0);
        }
        WM_LBUTTONDOWN => {
            SetFocus(hwnd);
        }
        WM_VSCROLL => scroll(&u, hwnd, wp as i32 & 0xffff, 0),
        WM_MOUSEWHEEL => scroll(&u, hwnd, -1, -3 * (wp as i32 >> 16)),
        WM_KEYDOWN => {
            let code = match wp as u16 {
                VK_UP => SB_LINEUP,
                VK_DOWN => SB_LINEDOWN,
                VK_PRIOR => SB_PAGEUP,
                VK_NEXT => SB_PAGEDOWN,
                VK_HOME => SB_TOP,
                VK_END => SB_BOTTOM,
                _ => return DefWindowProcW(hwnd, msg, wp, lp),
            };
            scroll(&u, hwnd, code, 0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

#[test]
fn ignores_superseded_replies() {
    let pane = Pane::new(0);
    let old = pane.id.get();
    pane.invalidate_request();
    assert!(!accepts(pane.id.get(), old));
    assert!(accepts(pane.id.get(), old + 1));
}
