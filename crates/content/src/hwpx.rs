use crate::{ExtractError, Limits};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::io::{BufReader, Cursor, Read};
use zip::ZipArchive;

/// Maximum uncompressed XML bytes to read across all sections, bounding zip-bomb expansion.
pub(super) fn max_uncompressed_bytes(limits: &Limits) -> u64 {
    const FLOOR: u64 = 1024 * 1024;
    const CEILING: u64 = 256 * 1024 * 1024;
    limits.max_bytes.saturating_mul(8).clamp(FLOOR, CEILING)
}

/// Match `Contents/section*.xml` and return a sort key `(is_non_numeric, section_number)`.
fn section_order(name: &str) -> Option<(bool, u64)> {
    let normalized = name.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let rest = lower.strip_prefix("contents/section")?;
    let stem = rest.strip_suffix(".xml")?;
    if stem.contains('/') {
        return None;
    }
    match stem.parse::<u64>() {
        Ok(num) => Some((false, num)),
        Err(_) => Some((true, 0)),
    }
}

pub(crate) fn extract_hwpx_bytes(bytes: &[u8], limits: &Limits) -> Result<String, ExtractError> {
    let cursor = Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor)
        .map_err(|e| ExtractError::Corrupt(format!("invalid hwpx zip: {e}")))?;

    let mut sections: Vec<(bool, u64, String)> = Vec::new();
    for name in archive.file_names() {
        if let Some((non_numeric, num)) = section_order(name) {
            sections.push((non_numeric, num, name.to_owned()));
        }
    }

    if sections.is_empty() {
        return Err(ExtractError::Corrupt(
            "hwpx archive contains no Contents/section*.xml".to_string(),
        ));
    }

    sections.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));

    let xml_budget = max_uncompressed_bytes(limits);
    let mut total_xml_read: u64 = 0;
    let mut out = String::new();
    let mut char_count: usize = 0;

    for (_, _, name) in sections {
        if char_count >= limits.max_chars {
            break;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            push_char_bounded(&mut out, &mut char_count, limits.max_chars, '\n');
            if char_count >= limits.max_chars {
                break;
            }
        }

        let entry = archive
            .by_name(&name)
            .map_err(|e| ExtractError::Corrupt(format!("hwpx entry {name}: {e}")))?;

        let remaining_budget = xml_budget.saturating_sub(total_xml_read);
        if remaining_budget == 0 {
            return Err(ExtractError::TooLarge);
        }

        let mut limited = entry.take(remaining_budget.saturating_add(1));
        let mut xml_bytes = Vec::new();
        limited
            .read_to_end(&mut xml_bytes)
            .map_err(|e| ExtractError::Corrupt(format!("hwpx decompress {name}: {e}")))?;

        if xml_bytes.len() as u64 > remaining_budget {
            return Err(ExtractError::TooLarge);
        }
        total_xml_read = total_xml_read.saturating_add(xml_bytes.len() as u64);

        extract_section_xml(&xml_bytes, limits.max_chars, &mut out, &mut char_count)?;
    }

    Ok(out)
}

fn extract_section_xml(
    xml_bytes: &[u8],
    max_chars: usize,
    out: &mut String,
    char_count: &mut usize,
) -> Result<(), ExtractError> {
    let mut reader = Reader::from_reader(BufReader::new(Cursor::new(xml_bytes)));
    let mut buf = Vec::new();
    let mut t_depth: usize = 0;

    loop {
        if *char_count >= max_chars {
            break;
        }
        buf.clear();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == b"t" {
                    t_depth = t_depth.saturating_add(1);
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                if local.as_ref() == b"t" {
                    t_depth = t_depth.saturating_sub(1);
                } else if local.as_ref() == b"p" && !out.is_empty() && !out.ends_with('\n') {
                    push_char_bounded(out, char_count, max_chars, '\n');
                }
            }
            Ok(Event::Empty(e)) => {
                if t_depth > 0 {
                    match e.local_name().as_ref() {
                        b"tab" | b"fwSpace" | b"nbSpace" => {
                            push_char_bounded(out, char_count, max_chars, ' ');
                        }
                        b"lineBreak" => {
                            push_char_bounded(out, char_count, max_chars, '\n');
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if t_depth > 0 {
                    match e.unescape() {
                        Ok(text) => push_str_bounded(out, char_count, max_chars, &text),
                        Err(_) => {
                            let lossy = String::from_utf8_lossy(e.as_ref());
                            push_str_bounded(out, char_count, max_chars, &lossy);
                        }
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if t_depth > 0 {
                    let lossy = String::from_utf8_lossy(e.as_ref());
                    push_str_bounded(out, char_count, max_chars, &lossy);
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => {
                return Err(ExtractError::Corrupt(format!("invalid hwpx xml: {e}")));
            }
        }
    }

    Ok(())
}

fn push_char_bounded(out: &mut String, char_count: &mut usize, max_chars: usize, ch: char) {
    if *char_count < max_chars {
        out.push(ch);
        *char_count += 1;
    }
}

fn push_str_bounded(out: &mut String, char_count: &mut usize, max_chars: usize, s: &str) {
    let remaining = max_chars.saturating_sub(*char_count);
    if remaining == 0 {
        return;
    }
    for ch in s.chars().take(remaining) {
        out.push(ch);
        *char_count += 1;
    }
}
