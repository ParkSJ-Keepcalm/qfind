use super::*;
use std::fs;

pub const TIMER: usize = 2;
const LIMIT: usize = 50;
#[derive(Default)]
pub struct History {
    items: Vec<String>,
    menu: Vec<String>,
    browse: Vec<String>,
    pos: usize,
    since: Option<Instant>,
    pending: bool,
}
fn path() -> std::path::PathBuf {
    settings::app_dir().join("history.txt")
}
impl History {
    pub fn load(enabled: bool) -> Self {
        let mut h = Self::default();
        if enabled {
            for line in fs::read_to_string(path()).unwrap_or_default().lines() {
                if valid(line) && !h.items.iter().any(|s| s == line) {
                    h.items.push(line.into())
                }
                if h.items.len() == LIMIT {
                    break;
                }
            }
        }
        h
    }
    fn insert(&mut self, q: String) -> bool {
        if !valid(&q) || self.items.first() == Some(&q) {
            return false;
        }
        self.items.retain(|s| s != &q);
        self.items.insert(0, q);
        self.items.truncate(LIMIT);
        true
    }
}
fn valid(q: &str) -> bool {
    !q.trim().is_empty() && !q.contains(['\r', '\n', '\0'])
}
pub fn cancel(u: &Ui) {
    unsafe {
        KillTimer(u.hwnd, TIMER);
    }
    u.history.borrow_mut().since = None;
}
pub fn changed(u: &Ui) {
    cancel(u);
    u.history.borrow_mut().browse.clear();
}
pub fn results(u: &Ui) {
    u.history.borrow_mut().pending = true;
    arm(u);
}
pub fn arm(u: &Ui) {
    unsafe {
        if !u.history.borrow().pending
            || !u.settings.borrow().history
            || NEW_QUERY_PENDING.with(Cell::get)
            || IsWindowVisible(u.hwnd) == 0
            || IsIconic(u.hwnd) != 0
            || u.displayed.borrow().trim().is_empty()
        {
            return;
        }
        let mut h = u.history.borrow_mut();
        if h.since.is_none() {
            h.since = Some(Instant::now());
            SetTimer(u.hwnd, TIMER, 3000, None);
        }
    }
}
pub fn tick(u: &Ui) {
    if u.history.borrow().since.is_some_and(|t| t.elapsed() >= Duration::from_secs(3)) {
        record(u);
    }
}
pub fn record(u: &Ui) {
    cancel(u);
    if !u.settings.borrow().history {
        return;
    }
    let query = u.displayed.borrow().clone();
    let mut h = u.history.borrow_mut();
    h.pending = false;
    if h.insert(query) {
        let _ = fs::create_dir_all(settings::app_dir());
        let _ = fs::write(path(), h.items.join("\n"));
    }
}
pub fn clear(u: &Ui) {
    cancel(u);
    *u.history.borrow_mut() = History::default();
    if let Err(e) = fs::remove_file(path()) {
        if e.kind() != std::io::ErrorKind::NotFound {
            unsafe {
                MessageBoxW(
                    u.hwnd,
                    w("검색 기록 파일을 지울 수 없습니다.").as_ptr(),
                    w("qfind").as_ptr(),
                    MB_ICONWARNING,
                );
            }
        }
    }
}
fn apply(u: &Ui, q: &str) {
    unsafe {
        SetWindowTextW(u.edit, w(q).as_ptr());
        SetFocus(u.edit);
        let end = GetWindowTextLengthW(u.edit);
        SendMessageW(u.edit, EM_SETSEL, end as usize, end as isize);
    }
}
pub fn step(u: &Ui, up: bool) {
    let mut h = u.history.borrow_mut();
    if h.browse.is_empty() {
        h.browse.push(edit_text(u));
        let items = h.items.clone();
        h.browse.extend(items);
        h.pos = 0;
    }
    let mut pos = h.pos;
    loop {
        let next = if up { pos + 1 } else { pos.saturating_sub(1) };
        if next == pos || next >= h.browse.len() {
            return;
        }
        pos = next;
        if h.browse[pos] != h.browse[h.pos] {
            break;
        }
    }
    let browse = std::mem::take(&mut h.browse);
    drop(h);
    apply(u, &browse[pos]);
    let mut h = u.history.borrow_mut();
    h.browse = browse;
    h.pos = pos;
}
pub fn choose(u: &Ui, id: usize) {
    let q = u.history.borrow().menu.get(id - RECENT).cloned();
    if let Some(q) = q {
        apply(u, &q)
    }
}
pub unsafe fn fill(u: &Ui, m: HMENU) {
    while GetMenuItemCount(m) > 0 {
        if DeleteMenu(m, 0, MF_BYPOSITION) == 0 {
            break;
        }
    }
    let mut h = u.history.borrow_mut();
    h.menu = h.items.clone();
    for (i, q) in h.menu.iter().enumerate() {
        let label = q.replace('&', "&&").replace('\t', " ");
        AppendMenuW(m, MF_STRING, RECENT + i, w(&label).as_ptr());
    }
    if h.menu.is_empty() {
        AppendMenuW(m, MF_GRAYED, 0, w("최근 검색 없음").as_ptr());
    }
    AppendMenuW(m, MF_SEPARATOR, 0, null());
    AppendMenuW(m, MF_STRING, ERASE, w("기록 지우기").as_ptr());
}
pub unsafe fn popup(u: &Ui) {
    let m = CreatePopupMenu();
    fill(u, m);
    let mut r = std::mem::zeroed();
    GetWindowRect(u.edit, &mut r);
    let cmd = TrackPopupMenu(m, TPM_RETURNCMD, r.left, r.bottom, 0, u.hwnd, null());
    DestroyMenu(m);
    if cmd != 0 {
        on_command(u, cmd as usize, 0)
    }
}

#[test]
fn distinct_newest_first() {
    let mut h = History::default();
    for i in 0..55 {
        assert!(h.insert(format!("검색 {i}")))
    }
    assert!(h.insert("검색 7".into()));
    assert!(!h.insert("검색 7".into()));
    assert!(!h.insert("  ".into()));
    assert_eq!(h.items.len(), 50);
    assert_eq!(h.items[0], "검색 7");
    assert_eq!(h.items[49], "검색 5");
}
