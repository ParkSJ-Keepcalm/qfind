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
    exts: Vec<Vec<u8>>,
    not_exts: Vec<Vec<u8>>,
    pub kind: Kind,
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
            let syllables = folded
                .char_indices()
                .filter(|&(_, c)| is_syllable(c))
                .map(|(i, _)| i)
                .collect();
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
        self.any_hit(folded, shadow, |_| true)
            || self.composing.as_ref().is_some_and(|c| c.matches(folded, shadow))
    }

    pub fn matches_item(&self, seg: &Segment, idx: u32) -> bool {
        self.matches(seg.folded(idx), seg.shadow(idx))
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
            let syllables_ok =
                ch.syllables.iter().all(|&k| folded[pos + k..pos + k + 3] == self.folded[k..k + 3]);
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
        let mut terms = Vec::new();
        let (mut exts, mut not_exts) = (Vec::new(), Vec::new());
        let mut kind = Kind::Any;
        let tokens = tokenize(raw);
        // The IME composes at the end of the box, so only the last token can
        // be half-typed, and only if no space follows it yet.
        let typing_last = !raw.ends_with(char::is_whitespace);
        let n = tokens.len();
        for (i, (token, quoted)) in tokens.into_iter().enumerate() {
            let (negate, body) = match token.strip_prefix('!') {
                Some(rest) if !quoted && !rest.is_empty() => (true, rest),
                _ => (false, token.as_str()),
            };
            if !quoted {
                let lower = body.to_lowercase();
                if let Some(list) = lower.strip_prefix("ext:") {
                    let target = if negate { &mut not_exts } else { &mut exts };
                    target.extend(
                        list.split([';', ','])
                            .map(|e| e.trim_start_matches('.'))
                            .filter(|e| !e.is_empty())
                            .map(|e| format!(".{e}").into_bytes()),
                    );
                    continue;
                }
                let k = match (lower.as_str(), negate) {
                    ("folder:", false) | ("file:", true) => Some(Kind::FoldersOnly),
                    ("file:", false) | ("folder:", true) => Some(Kind::FilesOnly),
                    _ => None,
                };
                if let Some(k) = k {
                    kind = k;
                    continue;
                }
            }
            let on_path = body.contains('\\');
            let composing = typing_last && i + 1 == n && !negate && !on_path && !quoted;
            let pat = Pattern::new(body, opts.chosung_rule, composing);
            if pat.is_empty() {
                continue;
            }
            terms.push(Term { negate, on_path, pat });
        }
        // Long name terms first: they fail fastest. Path terms last: they
        // need the path built, which is the expensive part.
        terms.sort_by_key(|t| (t.on_path, t.negate, std::cmp::Reverse(t.pat.len())));
        Query { raw: raw.to_string(), terms, exts, not_exts, kind }
    }

    /// True when the query has no condition at all (show everything).
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.exts.is_empty() && self.not_exts.is_empty() && self.kind == Kind::Any
    }

    pub fn matches(&self, seg: &Segment, idx: u32) -> bool {
        let is_dir = seg.is_dir(idx);
        match self.kind {
            Kind::FilesOnly if is_dir => return false,
            Kind::FoldersOnly if !is_dir => return false,
            _ => {}
        }
        if !self.exts.is_empty() || !self.not_exts.is_empty() {
            let name = seg.folded(idx);
            if !self.exts.is_empty() && (is_dir || !self.exts.iter().any(|e| name.ends_with(e))) {
                return false;
            }
            if !is_dir && self.not_exts.iter().any(|e| name.ends_with(e)) {
                return false;
            }
        }
        let mut path: Option<Option<(String, Option<String>)>> = None;
        for t in &self.terms {
            let hit = if t.on_path {
                let p = path.get_or_insert_with(|| {
                    seg.folded_path(idx).map(|p| {
                        let sh = chosung_shadow(&p);
                        (p, sh)
                    })
                });
                match p {
                    // A broken parent chain matches no path term.
                    None => false,
                    Some((p, sh)) => {
                        t.pat.matches(p.as_bytes(), sh.as_deref().unwrap_or(p).as_bytes())
                    }
                }
            } else {
                t.pat.matches_item(seg, idx)
            };
            if hit == t.negate {
                return false;
            }
        }
        true
    }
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
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push((std::mem::take(&mut cur), had_quotes));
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
