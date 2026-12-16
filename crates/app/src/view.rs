use super::*;
use std::collections::HashMap;
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};

pub const FILTERS: [(&str, &str); 10] = [
    ("한글 문서", "hwp;hwpx;hwt;hml"),
    ("엑셀", "xlsx;xls;xlsm;csv;cell"),
    ("워드", "docx;doc"),
    ("파워포인트", "pptx;ppt;show"),
    ("PDF", "pdf"),
    ("이미지", "jpg;jpeg;png;gif;bmp;heic;webp"),
    ("동영상", "mp4;avi;mkv;mov;wmv"),
    ("음악·소리", "mp3;wav;m4a"),
    ("압축", "zip;7z;rar;egg;alz"),
    ("폴더만", ""),
];
pub const COLS: [&str; 5] = ["이름", "경로", "종류", "크기", "수정한 날짜"];
pub const FILTER: usize = 400;
pub const CLEAR: usize = 410;
pub const KIND: usize = 420;
pub const FONT: usize = 430;
pub const SPACE: usize = 440;
pub const COLUMN: usize = 450;
pub const PANEL: usize = 460;
pub const SORT: usize = 470;
pub const DESC: usize = 475;
pub const CLOSE: usize = 480;
pub const CONFIG: usize = 481;
pub const ABOUT: usize = 482;
pub const HIGHLIGHT: usize = 484;
pub const STARTUP: usize = 485;
pub const HISTORY: usize = 486;
pub const TOP: usize = 488;
pub const FREQUENT: usize = 489;
pub const ERASE: usize = 487;
pub const RECENT: usize = 500;
pub const ALL: usize = 483;

pub fn filtered(mut text: String, s: &Settings) -> (String, Option<String>, bool) {
    let folders = s.filters & 512 != 0;
    let files = s.filters & 511 != 0;
    let impossible = (s.kind == 1 && folders && !files) || (s.kind == 2 && files && !folders);
    if s.kind == 2 || (folders && !files) {
        text.push_str(" folder:");
        return (text, None, impossible);
    }
    let extra = (folders && s.kind == 0).then(|| format!("{text} folder:"));
    if s.kind == 1 {
        text.push_str(" file:")
    }
    if files {
        text.push_str(" ext:");
        let mut sep = "";
        for (i, (_, ext)) in FILTERS[..9].iter().enumerate() {
            if s.filters & (1 << i) != 0 {
                text.push_str(sep);
                text.push_str(ext);
                sep = ";"
            }
        }
    }
    (text, extra, impossible)
}

pub fn drive_label(d: &DriveState) -> String {
    format!("{}: {}", (b'A' + d.drive) as char, if d.status == "대기" { "클라우드" } else { "내 PC" })
}

pub fn build_menu(drives: &[DriveState]) -> HMENU {
    unsafe {
        let bar = CreateMenu();
        let sub = |parent, label: &str| {
            let m = CreatePopupMenu();
            AppendMenuW(parent, MF_POPUP, m as usize, w(label).as_ptr());
            m
        };
        let add = |m, id, label: &str| {
            AppendMenuW(m, if id == 0 { MF_SEPARATOR } else { MF_STRING }, id, w(label).as_ptr());
        };
        let group = |m, base, labels: &[&str]| {
            for (i, label) in labels.iter().enumerate() {
                add(m, base + i, label)
            }
        };
        let file = sub(bar, "파일(&F)");
        group(
            file,
            ID_OPEN,
            &["열기\tEnter", "들어 있는 폴더 열기\tCtrl+Enter", "전체 경로 복사\tCtrl+C", "이름 복사"],
        );
        add(file, 0, "");
        add(file, CLOSE, "창 닫기 (트레이로)\tEsc");
        add(file, ID_EXIT, "끝내기");
        let search = sub(bar, "검색(&S)");
        group(
            sub(search, "초성 규칙"),
            ID_RULE_A,
            &[
                "A. 어디서나 (ㄱㅈ → 학교가정도 일치)",
                "B. 단어 시작만 (ㄱㅈ → 가정통신문)",
                "C. 짧은 초성(1~2자)만 단어 시작",
            ],
        );
        group(search, KIND, &["폴더와 파일", "파일만", "폴더만"]);
        let drive = sub(search, "드라이브");
        for d in drives {
            add(drive, ID_CHIP + d.drive as usize, &drive_label(d))
        }
        add(sub(search, "최근 검색"), ERASE, "기록 지우기");
        add(search, HISTORY, "검색 기록 저장");
        add(search, FREQUENT, "자주 연 파일을 위에 표시");
        let view = sub(bar, "보기(&V)");
        group(sub(view, "글자 크기"), FONT, &["작게", "보통", "크게"]);
        group(sub(view, "줄 간격"), SPACE, &["촘촘하게", "보통"]);
        group(sub(view, "열"), COLUMN + 1, &COLS[1..]);
        add(view, PANEL, "필터 창 보이기");
        let sort = sub(view, "정렬");
        group(sort, SORT, &COLS);
        add(sort, 0, "");
        add(sort, DESC, "내림차순");
        add(view, HIGHLIGHT, "찾은 글자 강조");
        add(view, TOP, "항상 위\tCtrl+T");
        let tools = sub(bar, "도구(&T)");
        add(tools, ID_RESCAN, "클라우드 드라이브 지금 다시 읽기\tF5");
        add(tools, ID_LIVE, "클라우드 실시간 반영");
        add(tools, STARTUP, "윈도우 시작 시 자동 실행");
        add(tools, CONFIG, "설정 폴더 열기");
        let help = sub(bar, "도움말(&H)");
        add(help, ID_HELP, "검색 문법");
        add(help, ABOUT, "qfind 정보");
        bar
    }
}

pub fn sync_controls(u: &Ui) {
    let s = u.settings.borrow().clone();
    unsafe {
        let bar = GetMenu(u.hwnd);
        let search = GetSubMenu(bar, 1);
        let view = GetSubMenu(bar, 2);
        let sort = GetSubMenu(view, 4);
        let radio = |m, start: usize, n: usize, i: usize| {
            CheckMenuRadioItem(m, start as u32, (start + n - 1) as u32, (start + i) as u32, MF_BYCOMMAND);
        };
        let check = |m, id: usize, on: bool| {
            CheckMenuItem(m, id as u32, if on { MF_CHECKED } else { MF_UNCHECKED });
        };
        radio(
            GetSubMenu(search, 0),
            ID_RULE_A,
            3,
            match s.chosung {
                ChosungRule::Anywhere => 0,
                ChosungRule::WordStart => 1,
                ChosungRule::ShortAtWordStart => 2,
            },
        );
        radio(search, KIND, 3, s.kind);
        radio(GetSubMenu(view, 0), FONT, 3, s.font);
        radio(GetSubMenu(view, 1), SPACE, 2, s.spacious as usize);
        radio(sort, SORT, 5, s.sort);
        check(sort, DESC, s.descending);
        check(view, HIGHLIGHT, s.highlight);
        panel::sync(u, &s);
        check(view, TOP, s.top);
        check(search, FREQUENT, s.frequent);
        check(search, HISTORY, s.history);
        check(GetSubMenu(bar, 3), ID_LIVE, s.cloud_live);
        check(view, PANEL, s.panel);
        for i in 1..5 {
            check(GetSubMenu(view, 2), COLUMN + i, s.hidden & (1 << i) == 0)
        }
        for &(d, b) in &u.chips {
            let on = s.drives_off & (1 << d) == 0;
            check(GetSubMenu(search, 4), ID_CHIP + d as usize, on);
            SendMessageW(b, BM_SETCHECK, on as usize, 0);
        }
        for (i, &b) in u.filters[..10].iter().enumerate() {
            SendMessageW(b, BM_SETCHECK, (s.filters >> i) & 1, 0);
        }
    }
}

pub fn remember(u: &Ui) {
    unsafe {
        let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
        wp.length = std::mem::size_of_val(&wp) as u32;
        if GetWindowPlacement(u.hwnd, &mut wp) != 0 {
            let r = wp.rcNormalPosition;
            u.settings.borrow_mut().window = [r.left, r.top, r.right, r.bottom];
        }
        let dpi = u.dpi.get().max(96);
        for i in 0..5 {
            let width = SendMessageW(u.list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
            if width > 0 {
                u.settings.borrow_mut().widths[i] = ((width * 96 + dpi / 2) / dpi).clamp(16, 10000)
            }
        }
    }
}
pub fn widths(u: &Ui) {
    let s = u.settings.borrow().clone();
    for (i, width) in s.widths.iter().enumerate() {
        let px = if s.hidden & (1 << i) != 0 { 0 } else { scale(u, *width) };
        unsafe {
            SendMessageW(u.list, LVM_SETCOLUMNWIDTH, i, px as isize);
        }
    }
}

pub type Types = HashMap<Option<String>, (i32, String)>;

// Use only synthetic names. Never give the shell an indexed path.
pub fn file_type(u: &Ui, row: usize) -> (i32, String) {
    let key = {
        let Some(h) = u.hits.borrow().get(row).copied() else { return (-2, String::new()) };
        let index = u.shared.index.read().unwrap_or_else(|e| e.into_inner());
        let Some(seg) = index.seg(h.drive()) else { return (-2, String::new()) };
        let i = h.idx();
        if i as usize >= seg.len() || !seg.is_live(i) {
            return (-2, String::new());
        }
        if seg.is_dir(i) {
            None
        } else {
            Some(seg.display_name(i).rsplit_once('.').map_or(String::new(), |(_, ext)| ext.to_lowercase()))
        }
    };
    if let Some(v) = u.types.borrow().get(&key) {
        return v.clone();
    }
    let (name, attrs) = match &key {
        None => ("folder".into(), FILE_ATTRIBUTE_DIRECTORY),
        Some(ext) if !ext.is_empty() && !ext.contains(['\\', '/', ':']) => {
            (format!("file.{ext}"), FILE_ATTRIBUTE_NORMAL)
        }
        _ => ("file".into(), FILE_ATTRIBUTE_NORMAL),
    };
    unsafe {
        let mut info: SHFILEINFOW = std::mem::zeroed();
        let images = SHGetFileInfoW(
            w(&name).as_ptr(),
            attrs,
            &mut info,
            std::mem::size_of_val(&info) as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES | SHGFI_TYPENAME,
        );
        let label = info.szTypeName;
        let value = (
            if images == 0 { -2 } else { info.iIcon },
            String::from_utf16_lossy(label.split(|&c| c == 0).next().unwrap_or_default()),
        );
        u.types.borrow_mut().insert(key, value.clone());
        value
    }
}
pub fn attach_icons(u: &Ui) {
    unsafe {
        u.icons_attached.set(true);
        let mut info: SHFILEINFOW = std::mem::zeroed();
        let images = SHGetFileInfoW(
            w("file").as_ptr(),
            FILE_ATTRIBUTE_NORMAL,
            &mut info,
            std::mem::size_of_val(&info) as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        );
        SendMessageW(u.list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images as isize);
        u.types.borrow_mut().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intersection() {
        use qfind_core::{
            query::Query,
            segment::{Segment, NONE},
        };
        let mut seg = Segment::new(2);
        let i = seg.push("계획.hwp", NONE, 0, 1000, 0).unwrap();
        let mut settings = Settings::default();
        settings.filters = 1;
        let panel = filtered(String::new(), &settings).0;
        for (typed, expected) in [("folder:", false), ("*.pdf", false), ("*.pdf|*.hwp", true), ("ㄱㅎ", true)] {
            let mut query = Query::parse(typed);
            query.add(&panel, SearchOptions::default(), false, false);
            assert_eq!(query.matches(&seg, i), expected);
        }
    }

    #[test]
    fn filter_combinations() {
        let mut s = Settings::default();
        let query = || "보고서 내용:평가".to_string();
        assert_eq!(filtered(query(), &s), (query(), None, false));
        s.filters = 1 | 16;
        let files = "보고서 내용:평가 ext:hwp;hwpx;hwt;hml;pdf".to_string();
        assert_eq!(filtered(query(), &s), (files.clone(), None, false));
        s.filters |= 512;
        let dirs = "보고서 내용:평가 folder:".to_string();
        assert_eq!(filtered(query(), &s), (files, Some(dirs.clone()), false));
        s.kind = 2;
        assert_eq!(filtered(query(), &s), (dirs, None, false));
        s.kind = 1;
        assert!(filtered(query(), &s).1.is_none());
        s.filters = 512;
        assert!(filtered(query(), &s).2);
    }
}
