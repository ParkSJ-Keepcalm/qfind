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
        add(view, preview::TOGGLE, "미리보기 창\tAlt+P");
        let tools = sub(bar, "도구(&T)");
        add(tools, ID_RESCAN, "클라우드 드라이브 지금 다시 읽기\tF5");
        add(tools, ID_LIVE, "클라우드 실시간 반영");
        add(tools, ID_EXPLORER_TABS, "폴더는 탐색기 탭으로 열기");
        add(tools, STARTUP, "윈도우 시작 시 자동 실행");
        add(tools, CONFIG, "설정 폴더 열기");
        let help = sub(bar, "도움말(&H)");
        add(help, ID_HELP, "검색 문법");
        add(help, ID_HANG_FOLDER, "멈춤 기록 폴더 열기");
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
        let tools = GetSubMenu(bar, 3);
        check(tools, ID_LIVE, s.cloud_live);
        check(tools, ID_EXPLORER_TABS, s.explorer_tabs);
        check(view, PANEL, s.panel);
        sync_preview(u, s.preview);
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

pub fn sync_preview(u: &Ui, on: bool) {
    unsafe {
        CheckMenuItem(GetSubMenu(GetMenu(u.hwnd), 2), preview::TOGGLE as u32, if on { MF_CHECKED } else { MF_UNCHECKED });
        SendMessageW(u.preview_toggle, BM_SETCHECK, on as usize, 0);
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

const ROW_LIMIT: usize = 256;
const ROW_BYTES: usize = 512 * 1024;
const TYPE_LIMIT: usize = ROW_LIMIT;

#[derive(Default)]
pub struct Rows {
    viewport: (usize, usize),
    text_bytes: usize,
    rows: HashMap<(Hit, u64), (usize, Rc<Row>)>,
}

pub struct Row {
    version: u64,
    text: [String; 5],
    kind: Option<String>,
}

impl Row {
    fn text_bytes(&self) -> usize {
        self.text.iter().map(String::capacity).sum::<usize>() + self.kind.as_ref().map_or(0, String::capacity)
    }
}

fn snapshot_row(shared: &Shared, hit: Hit, generation: u64) -> Result<Option<Row>, model::Busy> {
    let raw = shared.try_index(|index| {
        let seg = model::live_segment(index, hit, generation)?;
        let i = hit.idx();
        Some((shared.version.load(Ordering::Acquire), seg.display_name(i),
            seg.display_parent_path(i).unwrap_or_default(), seg.is_dir(i), seg.size(i), seg.mtime(i)))
    })?;
    Ok(raw.map(|(version, name, parent, dir, size, time)| {
        let kind = (!dir).then(|| name.rsplit_once('.').map_or(String::new(), |(_, ext)| ext.to_lowercase()));
        let size = if dir { String::new() } else { fmt_size(size) };
        Row { version, text: [name, parent, String::new(), size, fmt_time(time)], kind }
    }))
}

fn row_data(u: &Ui, row: usize) -> Option<Rc<Row>> {
    let h = u.hits.borrow().get(row)?;
    let generation = u.generations.get()[h.drive() as usize];
    let key = (h, generation);
    let (top, bottom) = unsafe {
        let top = SendMessageW(u.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        let count = SendMessageW(u.list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize;
        (top, top + (count + 1).min(ROW_LIMIT))
    };
    let mut cache = u.rows.borrow_mut();
    if cache.viewport != (top, bottom) {
        cache.viewport = (top, bottom);
        let hits = u.hits.borrow();
        let generations = u.generations.get();
        cache.rows.retain(|&(hit, gen), (i, _)| {
            (top..bottom).contains(i) && hits.get(*i) == Some(hit) && generations[hit.drive() as usize] == gen
        });
        cache.text_bytes = cache.rows.values().map(|(_, data)| data.text_bytes()).sum();
    }
    let old = cache.rows.get(&key).map(|(_, data)| data.clone());
    if old.as_ref().is_some_and(|data| data.version == u.shared.version.load(Ordering::Acquire)) {
        return old;
    }
    match snapshot_row(&u.shared, h, generation) {
        Ok(Some(data)) => {
            let data = Rc::new(data);
            if (top..bottom).contains(&row) {
                if let Some((_, old)) = cache.rows.remove(&key) {
                    cache.text_bytes -= old.text_bytes();
                }
                let bytes = data.text_bytes();
                if bytes <= ROW_BYTES {
                    if cache.rows.len() == ROW_LIMIT || cache.text_bytes + bytes > ROW_BYTES {
                        cache.rows.clear();
                        cache.text_bytes = 0;
                    }
                    cache.rows.insert(key, (row, data.clone()));
                    cache.text_bytes += bytes;
                }
            }
            Some(data)
        }
        Ok(None) => {
            if let Some((_, old)) = cache.rows.remove(&key) {
                cache.text_bytes -= old.text_bytes();
            }
            None
        }
        Err(model::Busy) => {
            retry_ui(u, RETRY_PAINT);
            old
        }
    }
}

pub fn cell_text(u: &Ui, row: usize, col: i32) -> String {
    if col == 2 {
        return file_type(u, row).1;
    }
    row_data(u, row).and_then(|data| data.text.get(col as usize).cloned()).unwrap_or_default()
}

#[derive(Default)]
pub struct Types {
    values: HashMap<Option<String>, (i32, String)>,
    pending: std::collections::HashSet<Option<String>>,
}

pub fn file_type(u: &Ui, row: usize) -> (i32, String) {
    let Some(data) = row_data(u, row) else { return (-2, String::new()) };
    let mut types = u.types.borrow_mut();
    if let Some(v) = types.values.get(&data.kind) {
        return v.clone();
    }
    if types.pending.len() < TYPE_LIMIT && !types.pending.contains(&data.kind)
        && u.type_requests.try_send(data.kind.clone()).is_ok()
    {
        types.pending.insert(data.kind.clone());
    }
    (-2, String::new())
}

pub fn start_types(replies: jobs::Replies) -> mpsc::SyncSender<Option<String>> {
    let (tx, rx) = mpsc::sync_channel::<Option<String>>(32);
    jobs::shell_thread("file types", move || {
        while let Ok(key) = rx.recv() {
            let (name, attrs) = match &key {
                None => ("folder".into(), FILE_ATTRIBUTE_DIRECTORY),
                Some(ext) if !ext.is_empty() && !ext.contains(['\\', '/', ':']) => {
                    (format!("file.{ext}"), FILE_ATTRIBUTE_NORMAL)
                }
                _ => ("file".into(), FILE_ATTRIBUTE_NORMAL),
            };
            // Resolve an association from a synthetic filename, never a real path.
            unsafe {
                let mut info: SHFILEINFOW = std::mem::zeroed();
                let images = SHGetFileInfoW(
                    w(&name).as_ptr(), attrs, &mut info, std::mem::size_of_val(&info) as u32,
                    SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES | SHGFI_TYPENAME,
                );
                let label = String::from_utf16_lossy(info.szTypeName.split(|&c| c == 0).next().unwrap_or_default());
                replies.post(jobs::Reply::Type(key, images, if images == 0 { -2 } else { info.iIcon }, label));
            }
        }
    });
    tx
}

pub fn type_ready(u: &Ui, key: Option<String>, images: usize, icon: i32, text: String) {
    {
        let mut types = u.types.borrow_mut();
        if !types.pending.remove(&key) { return; }
        if types.values.len() == TYPE_LIMIT {
            let old = types.values.keys().next().unwrap().clone();
            types.values.remove(&old);
        }
        types.values.insert(key, (icon, text));
    }
    if images != 0 && !u.icons_attached.replace(true) {
        unsafe { SendMessageW(u.list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images as isize) };
    }
    retry_ui(u, RETRY_PAINT);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ui_reads_return_busy_under_a_writer() {
        let shared = Shared::new(vec![]);
        let h = Hit::new(2, 0).unwrap();
        std::thread::scope(|scope| {
            let (held, ready) = mpsc::channel();
            let (done, release) = mpsc::channel();
            let owner = &shared;
            scope.spawn(move || {
                let _writer = owner.index.write().unwrap();
                held.send(()).unwrap();
                let _ = release.recv();
            });
            ready.recv().unwrap();
            let (tx, rx) = mpsc::channel();
            scope.spawn(move || {
                let row = snapshot_row(owner, h, 1);
                let path = lookup_path(owner, h, 1);
                tx.send((matches!(row, Err(model::Busy)), path)).unwrap();
            });
            let result = rx.recv_timeout(Duration::from_secs(1));
            done.send(()).unwrap();
            assert_eq!(result.unwrap(), (true, Err(model::Busy)));
        });
    }

    #[test]
    fn old_row_generation_cannot_resolve_reused_slots() {
        use qfind_core::segment::{Segment, NONE};
        let shared = Shared::new(vec![]);
        let hit = Hit::new(2, 0).unwrap();
        for name in ["old.txt", "new.txt"] {
            let mut seg = Segment::new(2);
            seg.push(name, NONE, 0, 0, 0).unwrap();
            shared.index.write().unwrap().put(seg);
        }
        assert!(snapshot_row(&shared, hit, 1).unwrap().is_none());
        assert_eq!(lookup_path(&shared, hit, 1), Ok(None));
        assert_eq!(lookup_path(&shared, hit, 2).unwrap().as_deref(), Some(r"C:\new.txt"));
    }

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
