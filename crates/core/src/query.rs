//! Query parsing and per-item matching (design §7).
//!
//! Syntax: space-separated terms are ANDed. `!term` excludes, `ext:pdf;hwp`
//! filters by extension (`!ext:tmp` excludes), a term containing `\` matches
//! the full path, `folder:` / `file:` restrict the item type (`!folder:`
//! = files only). A quoted term is always literal: `"!필독"` finds names
//! containing "!필독". A term with an initial consonant (ㄱ..ㅎ) is matched
//! against the chosung shadow, so "ㄱㅈ", "가ㅈ" and "ㄱㅈ 12ㅇ" all work.
//!
//! The last term, while the user is still typing it, also accepts names in
//! which its final syllable is only the start of what the IME is composing:
//! "하" finds 학교, "갖" finds 가정, "읽" finds 일기.

use crate::segment::Segment;
use crate::text::{chosung_of, chosung_shadow, decompose, fold, is_chosung_jamo, is_syllable, split_final};
use memchr::memmem::Finder;

/// Where a chosung match may start (setting; default `Anywhere`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChosungRule {
    /// Anywhere in the name: finds ㄱㅈ inside 학교가정통신문. Most results.
    #[default]
    Anywhere,
    /// Only at the start of the name or after a non-Hangul character such as
    /// a space, `_`, `-`, `.` or a digit. Fewest results.
    WordStart,
    /// Word start for pure-consonant terms of 1-2 letters (the noisy ones),
    /// anywhere for longer or mixed terms.
    ShortAtWordStart,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SearchOptions {
    pub chosung_rule: ChosungRule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Any,
    FilesOnly,
    FoldersOnly,
}

pub struct Query {
    pub raw: String,
    terms: Vec<Term>,
    groups: Vec<Vec<(bool, Test)>>,
    pub kind: Kind,
}

pub(crate) enum Simple<'a> {
    Name(&'a Pattern),
    Ext(&'a [u8]),
    Range(bool, &'a Bounds),
}

struct Term {
    negate: bool,
    on_path: bool,
    pat: Pattern,
}

pub struct Pattern {
    folded: Vec<u8>,
    finder: Finder<'static>,
    /// Present when the term has an initial consonant.
    chosung: Option<Chosung>,
    /// Present for the term being typed when it ends in a syllable.
    composing: Option<Box<Composing>>,
}

struct Chosung {
    /// The term with each syllable replaced by its initial consonant.
    finder: Finder<'static>,
    /// Byte offsets (within the term) of syllables that must match exactly.
    syllables: Vec<usize>,
    rule: ChosungRule,
    /// Only initial consonants, and at most two of them ("ㄱ", "ㄱㅈ").
    short: bool,
}

/// The term minus its last syllable, plus that syllable's parts.
struct Composing {
    prefix: Option<Pattern>,
    cho: u32,
    jung: u32,
    jong: u32,
}

/// The 3-byte character (syllable or compatibility jamo) at `pos`, if any.
#[inline]
fn char3_at(bytes: &[u8], pos: usize) -> Option<char> {
    let b = bytes.get(pos..pos + 3)?;
    std::str::from_utf8(b).ok()?.chars().next()
}

/// A chosung hit starts a word when nothing precedes it or the preceding
/// character is not Hangul (in the shadow every Hangul char is a jamo).
fn at_word_start(shadow: &[u8], pos: usize) -> bool {
    if pos == 0 || shadow[pos - 1] < 0x80 {
        return true;
    }
    !matches!(pos.checked_sub(3).and_then(|p| char3_at(shadow, p)), Some('\u{3131}'..='\u{318E}'))
}

fn accept_chosung_hit(ch: &Chosung, shadow: &[u8], pos: usize) -> bool {
    match ch.rule {
        ChosungRule::Anywhere => true,
        ChosungRule::WordStart => at_word_start(shadow, pos),
        ChosungRule::ShortAtWordStart => !ch.short || at_word_start(shadow, pos),
    }
}

impl Pattern {
    pub fn new(term: &str, rule: ChosungRule, composing: bool) -> Pattern {
        let folded = fold(term);
        let chosung = folded.chars().any(is_chosung_jamo).then(|| {
            let shadow: String = folded.chars().map(chosung_of).collect();
            let syllables = folded.char_indices().filter(|&(_, c)| is_syllable(c)).map(|(i, _)| i).collect();
            let short = folded.chars().all(is_chosung_jamo) && folded.chars().count() <= 2;
            Chosung { finder: Finder::new(shadow.as_bytes()).into_owned(), syllables, rule, short }
        });
        let composing = if composing { Composing::new(&folded, rule) } else { None };
        let bytes = folded.into_bytes();
        Pattern { finder: Finder::new(&bytes).into_owned(), folded: bytes, chosung, composing }
    }

    pub fn len(&self) -> usize {
        self.folded.len()
    }

    pub fn is_empty(&self) -> bool {
        self.folded.is_empty()
    }

    /// Does the pattern occur in `folded` (with its same-length `shadow`)?
    pub fn matches(&self, folded: &[u8], shadow: &[u8]) -> bool {
        self.any_hit(folded, shadow, |_| true) || self.composing.as_ref().is_some_and(|c| c.matches(folded, shadow))
    }

    pub fn matches_item(&self, seg: &Segment, idx: u32) -> bool {
        let folded = seg.folded(idx);
        if self.chosung.is_none() && self.composing.is_none() {
            return self.finder.find(folded).is_some();
        }
        self.matches(folded, seg.shadow_with_name(idx, folded))
    }

    /// Call `f` with each start position of an exact hit until it returns true.
    fn any_hit(&self, folded: &[u8], shadow: &[u8], mut f: impl FnMut(usize) -> bool) -> bool {
        let Some(ch) = &self.chosung else {
            return self.finder.find_iter(folded).any(f);
        };
        let mut start = 0;
        while let Some(rel) = ch.finder.find(&shadow[start..]) {
            let pos = start + rel;
            // A shadow hit already proves every consonant and every
            // non-Hangul character; only syllables typed in full must be
            // checked against the real name. Both are 3 bytes in UTF-8.
            let syllables_ok = ch.syllables.iter().all(|&k| folded[pos + k..pos + k + 3] == self.folded[k..k + 3]);
            if syllables_ok && accept_chosung_hit(ch, shadow, pos) && f(pos) {
                return true;
            }
            start = pos + 1;
        }
        false
    }
}

impl Composing {
    fn new(folded: &str, rule: ChosungRule) -> Option<Box<Composing>> {
        let last = folded.chars().next_back()?;
        let (cho, jung, jong) = decompose(last)?;
        let head = &folded[..folded.len() - last.len_utf8()];
        let prefix = (!head.is_empty()).then(|| Pattern::new(head, rule, false));
        Some(Box::new(Composing { prefix, cho, jung, jong }))
    }

    fn matches(&self, folded: &[u8], shadow: &[u8]) -> bool {
        let syllable_fits = |e: usize| -> bool {
            let Some((cho, jung, jong)) = char3_at(folded, e).and_then(decompose) else {
                return false;
            };
            if (cho, jung) != (self.cho, self.jung) {
                return false;
            }
            match split_final(self.jong) {
                // "하": any syllable 하, 학, 한, ...
                None => true,
                // "갖" -> 가 + ㅈ..., "읽" -> 일 + ㄱ...
                Some((keep, next)) => jong == keep && char3_at(shadow, e + 3) == Some(next),
            }
        };
        match &self.prefix {
            Some(p) => p.any_hit(folded, shadow, |pos| syllable_fits(pos + p.len())),
            None => (0..folded.len().saturating_sub(2)).any(syllable_fits),
        }
    }
}

impl Query {
    pub fn parse(raw: &str) -> Query {
        Query::parse_with(raw, SearchOptions::default())
    }

    pub fn parse_with(raw: &str, opts: SearchOptions) -> Query {
        Self::with_modes(raw, opts, false, false)
    }

    pub fn with_modes(raw: &str, opts: SearchOptions, path: bool, exact: bool) -> Self {
        let mut q = Self { raw: raw.into(), terms: vec![], groups: vec![], kind: Kind::Any };
        q.add(raw, opts, path, exact);
        q
    }

    /// Parse separate inputs independently so a trailing pipe or open quote
    /// in the edit cannot swallow a panel restriction.
    pub fn add(&mut self, raw: &str, opts: SearchOptions, path: bool, exact: bool) {
        let tokens = tokenize(raw);
        let mut group = Vec::new();
        for (i, (token, quoted)) in tokens.iter().enumerate() {
            if token == "|" && !quoted {
                continue;
            }
            let (neg, body) = match token.strip_prefix('!') {
                Some(rest) if !quoted && !rest.is_empty() => (true, rest),
                _ => (false, token.as_str()),
            };
            let last = i + 1 == tokens.len() && !raw.ends_with(char::is_whitespace);
            let test = if !quoted { special(&fold(body)) } else { None };
            let test = test.unwrap_or_else(|| {
                let on_path = path || body.contains('\\');
                let mut pat = Pattern::new(body, opts.chosung_rule, last && !neg && !on_path && !quoted && !exact);
                if *quoted || exact {
                    pat.chosung = None
                }
                Test::Word(Box::new(Term { negate: neg, on_path, pat }))
            });
            group.push((neg, test));
            if !tokens.get(i + 1).is_some_and(|(s, q)| s == "|" && !q) {
                self.finish(&mut group);
            }
        }
        self.finish(&mut group);
        self.terms.sort_by_key(|t| (t.on_path, t.negate, std::cmp::Reverse(t.pat.len())));
    }

    fn finish(&mut self, group: &mut Vec<(bool, Test)>) {
        if group.len() == 1 {
            match group.pop().unwrap() {
                (_, Test::Word(t)) => {
                    self.terms.push(*t);
                    return;
                }
                (neg, Test::Dir(dir)) if self.kind == Kind::Any => {
                    self.kind = if dir != neg { Kind::FoldersOnly } else { Kind::FilesOnly };
                    return;
                }
                other => group.push(other),
            }
        }
        if !group.is_empty() {
            self.groups.push(std::mem::take(group))
        }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.groups.is_empty() && self.kind == Kind::Any
    }

    pub(crate) fn simple(&self) -> Option<Simple<'_>> {
        if self.kind != Kind::Any { return None; }
        match (self.terms.as_slice(), self.groups.as_slice()) {
            ([t], []) if !t.negate && !t.on_path => Some(Simple::Name(&t.pat)),
            ([], [group]) => match group.as_slice() {
                [(false, Test::Ext(es))] if es.len() == 1 => Some(Simple::Ext(&es[0])),
                [(false, Test::Range(date, bounds))] => Some(Simple::Range(*date, bounds)),
                _ => None,
            },
            _ => None,
        }
    }

    #[inline]
    pub fn matches(&self, seg: &Segment, idx: u32) -> bool {
        if self.kind != Kind::Any && (self.kind == Kind::FoldersOnly) != seg.is_dir(idx) {
            return false;
        }
        if !self.groups.is_empty() && !self.matches_groups(seg, idx) {
            return false;
        }
        let mut path = None;
        self.terms.iter().all(|t| t.matches(seg, idx, &mut path) != t.negate)
    }

    fn matches_groups(&self, s: &Segment, i: u32) -> bool {
        let mut path = None;
        self.groups.iter().all(|g| {
            g.iter().any(|(neg, test)| {
                let hit = match test {
                    Test::Word(t) => t.matches(s, i, &mut path),
                    Test::Dir(d) => s.is_dir(i) == *d,
                    Test::Ext(es) => es.is_empty() || (!s.is_dir(i) && es.iter().any(|e| s.folded(i).ends_with(e))),
                    Test::Glob(p) => glob(p, std::str::from_utf8(s.folded(i)).unwrap_or_default()),
                    Test::Range(date, r) => {
                        let v = if *date { s.mtime(i) as u64 } else { s.size(i) };
                        if v == 0 {
                            return false;
                        }
                        r.contains(&v)
                    }
                };
                hit != *neg
            })
        })
    }
}

type CachedPath = Option<Option<(String, Option<String>)>>;
impl Term {
    #[inline]
    fn matches(&self, s: &Segment, i: u32, path: &mut CachedPath) -> bool {
        if !self.on_path {
            return self.pat.matches_item(s, i);
        }
        path.get_or_insert_with(|| {
            s.folded_path(i).map(|p| {
                let sh = chosung_shadow(&p);
                (p, sh)
            })
        })
        .as_ref()
        .is_some_and(|(p, sh)| self.pat.matches(p.as_bytes(), sh.as_deref().unwrap_or(p).as_bytes()))
    }
}

type Bounds = std::ops::RangeInclusive<u64>;
enum Test {
    Word(Box<Term>),
    Dir(bool),
    Ext(Vec<Vec<u8>>),
    Glob(Vec<char>),
    Range(bool, Bounds),
}

fn special(s: &str) -> Option<Test> {
    match s {
        "folder:" => return Some(Test::Dir(true)),
        "file:" => return Some(Test::Dir(false)),
        _ => {}
    }
    if let Some(list) = s.strip_prefix("ext:") {
        return Some(Test::Ext(
            list.split([';', ','])
                .map(|e| e.trim_start_matches('.'))
                .filter(|e| !e.is_empty())
                .map(|e| format!(".{e}").into_bytes())
                .collect(),
        ));
    }
    if let Some(ext) = s.strip_prefix("*.").filter(|e| !e.is_empty() && !e.contains(['*', '?', '.'])) {
        return Some(Test::Ext(vec![format!(".{ext}").into_bytes()]));
    }
    if s.contains(['*', '?']) {
        return Some(Test::Glob(s.chars().collect()));
    }
    let (key, val) = s.split_once(':')?;
    match key {
        "dm" | "datemodified" | "date-modified" => dates(val).map(|r| Test::Range(true, r)),
        "size" => sizes(val).map(|r| Test::Range(false, r)),
        _ => None,
    }
}

// Backtrack only to the most recent star. Advance by Unicode scalar,
// so '?' consumes one Korean syllable, not one UTF-8 byte.
fn glob(p: &[char], mut name: &str) -> bool {
    let mut j = 0;
    let mut star = None;
    while let Some(c) = name.chars().next() {
        match p.get(j) {
            Some('*') => {
                j += 1;
                star = Some((j, name))
            }
            Some(&t) if t == '?' || t == c => {
                j += 1;
                name = &name[c.len_utf8()..]
            }
            _ => {
                let Some((next, rest)) = star else { return false };
                j = next;
                name = &rest[rest.chars().next().unwrap().len_utf8()..];
                star = Some((j, name))
            }
        }
    }
    p[j..].iter().all(|&c| c == '*')
}

fn sizes(s: &str) -> Option<Bounds> {
    fn bytes(s: &str) -> Option<u64> {
        let (n, u) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
        n.parse::<u64>().ok()?.checked_mul(match u {
            "" | "b" => 1,
            "kb" => 1 << 10,
            "mb" => 1 << 20,
            "gb" => 1 << 30,
            _ => return None,
        })
    }
    if let Some((a, b)) = s.split_once("..") {
        return Some(bytes(a)?..=bytes(b)?);
    }
    if let Some(x) = s.strip_prefix(">=") {
        return Some(bytes(x)?..=u64::MAX);
    }
    if let Some(x) = s.strip_prefix('>') {
        return Some(bytes(x)?.checked_add(1)?..=u64::MAX);
    }
    if let Some(x) = s.strip_prefix('<') {
        return Some(0..=bytes(x)?.saturating_sub(1));
    }
    Some(bytes(s)?..=bytes(s)?)
}

fn dates(s: &str) -> Option<Bounds> {
    use chrono::{Datelike, Days, Local, NaiveDate, TimeZone};
    let today = Local::now().date_naive();
    let (a, b) = match s {
        "today" => (today, today),
        "yesterday" => {
            let d = today.pred_opt()?;
            (d, d)
        }
        "last7days" => (today.checked_sub_days(Days::new(6))?, today),
        "thisweek" => {
            let d = today.checked_sub_days(Days::new(today.weekday().num_days_from_monday().into()))?;
            (d, d.checked_add_days(Days::new(6))?)
        }
        "thismonth" => {
            let d = today.with_day(1)?;
            (d, d.checked_add_months(chrono::Months::new(1))?.pred_opt()?)
        }
        "thisyear" => (today.with_ordinal(1)?, NaiveDate::from_ymd_opt(today.year(), 12, 31)?),
        _ => {
            let (a, b) = s.split_once("..").unwrap_or((s, s));
            (a.parse().ok()?, b.parse().ok()?)
        }
    };
    let midnight =
        |d: NaiveDate| Some(Local.from_local_datetime(&d.and_hms_opt(0, 0, 0)?).earliest()?.timestamp().max(0) as u64);
    Some(midnight(a)?..=midnight(b.succ_opt()?)?.saturating_sub(1))
}

/// A name alternative can satisfy this OR group without opening a document.
#[derive(Debug, PartialEq)]
pub struct BodyGroup {
    pub names: String,
    pub words: Vec<String>,
}

/// Convert only ordinary word groups to body searches. Keep operators,
/// exclusions, paths and wildcard expressions in the name query.
pub fn body_words(raw: &str, all: bool) -> (String, Vec<BodyGroup>) {
    let mut rest = vec![];
    let mut words = vec![];
    let mut group = vec![];
    let mut join = false;
    for (word, quoted) in tokenize(raw) {
        if !quoted && word == "|" {
            join = true;
            continue;
        }
        if !join && !group.is_empty() {
            words.push(std::mem::take(&mut group))
        }
        group.push((word, quoted));
        join = false;
    }
    if !group.is_empty() {
        words.push(group)
    }
    let mut needles = vec![];
    for g in words {
        let mut body = vec![];
        let mut names = vec![];
        for (s, quoted) in g {
            let folded = fold(&s);
            let prefix =
                if quoted { None } else { folded.strip_prefix("content:").or_else(|| folded.strip_prefix("내용:")) };
            if let Some(n) = prefix {
                if !n.is_empty() {
                    body.push(n.to_string())
                }
            } else if all && (quoted || (!s.starts_with('!') && !s.contains('\\') && special(&folded).is_none())) {
                body.push(folded);
            } else {
                names.push(if quoted { format!("\"{s}\"") } else { s });
            }
        }
        let names = names.join("|");
        if !body.is_empty() {
            needles.push(BodyGroup { names, words: body })
        } else if !names.is_empty() {
            rest.push(names)
        }
    }
    (rest.join(" "), needles)
}

/// Split on whitespace outside quotes. The flag says the token had quotes,
/// which makes it literal.
fn tokenize(raw: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut in_quotes, mut had_quotes) = (false, false);
    for c in raw.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                had_quotes = true;
            }
            c if (c.is_whitespace() || c == '|') && !in_quotes => {
                if !cur.is_empty() {
                    out.push((std::mem::take(&mut cur), had_quotes));
                }
                if c == '|' {
                    out.push(("|".into(), false))
                }
                had_quotes = false;
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push((cur, had_quotes));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{flag, NONE};

    const NAMES: [&str; 7] = [
        "가정통신문_12월.hwp",    // 0
        "2026 학교업무 계획.PDF", // 1
        "Report Final.docx",      // 2
        "학교가정통신문.hwp",     // 3
        "일기장.txt",             // 4
        "!필독 공지.hwp",         // 5
        "임시.tmp",               // 6
    ];

    fn hits_with(q: &str, rule: ChosungRule) -> Vec<usize> {
        let mut s = Segment::new(2);
        let docs = s.push("학교문서", NONE, flag::DIR, 0, 0).unwrap();
        let ids: Vec<u32> = NAMES.iter().map(|n| s.push(n, docs, 0, 1, 0).unwrap()).collect();
        let q = Query::parse_with(q, SearchOptions { chosung_rule: rule });
        // Positions in NAMES; the folder itself is reported as 99.
        let mut out: Vec<usize> = (0..ids.len()).filter(|&p| q.matches(&s, ids[p])).collect();
        if q.matches(&s, docs) {
            out.push(99);
        }
        out
    }

    fn hits(q: &str) -> Vec<usize> {
        hits_with(q, ChosungRule::Anywhere)
    }

    #[test]
    fn plain_and_case_insensitive() {
        assert_eq!(hits("report "), vec![2]);
        assert_eq!(hits("REPORT final "), vec![2]);
        assert_eq!(hits("\"t f\" "), vec![2]);
    }

    #[test]
    fn chosung_and_mixed() {
        assert_eq!(hits("ㄱㅈㅌㅅㅁ "), vec![0, 3]);
        assert_eq!(hits("ㄱㅈ 12ㅇ "), vec![0]);
        assert_eq!(hits("가ㅈ "), vec![0, 3]);
        assert_eq!(hits("기ㅈ "), vec![4]);
        assert_eq!(hits("ㅎㄱㅇㅁ "), vec![1]);
    }

    #[test]
    fn chosung_rules() {
        // 학교가정통신문, 일기장: ㄱㅈ starts mid-word. "!필독 공지": after a space.
        assert_eq!(hits_with("ㄱㅈ ", ChosungRule::Anywhere), vec![0, 3, 4, 5]);
        assert_eq!(hits_with("ㄱㅈ ", ChosungRule::WordStart), vec![0, 5]);
        assert_eq!(hits_with("ㄱㅈ ", ChosungRule::ShortAtWordStart), vec![0, 5]);
        assert_eq!(hits_with("ㄱㅈㅌ ", ChosungRule::ShortAtWordStart), vec![0, 3]);
        // After a digit or space counts as a word start.
        assert_eq!(hits_with("ㄱㅎ ", ChosungRule::WordStart), vec![1]);
    }

    #[test]
    fn half_typed_last_syllable() {
        assert_eq!(hits("하"), vec![1, 3, 99]); // 학교...
        assert_eq!(hits("하 "), Vec::<usize>::new()); // finished typing: exact
        assert_eq!(hits("갖"), vec![0, 3]); // on the way to 가정
        assert_eq!(hits("읽"), vec![4]); // on the way to 일기 (ㄺ = ㄹ + ㄱ)
        assert_eq!(hits("학교가저"), vec![3]); // 저 on the way to 정
    }

    #[test]
    fn filters() {
        assert_eq!(hits("ext:pdf"), vec![1]);
        assert_eq!(hits("ext:hwp;docx"), vec![0, 2, 3, 5]);
        assert_eq!(hits("ext:."), (0..7).chain([99]).collect::<Vec<_>>());
        assert_eq!(hits("!학교 file:"), vec![0, 2, 4, 5, 6]);
        assert_eq!(hits("folder:"), vec![99]);
        assert_eq!(hits("!folder: !ext:tmp ext:hwp"), vec![0, 3, 5]);
        assert_eq!(hits("!ext:tmp;hwp;docx;pdf;txt"), vec![99]);
    }

    #[test]
    fn quotes_make_terms_literal() {
        assert_eq!(hits("\"!필독\""), vec![5]);
        assert_eq!(hits("!필독"), vec![0, 1, 2, 3, 4, 6, 99]);
    }

    #[test]
    fn path_terms_with_chosung() {
        assert_eq!(hits("학교문서\\ 계획 "), vec![1]);
        assert_eq!(hits("ㅎㄱㅁㅅ\\ ㄱㅎ "), vec![1]);
    }
}

#[test]
fn alternatives_and_globs() {
    use crate::segment::NONE;
    let mut s = Segment::new(2);
    let i = s.push("보고서.hwp", NONE, 0, 1024, chrono::Local::now().timestamp() as u32).unwrap();
    let hit = |q: &str| Query::parse(q).matches(&s, i);
    for q in [
        "*.HWP | *.hwpx",
        "보고서|계획서",
        "보고 ㄱㅎ|ㅂㄱ",
        "보?*.h?p",
        "!abc file:",
        "dm:today",
        "datemodified:thisweek",
        "date-modified:thismonth",
        "dm:thisyear",
        "size:1kb..1gb",
        "size:>1023b",
    ] {
        assert!(hit(q), "{q}")
    }
    for q in [
        "다른 보고서|ㅂㄱ",
        "\"ㅂㄱ\"",
        "보?.hwp",
        "!*.hwp",
        "folder: file:",
        "dm:yesterday",
        "size:<1kb",
        "size:>1kb",
        "size:>100mb",
    ] {
        assert!(!hit(q), "{q}")
    }
    let z = s.push("zero", NONE, 0, 0, 0).unwrap();
    for q in ["size:<1kb", "dm:1970-01-01..2026-12-16"] {
        assert!(!Query::parse(q).matches(&s, z))
    }
    let d = dates("2026-12-01").unwrap();
    let r = dates("2026-12-01..2026-12-16").unwrap();
    assert_eq!(r.start(), d.start());
    assert_eq!(r.end(), dates("2026-12-16").unwrap().end());
}

#[test]
fn body_filters() {
    let (rest, g) = body_words("보고서|계획 \"학교 행사\" !임시 *.pdf dm:today", true);
    assert_eq!(rest, "!임시 *.pdf dm:today");
    assert_eq!(g[0].words, ["보고서", "계획"]);
    assert_eq!(g[1].words, ["학교 행사"]);
    assert_eq!(body_words("content:ABC | 내용:평가", false).1[0].words, ["abc", "평가"]);
}
