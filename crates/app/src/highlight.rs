use super::*;
use qfind_core::text::{chosung_of, is_chosung_jamo};
use std::ops::Range;

#[derive(Default)]
pub struct Terms {
    plain: Vec<Vec<char>>,
    paths: Vec<Vec<char>>,
}
impl Terms {
    pub fn parse(query: &str) -> Self {
        let mut terms = Self::default();
        let mut word = String::new();
        let mut quoted = false;
        let mut literal = false;
        for c in query.chars().chain(Some('\0')) {
            if c == '"' {
                quoted = !quoted;
                if word.is_empty() {
                    literal = true;
                }
            } else if c == '\0' || (!quoted && (c.is_whitespace() || c=='|')) {
                let lower = word.to_lowercase();
                let filter =
                    ["!", "ext:", "folder:", "file:", "content:", "내용:", "size:", "dm:", "date-modified:", "datemodified:"].iter().any(|p| lower.starts_with(p));
                if !lower.is_empty() && (literal || !filter) {
                    let group = if lower.contains('\\') { &mut terms.paths } else { &mut terms.plain };
                    group.push(lower.chars().collect());
                }
                literal = false;
                word.clear();
            } else {
                word.push(c)
            }
        }
        terms
    }

    // Keep a mapping through lowercase expansions and UTF-16 surrogate pairs.
    fn ranges(&self, parent: &str, name: &str, col: i32) -> Vec<Range<usize>> {
        let mut chars = Vec::new();
        let mut units = Vec::new();
        let mut offset = 0;
        let mut append = |s: &str| {
            for c in s.chars() {
                let end = offset + c.len_utf16();
                for lower in c.to_lowercase() {
                    chars.push(lower);
                    units.push(offset..end);
                }
                offset = end;
            }
        };
        append(parent);
        if !parent.is_empty() && !parent.ends_with('\\') {
            append("\\")
        }
        append(name);
        let parent_len = parent.encode_utf16().count();
        let start = if col == 0 { offset - name.encode_utf16().count() } else { 0 };
        let end = if col == 0 { offset } else { parent_len };
        let mut marked = vec![false; end - start];
        let plain = self.plain.iter().filter(|_| col == 0);
        for term in self.paths.iter().chain(plain) {
            for (i, window) in chars.windows(term.len()).enumerate() {
                if !window.iter().zip(term).all(|(&c, &t)| c == t || (is_chosung_jamo(t) && chosung_of(c) == t)) {
                    continue;
                }
                let left = units[i].start;
                if left < start && !term.contains(&'\\') {
                    continue;
                }
                let a = left.max(start);
                let b = units[i + term.len() - 1].end.min(end);
                if a < b {
                    marked[a - start..b - start].fill(true)
                }
            }
        }
        let mut runs = Vec::new();
        let mut begin = None;
        for (i, on) in marked.into_iter().chain(Some(false)).enumerate() {
            if on {
                begin.get_or_insert(i);
            } else if let Some(j) = begin.take() {
                runs.push(j..i)
            }
        }
        runs
    }
}

pub fn active(u: &Ui) -> bool {
    let t = u.terms.borrow();
    u.settings.borrow().highlight && !(t.plain.is_empty() && t.paths.is_empty())
}

pub unsafe fn draw(u: &Ui, cd: &NMLVCUSTOMDRAW) -> bool {
    let col = cd.iSubItem;
    let path = !u.terms.borrow().paths.is_empty();
    if col != 0 && !(col == 1 && path) {
        return false;
    }
    let row = cd.nmcd.dwItemSpec;
    let dc = cd.nmcd.hdc;
    let mut rect: RECT = std::mem::zeroed();
    rect.top = col;
    rect.left = LVIR_BOUNDS as i32;
    if SendMessageW(u.list, LVM_GETSUBITEMRECT, row, &mut rect as *mut _ as isize) == 0 {
        return false;
    }
    // For column zero LVIR_BOUNDS spans the entire row, even after reordering.
    let header = SendMessageW(u.list, LVM_GETHEADER, 0, 0) as HWND;
    let mut cell: RECT = std::mem::zeroed();
    if SendMessageW(header, HDM_GETITEMRECT, col as usize, &mut cell as *mut _ as isize) == 0 {
        return false;
    }
    MapWindowPoints(header, u.list, (&mut cell as *mut RECT).cast(), 2);
    rect.left = cell.left;
    rect.right = cell.right;
    if RectVisible(dc, &rect) == 0 {
        return false;
    }
    let name = cell_text(u, row, 0);
    let parent = if path { cell_text(u, row, 1) } else { String::new() };
    let runs = u.terms.borrow().ranges(&parent, &name, col);
    if runs.is_empty() {
        return false;
    }
    let text = w(if col == 0 { &name } else { &parent });
    let len = text.len() - 1;
    let selected = SendMessageW(u.list, LVM_GETITEMSTATE, row, LVIS_SELECTED as isize) != 0;
    let (bg, fg) = if selected && GetFocus() == u.list {
        (COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT)
    } else if selected {
        (COLOR_3DFACE, COLOR_BTNTEXT)
    } else {
        (COLOR_WINDOW, COLOR_WINDOWTEXT)
    };
    let saved = SaveDC(dc);
    if saved == 0 {
        return false;
    }
    IntersectClipRect(dc, rect.left, rect.top, rect.right, rect.bottom);
    SelectObject(dc, u.font.get());
    let mut widths = vec![0; len];
    let mut size = std::mem::zeroed();
    if GetTextExtentExPointW(dc, text.as_ptr(), len as i32, i32::MAX, null_mut(), widths.as_mut_ptr(), &mut size) == 0 {
        RestoreDC(dc, saved);
        return false;
    }
    FillRect(dc, &rect, GetSysColorBrush(bg));
    rect.left += scale(u, if col == 0 { 2 } else { 6 });
    if col == 0 {
        let list = SendMessageW(u.list, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0) as HIMAGELIST;
        let (mut cx, mut cy) = (0, 0);
        if list != 0 && ImageList_GetIconSize(list, &mut cx, &mut cy) != 0 {
            let index = file_type(u, row).0;
            if index >= 0 {
                ImageList_Draw(list, index, dc, rect.left, (rect.top + rect.bottom - cy) / 2, ILD_TRANSPARENT);
            }
            rect.left += cx + scale(u, 3);
        }
    }
    rect.right -= scale(u, 3);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, GetSysColor(fg));
    let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
    DrawTextW(dc, text.as_ptr(), len as i32, &mut rect, flags);
    let brush = CreateSolidBrush(0x0078ebff);
    SetTextColor(dc, 0);
    for run in runs {
        let mut area = rect;
        if run.start > 0 {
            area.left += widths[run.start - 1]
        }
        area.right = area.right.min(rect.left + widths[run.end - 1]);
        if area.left >= area.right {
            break;
        }
        let state = SaveDC(dc);
        if state == 0 {
            break;
        }
        IntersectClipRect(dc, area.left, area.top, area.right, area.bottom);
        FillRect(dc, &area, brush);
        DrawTextW(dc, text.as_ptr(), len as i32, &mut rect, flags);
        RestoreDC(dc, state);
    }
    DeleteObject(brush);
    RestoreDC(dc, saved);
    true
}

#[test]
fn matches() {
    assert!(Terms::parse(r#"content:"two words" !secret ext:zip 내용:검색"#).plain.is_empty());
    let t = Terms::parse("ㄱㅈ aa !x ext:pdf folder: file: content:file 내용:문서");
    assert_eq!(t.ranges("", "😀가정xAAA.pdf 가정", 0), vec![2..4, 5..8, 13..15]);
    let t = Terms::parse(r"학년\평가");
    assert_eq!(t.ranges(r"C:\2학년", "평가.pdf", 1), vec![4..6]);
    assert_eq!(t.ranges(r"C:\2학년", "평가.pdf", 0), vec![0..2]);
    assert_eq!(Terms::parse("\"a b\"").ranges("", "İA B", 0), vec![1..4]);
}
