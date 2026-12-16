//! Settings in %APPDATA%\qfind\settings.ini (plain key=value, UTF-8).

use qfind_core::query::ChosungRule;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Settings {
    pub chosung: ChosungRule,
    /// Drives the user switched off (bit n = drive n). Stored as "off" so a
    /// newly attached drive is searched by default.
    pub drives_off: u32,
    pub kind: usize,
    pub font: usize,
    pub spacious: bool,
    pub hidden: usize,
    pub panel: bool,
    pub highlight: bool,
    pub history: bool,
    pub filters: usize,
    pub sort: usize,
    pub descending: bool,
    pub widths: [i32; 5],
    pub window: [i32; 4],
    /// Minutes between full cloud rescans.
    pub cloud_minutes: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            chosung: ChosungRule::Anywhere,
            drives_off: 0,
            cloud_minutes: 30,
            kind: 0,
            font: 1,
            spacious: false,
            hidden: 0,
            panel: true,
            highlight: true,
            history: true,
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
                "cloud_minutes" => s.cloud_minutes = v.parse().unwrap_or(30).clamp(1, 24 * 60),
                "kind" => s.kind = v.parse().unwrap_or(s.kind),
                "font" => s.font = v.parse().unwrap_or(s.font),
                "spacious" => s.spacious = v.parse().unwrap_or(s.spacious),
                "hidden" => s.hidden = v.parse().unwrap_or(s.hidden),
                "highlight" => s.highlight = v.parse().unwrap_or(s.highlight),
                "history" => s.history = v.parse().unwrap_or(s.history),
                "panel" => s.panel = v.parse().unwrap_or(s.panel),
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
        let _ = writeln!(text, "kind={}", self.kind);
        let _ = writeln!(text, "font={}", self.font);
        let _ = writeln!(text, "spacious={}", self.spacious);
        let _ = writeln!(text, "hidden={}", self.hidden);
        let _ = writeln!(text, "highlight={}", self.highlight);
        let _ = writeln!(text, "history={}", self.history);
        let _ = writeln!(text, "panel={}", self.panel);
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
    assert_eq!(s.font, 2);
    assert_eq!(s.widths, Settings::default().widths);
    s.window = [-1200, 10, -200, 750];
    s.filters = 535;
    s.sort = 4;
    s.spacious = true;
    s.descending = true;
    s.hidden = 6;
    s.highlight = false;
    s.history = false;
    let encoded = s.encode();
    assert_eq!(Settings::parse(&encoded).encode(), encoded);
}
