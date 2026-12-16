use crate::{ExtractError, Limits};
use lopdf::Document;

pub(crate) fn extract_pdf_bytes(bytes: &[u8], limits: &Limits) -> Result<String, ExtractError> {
    let doc = Document::load_mem(bytes)
        .map_err(|e| ExtractError::Corrupt(format!("invalid pdf: {e}")))?;

    if doc.is_encrypted() {
        return Err(ExtractError::Unsupported);
    }

    let pages = doc.get_pages();
    let mut out = String::new();
    let mut char_count: usize = 0;
    let mut any_ok = false;
    let mut last_err: Option<String> = None;

    for &page_num in pages.keys() {
        if char_count >= limits.max_chars {
            break;
        }
        match doc.extract_text(&[page_num]) {
            Ok(page_text) => {
                any_ok = true;
                if page_text.is_empty() {
                    continue;
                }
                if !out.is_empty() && !out.ends_with('\n') {
                    if char_count < limits.max_chars {
                        out.push('\n');
                        char_count += 1;
                    } else {
                        break;
                    }
                }
                let remaining = limits.max_chars.saturating_sub(char_count);
                for ch in page_text.chars().take(remaining) {
                    out.push(ch);
                    char_count += 1;
                }
            }
            Err(e) => {
                last_err = Some(e.to_string());
            }
        }
    }

    if !any_ok {
        if let Some(err) = last_err {
            return Err(ExtractError::Corrupt(format!(
                "pdf text extraction failed: {err}"
            )));
        }
    }

    Ok(out)
}
