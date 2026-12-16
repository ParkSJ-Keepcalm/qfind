use crate::truncate_chars;

/// Decode plain-text bytes (`.txt`, `.md`, `.csv`, `.log`) into a UTF-8 `String`.
///
/// Detection order:
/// 1. UTF-8 BOM (`EF BB BF`)
/// 2. UTF-16 LE BOM (`FF FE`)
/// 3. UTF-16 BE BOM (`FE FF`)
/// 4. Valid UTF-8 without BOM
/// 5. CP949 / Unified Hangul Code (`encoding_rs::EUC_KR`)
pub(crate) fn extract_text_bytes(bytes: &[u8], max_chars: usize) -> String {
    if max_chars == 0 || bytes.is_empty() {
        return String::new();
    }

    let mut decoded = if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        match std::str::from_utf8(rest) {
            Ok(s) => s.to_owned(),
            Err(_) => String::from_utf8_lossy(rest).into_owned(),
        }
    } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (cow, _) = encoding_rs::UTF_16LE.decode_without_bom_handling(rest);
        cow.into_owned()
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (cow, _) = encoding_rs::UTF_16BE.decode_without_bom_handling(rest);
        cow.into_owned()
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        s.to_owned()
    } else {
        // WHATWG EUC-KR in encoding_rs implements full CP949 (Unified Hangul Code).
        let (cow, _) = encoding_rs::EUC_KR.decode_without_bom_handling(bytes);
        cow.into_owned()
    };

    truncate_chars(&mut decoded, max_chars);
    decoded
}
