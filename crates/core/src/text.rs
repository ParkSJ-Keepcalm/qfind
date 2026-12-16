//! Text handling for file names.
//!
//! Names are stored "folded": NFC-normalized and lowercased, as UTF-8.
//! Names containing Hangul syllables also get a chosung shadow of exactly the
//! same byte length: a syllable (가, 3 bytes) becomes its initial consonant as
//! a compatibility jamo (ㄱ, also 3 bytes) and every other byte is copied. So
//! byte `i` of the shadow lines up with byte `i` of the folded name, which is
//! what makes mixed queries like "가ㅈ" cheap to check.
//!
//! Measured on this PC (phase 0): Google Drive names average 19.9 UTF-8 bytes
//! vs 35.5 bytes as UTF-16, NFD names are effectively absent (0 of 642k), and
//! about 22% of names change when lowercased.

use unicode_normalization::{is_nfc_quick, IsNormalized, UnicodeNormalization};

/// Compatibility jamo for the 19 initial consonants, in Unicode order.
const CHOSUNG: [char; 19] = [
    'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ',
    'ㅌ', 'ㅍ', 'ㅎ',
];

/// 21 vowels x 28 finals per initial consonant.
const SYLLABLES_PER_INITIAL: u32 = 588;

#[inline]
pub fn is_syllable(c: char) -> bool {
    ('\u{AC00}'..='\u{D7A3}').contains(&c)
}

/// A compatibility consonant (ㄱ..ㅎ) as typed on a Korean keyboard.
#[inline]
pub fn is_compat_consonant(c: char) -> bool {
    ('\u{3131}'..='\u{314E}').contains(&c)
}

/// One of the 19 consonants that can start a syllable. Narrower than
/// `is_compat_consonant`, which also covers final-only clusters like ㄳ.
#[inline]
pub fn is_chosung_jamo(c: char) -> bool {
    CHOSUNG.contains(&c)
}

/// (initial, vowel, final) indices of a syllable; final 0 means none.
#[inline]
pub fn decompose(c: char) -> Option<(u32, u32, u32)> {
    if !is_syllable(c) {
        return None;
    }
    let s = c as u32 - 0xAC00;
    Some((s / SYLLABLES_PER_INITIAL, (s % SYLLABLES_PER_INITIAL) / 28, s % 28))
}

/// While an IME is composing, a final consonant may really be the start of
/// the next syllable: "갖" on the way to "가정", "읽" on the way to "일기".
/// For final index `jong`, returns (final kept on this syllable, consonant
/// that would start the next one).
pub fn split_final(jong: u32) -> Option<(u32, char)> {
    const SPLIT: [(u32, char); 28] = [
        (0, '\0'),
        (0, 'ㄱ'), (0, 'ㄲ'), (1, 'ㅅ'), (0, 'ㄴ'), (4, 'ㅈ'), (4, 'ㅎ'), (0, 'ㄷ'),
        (0, 'ㄹ'), (8, 'ㄱ'), (8, 'ㅁ'), (8, 'ㅂ'), (8, 'ㅅ'), (8, 'ㅌ'), (8, 'ㅍ'), (8, 'ㅎ'),
        (0, 'ㅁ'), (0, 'ㅂ'), (17, 'ㅅ'), (0, 'ㅅ'), (0, 'ㅆ'), (0, 'ㅇ'), (0, 'ㅈ'), (0, 'ㅊ'),
        (0, 'ㅋ'), (0, 'ㅌ'), (0, 'ㅍ'), (0, 'ㅎ'),
    ];
    (1..28).contains(&jong).then(|| SPLIT[jong as usize])
}

/// Initial consonant of a syllable as a compatibility jamo; other chars unchanged.
#[inline]
pub fn chosung_of(c: char) -> char {
    if is_syllable(c) {
        CHOSUNG[((c as u32 - 0xAC00) / SYLLABLES_PER_INITIAL) as usize]
    } else {
        c
    }
}

/// NFC + lowercase. Composing first keeps search and chosung exact even if a
/// cloud drive hands us decomposed (NFD) names.
pub fn fold(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    if is_nfc_quick(name.chars()) == IsNormalized::Yes {
        name.chars().flat_map(char::to_lowercase).for_each(|c| out.push(c));
    } else {
        name.nfc().flat_map(char::to_lowercase).for_each(|c| out.push(c));
    }
    out
}

/// Chosung shadow of a folded name, or `None` when it has no Hangul syllable
/// (most names), so those cost no extra memory. Same byte length as input.
pub fn chosung_shadow(folded: &str) -> Option<String> {
    if !folded.chars().any(is_syllable) {
        return None;
    }
    let shadow: String = folded.chars().map(chosung_of).collect();
    debug_assert_eq!(shadow.len(), folded.len());
    Some(shadow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_matches_design_examples() {
        let f = fold("가정통신문_12월.hwp");
        assert_eq!(chosung_shadow(&f).unwrap(), "ㄱㅈㅌㅅㅁ_12ㅇ.hwp");
        let f = fold("2026 학교업무 계획.PDF");
        assert_eq!(f, "2026 학교업무 계획.pdf");
        assert_eq!(chosung_shadow(&f).unwrap(), "2026 ㅎㄱㅇㅁ ㄱㅎ.pdf");
    }

    #[test]
    fn nfd_names_are_composed() {
        let nfd: String = "학교".nfd().collect();
        assert_ne!(nfd, "학교");
        assert_eq!(fold(&nfd), "학교");
    }

    #[test]
    fn decompose_and_split() {
        assert_eq!(decompose('가'), Some((0, 0, 0)));
        let (_, _, jong) = decompose('읽').unwrap();
        assert_eq!(split_final(jong), Some((8, 'ㄱ'))); // ㄺ -> keep ㄹ, next ㄱ
        let (_, _, jong) = decompose('갖').unwrap();
        assert_eq!(split_final(jong), Some((0, 'ㅈ')));
        assert!(is_chosung_jamo('ㄱ') && !is_chosung_jamo('ㄳ'));
    }

    #[test]
    fn no_shadow_without_hangul() {
        assert!(chosung_shadow(&fold("Report_Final.docx")).is_none());
    }

    #[test]
    fn shadow_keeps_byte_length() {
        for name in ["😀학교", "ÄÖ 가나 ㄱ", "꿻뷁"] {
            let f = fold(name);
            assert_eq!(chosung_shadow(&f).unwrap().len(), f.len());
        }
    }
}
