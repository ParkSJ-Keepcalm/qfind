use super::*;

pub const RENAME: usize = 700;
pub const DELETE: usize = 701;
pub const EDITOR: usize = 702;

fn valid_path(path: &str) -> bool {
    path.as_bytes().get(1..3) == Some(b":\\")
        && path.len() > 3
        && !path.contains(['*', '?', '\0'])
        && !path[3..].split('\\').any(|part| matches!(part, "" | "." | ".."))
}

fn selection(u: &Ui) -> Vec<(Hit, String)> {
    let mut rows = Vec::new();
    let mut row = -1;
    loop {
        row = unsafe { SendMessageW(u.list, LVM_GETNEXTITEM, row as usize, LVNI_SELECTED as isize) };
        if row < 0 {
            break;
        }
        rows.push(row as usize);
    }
    let index = u.shared.index.read().unwrap_or_else(|e| e.into_inner());
    let hits = u.hits.borrow();
    let mut out = vec![];
    for row in rows {
        let Some(&h) = hits.get(row) else { return vec![] };
        let d = h.drive() as usize;
        if index.generations()[d] != u.generations.get()[d] {
            drop(index);
            drop(hits);
            run_search(u, true);
            unsafe {
                MessageBoxW(
                    u.hwnd,
                    w("목록이 바뀌었습니다. 항목을 다시 선택하세요.").as_ptr(),
                    w("qfind").as_ptr(),
                    MB_ICONINFORMATION,
                );
            }
            return vec![];
        }
        let Some(s) = index.seg(h.drive()) else { return vec![] };
        if h.idx() as usize >= s.len() || !s.is_live(h.idx()) {
            return vec![];
        }
        let Some(path) = s.display_path(h.idx()).filter(|p| valid_path(p)) else { return vec![] };
        out.push((h, path))
    }
    out
}

pub fn begin(u: &Ui) {
    if unsafe { GetFocus() != u.list || SendMessageW(u.list, LVM_GETSELECTEDCOUNT, 0, 0) != 1 } {
        return;
    }
    let Some((h, path)) = selection(u).pop() else { return };
    let Some(row) = selected_index(u) else { return };
    unsafe {
        SendMessageW(u.list, LVM_ENSUREVISIBLE, row, 0);
        let mut r: RECT = std::mem::zeroed();
        r.left = LVIR_LABEL as i32;
        if SendMessageW(u.list, LVM_GETITEMRECT, row, &mut r as *mut _ as isize) == 0 {
            return;
        }
        let mut pt = POINT { x: r.left.max(0), y: r.top };
        ClientToScreen(u.list, &mut pt);
        ScreenToClient(u.hwnd, &mut pt);
        let name = path.rsplit('\\').next().unwrap();
        let edit = CreateWindowExW(
            0,
            w("EDIT").as_ptr(),
            w(name).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32,
            pt.x,
            pt.y,
            (r.right - r.left).max(scale(u, 210)),
            scale(u, font_px(u) + 10),
            u.hwnd,
            EDITOR as HMENU,
            GetModuleHandleW(null()),
            null(),
        );
        if edit.is_null() {
            return;
        }
        SendMessageW(edit, WM_SETFONT, u.font.get() as usize, 1);
        SendMessageW(
            edit,
            EM_SETSEL,
            0,
            name.rsplit_once('.')
                .filter(|(stem, _)| !stem.is_empty())
                .map_or(-1, |(stem, _)| stem.encode_utf16().count() as isize),
        );
        *u.rename.borrow_mut() = Some((edit, h, path));
        SetFocus(edit);
    }
}

pub fn finish(u: &Ui, accept: bool) {
    let Some((edit, h, path)) = u.rename.borrow_mut().take() else { return };
    let name = control_text(edit);
    unsafe {
        let focused = GetFocus() == edit;
        DestroyWindow(edit);
        if focused {
            SetFocus(u.list);
        }
    }
    if !accept {
        on_index_changed(u);
        return;
    }
    let (dir, old) = path.rsplit_once('\\').unwrap();
    if name == old {
        return;
    }
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
    {
        unsafe {
            MessageBoxW(u.hwnd, w("올바른 파일 이름을 입력하세요.").as_ptr(), w("qfind").as_ptr(), MB_ICONWARNING);
        }
        return;
    }
    let dest = format!("{dir}\\{name}");
    if full_path(u, h).as_deref() != Some(&path) || !operation(u, w(&path), Some(&dest), false) {
        return;
    }
    // USN or the watcher may already have moved this item during the shell dialog.
    let mut index = u.shared.index.write().unwrap_or_else(|e| e.into_inner());
    if let Some(seg) = index.seg_mut(h.drive()) {
        if (h.idx() as usize) < seg.len()
            && seg.is_live(h.idx())
            && seg.display_path(h.idx()).as_ref() == Some(&path)
            && seg.rename(h.idx(), &name).is_ok()
        {
            u.shared.index_changed();
        }
    }
    drop(index);
    run_search(u, true)
}

pub fn delete(u: &Ui, permanent: bool) {
    if unsafe { GetFocus() != u.list } {
        return;
    }
    let items = selection(u);
    if items.is_empty() {
        return;
    }
    let paths = items.iter().flat_map(|(_, p)| w(p)).collect();
    if operation(u, paths, None, !permanent) {
        let removed: std::collections::HashSet<_> = items.iter().map(|(h, _)| *h).collect();
        u.hits.borrow_mut().retain(|h| !removed.contains(h));
        let count = u.hits.borrow().len();
        unsafe {
            SendMessageW(u.list, LVM_SETITEMCOUNT, count, 0);
        }
        set_selection(u, None);
        update_status(u);
    }
}

fn operation(u: &Ui, mut from: Vec<u16>, dest: Option<&str>, undo: bool) -> bool {
    from.push(0);
    let mut to = dest.map(w).unwrap_or_default();
    to.push(0);
    unsafe {
        let mut op: SHFILEOPSTRUCTW = std::mem::zeroed();
        op.hwnd = u.hwnd;
        op.wFunc = if dest.is_some() { FO_RENAME } else { FO_DELETE };
        op.pFrom = from.as_ptr();
        op.pTo = if dest.is_some() { to.as_ptr() } else { null() };
        op.fFlags = if undo { (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING) as _ } else { 0 };
        SHFileOperationW(&mut op) == 0 && op.fAnyOperationsAborted == 0
    }
}

#[test]
fn shell_input() {
    assert!(valid_path(r"C:\학교\보고서.hwp"));
    for p in [r"C:\", r"C:\*", r"C:\..", r"C:\dir\.", r"relative"] {
        assert!(!valid_path(p))
    }
}
