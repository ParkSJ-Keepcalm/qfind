use super::*;

const PATHS: usize = 600;
const BODY: usize = 601;
const EXACT: usize = 602;
const OMIT: usize = 603;
const DATE: usize = 610;
const SIZE_ID: usize = 620;
const FROM: usize = 630;
const TO: usize = 631;
const RESET: usize = 632;
pub const NOTE: usize = 640;
const HEAD: usize = 650;
const INSERT: usize = 660;
const AMOUNT: usize = 665;
const UNIT: usize = 666;
const RANGE_END: usize = 667;
const SIZE_OP: usize = 668;
const UNITS: [&str; 4] = ["MB", "GB", "KB", "B"];
const OPS: [&str; 3] = ["범위", "초과", "미만"];
const DATES: [&str; 8] = ["", "today", "last7days", "thismonth", "thisyear", "", "yesterday", "thisweek"];
const SIZES: [&str; 4] = ["", "<1mb", "1mb..104857599b", ">=100mb"];
const SYMBOLS: [&str; 5] = [" | ", "*", "?", " ext:", " !ext:"];

pub struct Control {
    pub hwnd: HWND,
    row: i32,
    x: i32,
    width: i32,
    _tip: Vec<u16>,
}

pub unsafe fn create(
    parent: HWND,
    child: impl Fn(&str, &str, u32, usize) -> HWND,
    filters: &[HWND],
    s: &Settings,
) -> Vec<Control> {
    let tip = CreateWindowExW(
        WS_EX_TOPMOST,
        w("tooltips_class32").as_ptr(),
        null(),
        WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
        0,
        0,
        0,
        0,
        parent,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    let mut out = vec![];
    // Horizontal positions in twelfths, with two columns for longer labels.
    let mut place = |h: HWND, row, x, width, hint: &str| {
        let mut text = w(&format!("직접 입력: {hint}"));
        let mut t: TTTOOLINFOW = std::mem::zeroed();
        t.cbSize = std::mem::size_of_val(&t) as u32;
        t.hwnd = parent;
        t.uId = h as usize;
        t.uFlags = TTF_IDISHWND | TTF_SUBCLASS;
        t.lpszText = text.as_mut_ptr();
        SendMessageW(tip, TTM_ADDTOOLW, 0, &t as *const _ as isize);
        out.push(Control { hwnd: h, row, x, width, _tip: text });
    };
    let radio = BS_RADIOBUTTON as u32;
    let check = BS_AUTOCHECKBOX as u32;
    for (i, row) in [0, 7, 13, 18].into_iter().enumerate() {
        place(child("STATIC", "", 0, HEAD + i), row, 0, if i == 0 { 6 } else { 12 }, "● 표시가 있으면 필터 사용 중");
    }
    place(child("BUTTON", "필터 초기화", 0, RESET), 0, 6, 6, "오른쪽 조건 모두 해제");
    place(child("STATIC", "찾을 대상", 0, 641), 1, 0, 3, "file: / folder:");
    for (i, (label, syntax)) in
        [("모두", "제한 없음"), ("파일만", "file:"), ("폴더만", "folder:")].into_iter().enumerate()
    {
        place(child("BUTTON", label, radio, KIND + i), 1, 3 + 3 * i as i32, 3, syntax);
    }
    place(child("BUTTON", "폴더 경로까지 검색", check, PATHS), 2, 0, 12, r"2학년\평가");
    place(child("BUTTON", "문서 내용도 검색 (한글·PDF·텍스트)", check, BODY), 3, 0, 9, "content:낱말");
    place(child("STATIC", "느릴 수 있음", 0, NOTE), 3, 9, 3, "내용:낱말");
    place(child("BUTTON", "정확히 일치 (초성으로 풀지 않음)", check, EXACT), 4, 0, 12, "\"낱말\"");
    place(child("STATIC", "제외할 낱말", 0, 642), 5, 0, 4, "!임시 !사본");
    place(child("EDIT", "", WS_BORDER | ES_AUTOHSCROLL as u32, OMIT), 5, 4, 8, "!임시 !사본");
    for (i, label) in ["또는", "여러 글자", "한 글자", "확장자", "확장자 제외"].into_iter().enumerate()
    {
        let x = [0, 2, 5, 7, 9, 12];
        place(child("BUTTON", label, 0, INSERT + i), 6, x[i], x[i + 1] - x[i], SYMBOLS[i])
    }
    for (i, &(_, ext)) in FILTERS.iter().enumerate() {
        let hint = if ext.is_empty() { "folder:".into() } else { format!("ext:{ext}") };
        place(filters[i], 8 + i as i32 / 2, i as i32 % 2 * 6, 6, &hint)
    }
    for (j, i) in [0, 1, 6, 2, 7, 3, 4, 5].into_iter().enumerate() {
        let label = ["전체", "오늘", "최근 7일", "이번 달", "올해", "기간 지정…", "어제", "이번 주"][i];
        let hint = match i {
            0 => "날짜 제한 없음".into(),
            5 => "dm:2026-12-01..2026-12-16".into(),
            _ => format!("dm:{}", DATES[i]),
        };
        place(child("BUTTON", label, radio, DATE + i), 14 + j as i32 / 3, j as i32 % 3 * 4, 4, &hint);
    }
    for (id, date) in [(FROM, &s.start), (TO, &s.end)] {
        let h = child("SysDateTimePick32", "", DTS_SHORTDATEFORMAT, id);
        SendMessageW(h, DTM_SETFORMATW, 0, w("yyyy-MM-dd").as_ptr() as isize);
        let mut st: SYSTEMTIME = std::mem::zeroed();
        let parts: Vec<u16> = date.split('-').filter_map(|x| x.parse().ok()).collect();
        if let &[y, m, d] = parts.as_slice() {
            st.wYear = y;
            st.wMonth = m;
            st.wDay = d;
            SendMessageW(h, DTM_SETSYSTEMTIME, 0, &st as *const _ as isize);
        }
        place(h, 17, if id == FROM { 0 } else { 6 }, 6, "dm:2026-12-01..2026-12-16");
    }
    for (i, label) in ["전체", "1MB 미만", "1~100MB", "100MB 이상"].into_iter().enumerate() {
        let hint = if i == 0 { "크기 제한 없음".into() } else { format!("size:{}", SIZES[i]) };
        place(child("BUTTON", label, radio, SIZE_ID + i), 19 + i as i32 / 2, i as i32 % 2 * 6, 6, &hint);
    }
    // Build custom sizes without teaching the user operators or byte conversions.
    place(child("BUTTON", OPS[0], 0, SIZE_OP), 21, 0, 2, "size:1mb..10mb / size:>1mb / size:<1mb");
    for (id, x, hint) in [(AMOUNT, 2, "첫 값"), (RANGE_END, 6, "끝 값")] {
        let edit = child("EDIT", "", WS_BORDER | ES_NUMBER as u32 | ES_AUTOHSCROLL as u32, id);
        watch_edit(edit);
        SendMessageW(edit, EM_SETCUEBANNER, 1, w(hint).as_ptr() as isize);
        place(edit, 21, x, 3, "size:1mb..10mb");
    }
    place(child("STATIC", " ~", 0, 669), 21, 5, 1, "size:1mb..10mb");
    place(child("BUTTON", UNITS[0], 0, UNIT), 21, 9, 1, "b / kb / mb / gb");
    place(child("BUTTON", "넣기", 0, 670), 21, 10, 2, "size:1mb..10mb");
    out
}

pub unsafe fn layout(u: &Ui, x: i32, y: i32, width: i32, height: i32) {
    let step = (height / 22).min(scale(u, font_px(u) + 13));
    for c in &u.panel {
        let unit = width / 12;
        MoveWindow(c.hwnd, x + c.x * unit, y + c.row * step, (c.width * unit - 2).max(0), (step - 1).max(0), 1);
        ShowWindow(c.hwnd, if width > 0 { SW_SHOWNA } else { SW_HIDE });
    }
}

pub unsafe fn sync(u: &Ui, s: &Settings) {
    let check = |id: usize, b: bool| {
        SendMessageW(GetDlgItem(u.hwnd, id as i32), BM_SETCHECK, b as usize, 0);
    };
    for (id, on) in [(PATHS, s.paths), (BODY, u.body.get()), (EXACT, s.exact)] {
        check(id, on)
    }
    for (base, len, value) in [(KIND, 3, s.kind), (DATE, 8, s.date), (SIZE_ID, 4, s.size)] {
        for i in 0..len {
            check(base + i, i == value)
        }
    }
    let mode =
        s.paths || s.exact || s.kind != 0 || u.body.get() || GetWindowTextLengthW(GetDlgItem(u.hwnd, OMIT as i32)) > 0;
    for (i, (name, on)) in
        [("검색 방식", mode), ("파일 종류", s.filters != 0), ("수정한 날짜", s.date != 0), ("크기", s.size != 0)]
            .into_iter()
            .enumerate()
    {
        let title = if on { format!("● {name}") } else { name.into() };
        SetWindowTextW(GetDlgItem(u.hwnd, (HEAD + i) as i32), w(&title).as_ptr());
    }
}

pub fn restrictions(u: &Ui, s: &Settings) -> String {
    let mut text = String::new();
    let omit = unsafe { control_text(GetDlgItem(u.hwnd, OMIT as i32)) };
    for word in omit.split_whitespace() {
        text.push_str(" !");
        text.push_str(word)
    }
    if s.date == 5 {
        text.push_str(&format!(" dm:{}..{}", s.start, s.end))
    } else if s.date != 0 {
        text.push_str(&format!(" dm:{}", DATES[s.date]))
    }
    if s.size != 0 {
        text.push_str(&format!(" size:{}", SIZES[s.size]))
    }
    text.push(' ');
    text
}

pub unsafe fn command(u: &Ui, id: usize, code: u32) {
    if id == OMIT {
        if code == EN_CHANGE {
            sync(u, &u.settings.borrow());
            run_search(u, true)
        }
        return;
    }
    if code != 0 {
        return;
    }
    let control = |id: usize| GetDlgItem(u.hwnd, id as i32);
    if id == UNIT || id == SIZE_OP {
        let choices: &[&str] = if id == UNIT { &UNITS } else { &OPS };
        let menu = CreatePopupMenu();
        for (i, label) in choices.iter().enumerate() {
            AppendMenuW(menu, MF_STRING, i + 1, w(label).as_ptr());
        }
        let mut rect: RECT = std::mem::zeroed();
        GetWindowRect(control(id), &mut rect);
        let choice = popup_menu(menu, TPM_RETURNCMD, rect.left, rect.bottom, u.hwnd);
        DestroyMenu(menu);
        if choice > 0 {
            SetWindowTextW(control(id), w(choices[choice as usize - 1]).as_ptr());
            if id == SIZE_OP {
                EnableWindow(control(RANGE_END), (choice == 1) as i32);
            }
        }
        return;
    }
    if id == 670 {
        let value = |id| control_text(control(id));
        let unit = value(UNIT);
        let first = value(AMOUNT);
        let last = value(RANGE_END);
        let op = value(SIZE_OP);
        if first.is_empty() {
            SetFocus(control(AMOUNT));
            return;
        }
        if op == OPS[0] && last.is_empty() {
            SetFocus(control(RANGE_END));
            return;
        }
        let expr = match op.as_str() {
            "초과" => format!(">{first}{unit}"),
            "미만" => format!("<{first}{unit}"),
            _ => format!("{first}{unit}..{last}{unit}"),
        };
        SetFocus(u.edit);
        SendMessageW(u.edit, EM_REPLACESEL, 1, w(&format!(" size:{expr} ")).as_ptr() as isize);
        return;
    }
    if (INSERT..INSERT + SYMBOLS.len()).contains(&id) {
        SetFocus(u.edit);
        SendMessageW(u.edit, EM_REPLACESEL, 1, w(SYMBOLS[id - INSERT]).as_ptr() as isize);
        return;
    }
    let date = |id: usize| {
        let mut st: SYSTEMTIME = std::mem::zeroed();
        SendMessageW(GetDlgItem(u.hwnd, id as i32), DTM_GETSYSTEMTIME, 0, &mut st as *mut _ as isize);
        format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay)
    };
    {
        let mut s = u.settings.borrow_mut();
        match id {
            PATHS => s.paths = !s.paths,
            EXACT => s.exact = !s.exact,
            BODY => u.body.set(!u.body.get()),
            DATE..=617 => s.date = id - DATE,
            SIZE_ID..=623 => s.size = id - SIZE_ID,
            FROM | TO => s.date = 5,
            RESET => {
                s.filters = 0;
                s.size = 0;
                s.date = 0;
                s.paths = false;
                s.exact = false;
                s.kind = 0;
                u.body.set(false);
            }
            _ => return,
        }
        if s.date == 5 {
            s.start = date(FROM);
            s.end = date(TO)
        }
        save_settings(u, &s);
    }
    if id == RESET {
        SetWindowTextW(GetDlgItem(u.hwnd, OMIT as i32), w("").as_ptr());
    }
    sync_controls(u);
    run_search(u, true);
}
