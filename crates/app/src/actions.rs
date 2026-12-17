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

pub fn selection(u: &Ui, limit: usize) -> Vec<(Hit, u64, String)> {
    let mut selected = Vec::new();
    let generations = u.generations.get();
    let mut row = usize::MAX;
    for _ in 0..limit {
        let i = unsafe { SendMessageW(u.list, LVM_GETNEXTITEM, row, LVNI_SELECTED as isize) };
        if i < 0 { break; }
        row = i as usize;
        let Some(h) = u.hits.borrow().get(row) else { return vec![] };
        selected.push((h, generations[h.drive() as usize]));
    }
    let mut paths = Vec::with_capacity(selected.len());
    for batch in selected.chunks(32) {
        let resolved = u.shared.try_index(|index| {
            paths.extend(batch.iter().map(|&(h, generation)| {
                let seg = model::live_segment(index, h, generation)?;
                let path = seg.display_path(h.idx()).filter(|p| valid_path(p))?;
                Some((h, generation, path))
            }));
        });
        if resolved.is_err() {
            index_busy(u);
            return vec![];
        }
    }
    match paths.into_iter().collect::<Option<Vec<_>>>() {
        Some(paths) => paths,
        None => {
            run_search(u, true);
            notice(u, "목록이 바뀌었습니다. 항목을 다시 선택하세요.");
            vec![]
        }
    }
}

fn operation_available(u: &Ui) -> bool {
    if u.file_operation.get() {
        notice(u, "이전 파일 작업을 처리 중입니다. 잠시 후 다시 시도하세요");
        false
    } else {
        true
    }
}

pub fn begin(u: &Ui) {
    if unsafe { GetFocus() != u.list || SendMessageW(u.list, LVM_GETSELECTEDCOUNT, 0, 0) != 1 } {
        return;
    }
    if !operation_available(u) { return; }
    let Some((h, generation, path)) = selection(u, 1).pop() else { return };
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
        watch_edit(edit);
        SendMessageW(edit, WM_SETFONT, u.font.get() as usize, 1);
        SendMessageW(
            edit,
            EM_SETSEL,
            0,
            name.rsplit_once('.')
                .filter(|(stem, _)| !stem.is_empty())
                .map_or(-1, |(stem, _)| stem.encode_utf16().count() as isize),
        );
        *u.rename.borrow_mut() = Some((edit, h, generation, path));
        SetFocus(edit);
    }
}

pub fn finish(u: &Ui, accept: bool) {
    let Some((edit, h, generation, path)) = u.rename.borrow_mut().take() else { return };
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
            message_box(u.hwnd, w("올바른 파일 이름을 입력하세요.").as_ptr(), w("qfind").as_ptr(), MB_ICONWARNING);
        }
        return;
    }
    let dest = format!("{dir}\\{name}");
    if !operation_available(u) { return; }
    match lookup_path(&u.shared, h, generation) {
        Ok(Some(current)) if current == path => {}
        Err(model::Busy) => { index_busy(u); return; }
        _ => {
            notice(u, "목록이 바뀌었습니다. 항목을 다시 선택하세요.");
            return;
        }
    }
    u.file_operation.set(true);
    let shared = u.shared.clone();
    let replies = u.replies.clone();
    let owner = u.hwnd as isize;
    jobs::shell_thread("rename", move || {
        if operation(owner, w(&path), Some(&dest), false) {
            // A watcher or USN may have applied the rename during the dialog.
            // No cloud rescan here: rescanning a 600k-item drive per rename is
            // the kind of driver load 0.2.1 avoids; the periodic rescan covers races.
            let mut index = shared.index.write().unwrap_or_else(|e| e.into_inner());
            let updated = model::live_segment(&index, h, generation)
                .is_some_and(|s| s.display_path(h.idx()).as_deref() == Some(&path))
                && index.seg_mut(h.drive()).unwrap().rename(h.idx(), &name).is_ok();
            if updated { shared.index_changed(); }
            drop(index);
            replies.post(jobs::Reply::Renamed);
        }
        replies.post(jobs::Reply::OperationDone);
    });
}

pub fn delete(u: &Ui, permanent: bool) {
    if unsafe { GetFocus() != u.list } {
        return;
    }
    if !operation_available(u) { return; }
    let items = selection(u, usize::MAX);
    if items.is_empty() { return; }
    u.file_operation.set(true);
    let shared = u.shared.clone();
    let replies = u.replies.clone();
    let rescan = u.rescan.clone();
    let owner = u.hwnd as isize;
    jobs::shell_thread("delete", move || {
        let paths = items.iter().flat_map(|(_, _, p)| w(p)).collect();
        if operation(owner, paths, None, !permanent) {
            // Files leave the index directly (a later USN delete is a no-op; a
            // recycle-bin move arrives as an upsert and adds the new location).
            // Folders stay: deleting one here would orphan its children, and a
            // recycle-bin move would then re-add the folder without them. USN
            // handles local folders; for cloud drives rescan just that drive
            // (cloud::run ignores drives it does not scan).
            let mut folders = 0u32;
            let mut index = shared.index.write().unwrap_or_else(|e| e.into_inner());
            for &(h, generation, ref path) in &items {
                let Some(seg) = model::live_segment(&index, h, generation) else { continue };
                if seg.display_path(h.idx()).as_deref() != Some(path) { continue }
                if seg.is_dir(h.idx()) {
                    folders |= 1 << h.drive();
                    continue;
                }
                index.seg_mut(h.drive()).unwrap().delete(h.idx());
            }
            shared.index_changed();
            drop(index);
            shared.post(WM_INDEX_CHANGED);
            for drive in (0..26u8).filter(|d| folders & (1 << d) != 0) {
                let _ = rescan.send(Some(drive));
            }
            replies.post(jobs::Reply::Deleted(items.into_iter().map(|(h, generation, _)| (h, generation)).collect()));
        }
        replies.post(jobs::Reply::OperationDone);
    });
}

pub fn deleted(u: &Ui, items: Vec<(Hit, u64)>) {
    let generations = u.generations.get();
    let removed: std::collections::HashSet<_> = items.into_iter()
        .filter(|(h, g)| generations[h.drive() as usize] == *g).map(|(h, _)| h).collect();
    if removed.is_empty() { return; }
    u.hits.borrow_mut().retain(|h| !removed.contains(h));
    let count = u.hits.borrow().len();
    unsafe { SendMessageW(u.list, LVM_SETITEMCOUNT, count, 0); }
    set_selection(u, None);
    update_status(u);
}

/// `owner` keeps the shell's confirmation and error dialogs in front of qfind.
/// The UI thread keeps pumping messages, so a cross-thread owner cannot deadlock.
fn operation(owner: isize, mut from: Vec<u16>, dest: Option<&str>, undo: bool) -> bool {
    from.push(0);
    let mut to = dest.map(w).unwrap_or_default();
    to.push(0);
    unsafe {
        let mut op: SHFILEOPSTRUCTW = std::mem::zeroed();
        op.hwnd = owner as HWND;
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
