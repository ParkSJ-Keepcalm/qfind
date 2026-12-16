use super::*;
use qfind_core::search::Index;
use std::{
    collections::{HashMap, HashSet},
    fs,
    time::SystemTime,
};

#[derive(Clone, Default)]
pub struct Opens {
    entries: HashMap<String, (u64, u64)>,
    // Avoid constructing paths for names that have never been opened.
    names: HashSet<String>,
}

fn file() -> std::path::PathBuf {
    settings::app_dir().join("opens.dat")
}

impl Opens {
    pub fn load() -> Self {
        let mut out = Self::default();
        if let Ok(text) = fs::read_to_string(file()) {
            for line in text.lines().take(2000) {
                let mut fields = line.splitn(3, '\t');
                if let (Some(n), Some(t), Some(p)) = (fields.next(), fields.next(), fields.next()) {
                    if let (Ok(n), Ok(t)) = (n.parse(), t.parse()) {
                        out.entries.insert(p.into(), (n, t));
                    }
                }
            }
        }
        out.refresh_names();
        out
    }
    fn refresh_names(&mut self) {
        self.names = self.entries.keys().filter_map(|p| p.rsplit('\\').next().map(str::to_owned)).collect();
    }
    fn bump(&mut self, path: String, time: u64) {
        self.names.insert(path.rsplit('\\').next().unwrap().into());
        let e = self.entries.entry(path).or_default();
        *e = (e.0.saturating_add(1), time);
        if self.entries.len() > 2000 {
            let key = self.entries.iter().min_by_key(|(_, v)| **v).unwrap().0.clone();
            self.entries.remove(&key);
            self.refresh_names();
        }
    }
    pub fn record(&mut self, path: String) {
        self.bump(path, SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs());
    }
    pub fn save(&self) {
        let mut text = String::new();
        use std::fmt::Write;
        for (p, (n, t)) in &self.entries {
            let _ = writeln!(text, "{n}\t{t}\t{p}");
        }
        let _ = fs::create_dir_all(settings::app_dir());
        let tmp = file().with_extension("tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(tmp, file());
        }
    }
    pub fn remove_file() -> bool {
        match fs::remove_file(file()) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }
    pub fn rank(&self, index: &Index, hits: &mut [Hit], poll: impl Fn()) {
        if self.entries.is_empty() {
            return;
        }
        let n = hits.len().min(2000);
        hits[..n].sort_by_cached_key(|h| {
            poll();
            let path = index
                .seg(h.drive())
                .filter(|s| s.with_display_name(h.idx(), |name| self.names.contains(name)))
                .and_then(|s| s.display_path(h.idx()));
            std::cmp::Reverse(path.and_then(|p| self.entries.get(&p).copied()).unwrap_or_default())
        });
    }
}
#[test]
fn bounded() {
    let mut o = Opens::default();
    o.bump("first".into(), 0);
    o.bump("first".into(), 1);
    for i in 0..2000 {
        o.bump(i.to_string(), i)
    }
    assert_eq!(o.entries.len(), 2000);
    assert_eq!(o.entries["first"].0, 2);
    assert!(!o.entries.contains_key("0"));
}

#[test]
fn ranking() {
    use qfind_core::segment::{Segment, NONE};
    let mut s = Segment::new(2);
    let mut hits = vec![];
    let mut opens = Opens::default();
    for (i, name) in ["a", "b", "c", "d"].into_iter().enumerate() {
        let id = s.push(name, NONE, 0, 1, 0).unwrap();
        hits.push(Hit::new(2, id).unwrap());
        for _ in 0..[0, 1, 0, 2][i] {
            opens.bump(s.display_path(id).unwrap(), 1)
        }
    }
    let mut index = Index::default();
    index.put(s);
    opens.rank(&index, &mut hits, || {});
    assert_eq!(hits.iter().map(|h| h.idx()).collect::<Vec<_>>(), [3, 1, 0, 2]);
}
