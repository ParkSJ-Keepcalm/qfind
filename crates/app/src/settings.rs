//! Settings in %APPDATA%\qfind\settings.ini (plain key=value, UTF-8).

use qfind_core::query::ChosungRule;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Settings {
    pub chosung: ChosungRule,
    /// Drives the user switched off (bit n = drive n). Stored as "off" so a
    /// newly attached drive is searched by default.
    pub drives_off: u32,
    pub date: usize,
    pub size: usize,
    pub start: String,
    pub end: String,
    pub paths: bool,
    pub exact: bool,
    pub top: bool,
    pub frequent: bool,
    pub kind: usize,
    pub font: usize,
    pub spacious: bool,
    pub hidden: usize,
    pub panel: bool,
    pub preview: bool,
    pub highlight: bool,
    pub history: bool,
    pub explorer_tabs: bool,
    pub filters: usize,
    pub sort: usize,
    pub descending: bool,
    pub widths: [i32; 5],
    pub window: [i32; 4],
    /// Recursive change watch on cloud drives. Off by default since 0.2.1:
    /// on a 600k-item Google Drive it coincided with a whole-PC freeze.
    /// Stored as `cloud_live2` so a `cloud_live=true` saved by 0.2.0 is ignored.
    pub cloud_live: bool,
    /// Minutes between full cloud rescans.
    pub cloud_minutes: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            chosung: ChosungRule::Anywhere,
            drives_off: 0,
            cloud_live: false,
            cloud_minutes: 30,
            date: 0,
            size: 0,
            start: String::new(),
            end: String::new(),
            paths: false,
            exact: false,
            top: false,
            frequent: true,
            kind: 0,
            font: 1,
            spacious: false,
            hidden: 0,
            panel: true,
            preview: false,
            highlight: true,
            history: true,
            explorer_tabs: true,
            filters: 0,
            sort: 0,
            descending: false,
            widths: [260, 315, 130, 90, 150],
            window: [0; 4],
        }
    }
}

pub fn app_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("qfind")
}

pub fn path() -> PathBuf {
    app_dir().join("settings.ini")
}

impl Settings {
    pub fn load() -> Settings {
        std::fs::read_to_string(path()).map(|text| Self::parse(&text)).unwrap_or_default()
    }

    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "chosung" => {
                    s.chosung = match v {
                        "B" => ChosungRule::WordStart,
                        "C" => ChosungRule::ShortAtWordStart,
                        _ => ChosungRule::Anywhere,
                    }
                }
                "drives_off" => s.drives_off = v.parse().unwrap_or(0),
                "cloud_live2" => s.cloud_live = v.parse().unwrap_or(false),
                "cloud_minutes" => s.cloud_minutes = v.parse().unwrap_or(30).clamp(1, 24 * 60),
                "date" => s.date = v.parse().unwrap_or(s.date),
                "size" => s.size = v.parse().unwrap_or(s.size),
                "start" => s.start = v.parse().unwrap_or(s.start),
                "end" => s.end = v.parse().unwrap_or(s.end),
                "paths" => s.paths = v.parse().unwrap_or(s.paths),
                "exact" => s.exact = v.parse().unwrap_or(s.exact),
                "top" => s.top = v.parse().unwrap_or(s.top),
                "frequent" => s.frequent = v.parse().unwrap_or(s.frequent),
                "kind" => s.kind = v.parse().unwrap_or(s.kind),
                "font" => s.font = v.parse().unwrap_or(s.font),
                "spacious" => s.spacious = v.parse().unwrap_or(s.spacious),
                "hidden" => s.hidden = v.parse().unwrap_or(s.hidden),
                "highlight" => s.highlight = v.parse().unwrap_or(s.highlight),
                "history" => s.history = v.parse().unwrap_or(s.history),
                "explorer_tabs" => s.explorer_tabs = v.parse().unwrap_or(s.explorer_tabs),
                "panel" => s.panel = v.parse().unwrap_or(s.panel),
                "preview" => s.preview = v.parse().unwrap_or(s.preview),
                "filters" => s.filters = v.parse().unwrap_or(s.filters),
                "sort" => s.sort = v.parse().unwrap_or(s.sort),
                "descending" => s.descending = v.parse().unwrap_or(s.descending),
                "widths" => {
                    if let Some(a) = numbers(v) {
                        if a.iter().all(|x| (16..=10000).contains(x)) {
                            s.widths = a;
                        }
                    }
                }
                "window" => {
                    if let Some(a) = numbers(v) {
                        s.window = a;
                    }
                }
                _ => {}
            }
        }
        s.date = s.date.min(7);
        s.size = s.size.min(3);
        s.kind = s.kind.min(2);
        s.font = s.font.min(2);
        s.sort = s.sort.min(4);
        s.filters &= 1023;
        s.hidden &= 30;
        s
    }

    fn encode(&self) -> String {
        let rule = match self.chosung {
            ChosungRule::Anywhere => "A",
            ChosungRule::WordStart => "B",
            ChosungRule::ShortAtWordStart => "C",
        };
        let mut text = format!(
            "# qfind settings\nchosung={rule}\ndrives_off={}\ncloud_minutes={}\n",
            self.drives_off, self.cloud_minutes
        );
        use std::fmt::Write;
        let _ = writeln!(text, "cloud_live2={}", self.cloud_live);
        let _ = writeln!(text, "date={}", self.date);
        let _ = writeln!(text, "size={}", self.size);
        let _ = writeln!(text, "start={}", self.start);
        let _ = writeln!(text, "end={}", self.end);
        let _ = writeln!(text, "paths={}", self.paths);
        let _ = writeln!(text, "exact={}", self.exact);
        let _ = writeln!(text, "top={}", self.top);
        let _ = writeln!(text, "frequent={}", self.frequent);
        let _ = writeln!(text, "kind={}", self.kind);
        let _ = writeln!(text, "font={}", self.font);
        let _ = writeln!(text, "spacious={}", self.spacious);
        let _ = writeln!(text, "hidden={}", self.hidden);
        let _ = writeln!(text, "highlight={}", self.highlight);
        let _ = writeln!(text, "history={}", self.history);
        let _ = writeln!(text, "explorer_tabs={}", self.explorer_tabs);
        let _ = writeln!(text, "panel={}", self.panel);
        let _ = writeln!(text, "preview={}", self.preview);
        let _ = writeln!(text, "filters={}", self.filters);
        let _ = writeln!(text, "sort={}", self.sort);
        let _ = writeln!(text, "descending={}", self.descending);
        for (key, values) in [("widths", &self.widths[..]), ("window", &self.window[..])] {
            let _ = writeln!(text, "{key}={}", values.iter().map(i32::to_string).collect::<Vec<_>>().join(","));
        }
        text
    }
    pub fn save(&self) {
        let text = self.encode();
        let _ = std::fs::create_dir_all(app_dir());
        let tmp = path().with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path());
        }
    }
}

fn numbers<const N: usize>(v: &str) -> Option<[i32; N]> {
    v.split(',').map(str::parse).collect::<Result<Vec<_>, _>>().ok()?.try_into().ok()
}

#[test]
fn settings_round_trip() {
    let mut s = Settings::parse("unknown=미래 설정\nchosung=C\ncloud_minutes=15\nfont=999\nwidths=1,2");
    assert_eq!(s.cloud_minutes, 15);
    assert!(!s.cloud_live);
    assert!(!s.preview);
    assert!(!Settings::parse("preview=invalid").preview);
    assert!(s.explorer_tabs);
    assert!(Settings::parse("explorer_tabs=invalid").explorer_tabs);
    // A value saved by 0.2.0 must not switch the watch back on.
    assert!(!Settings::parse("cloud_live=true").cloud_live);
    assert!(Settings::parse("cloud_live2=true").cloud_live);
    s.cloud_live = true;
    assert_eq!(s.font, 2);
    assert_eq!(s.widths, Settings::default().widths);
    s.window = [-1200, 10, -200, 750];
    s.filters = 535;
    s.date = 5;
    s.start = "2026-12-01".into();
    s.end = "2026-12-16".into();
    s.size = 2;
    s.paths = true;
    s.exact = true;
    s.frequent = false;
    s.top = true;
    s.sort = 4;
    s.spacious = true;
    s.descending = true;
    s.hidden = 6;
    s.highlight = false;
    s.history = false;
    s.explorer_tabs = false;
    s.preview = true;
    let encoded = s.encode();
    assert!(Settings::parse(&encoded).preview);
    assert!(!Settings::parse(&encoded).explorer_tabs);
    assert_eq!(Settings::parse(&encoded).encode(), encoded);
}
