use crate::{hwpx::max_uncompressed_bytes, ExtractError, Limits};
use flate2::read::DeflateDecoder;
use std::io::{self, Cursor, Read};

const PARA_TEXT: u32 = 0x10 + 51;

fn corrupt(error: io::Error) -> ExtractError {
    ExtractError::Corrupt(format!("invalid HWP: {error}"))
}

pub(crate) fn extract_hwp_bytes(bytes: &[u8], limits: &Limits) -> Result<String, ExtractError> {
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes)).map_err(corrupt)?;
    let mut header = file.open_stream("/FileHeader").map_err(corrupt)?;
    let compressed = read_header(&mut header)?;

    let mut sections: Vec<_> = file
        .read_storage("/BodyText")
        .map_err(corrupt)?
        .filter(|entry| entry.is_stream())
        .filter_map(|entry| {
            let number = entry.name().strip_prefix("Section")?.parse::<u32>().ok()?;
            Some((number, entry.path().to_owned()))
        })
        .collect();
    if sections.is_empty() {
        return Err(ExtractError::Corrupt("missing HWP sections".into()));
    }
    sections.sort_unstable();
    let mut budget = max_uncompressed_bytes(limits);
    let mut text = Text::new(limits.max_chars);
    for (_, path) in sections {
        if text.remaining == 0 {
            break;
        }
        let stream = file.open_stream(path).map_err(corrupt)?;
        text.section(stream, compressed, &mut budget)?;
    }
    Ok(text.output)
}

fn read_header(mut stream: impl Read) -> Result<bool, ExtractError> {
    let mut signature = [0; 32];
    stream.read_exact(&mut signature).map_err(corrupt)?;
    if !signature.starts_with(b"HWP Document File\0") {
        return Err(ExtractError::Corrupt("invalid HWP signature".into()));
    }
    let version = read_u32(&mut stream)?;
    let flags = read_u32(&mut stream)?;
    // Password-protected and distribution documents require separate decoding.
    if version >> 24 != 5 || flags & 0b110 != 0 {
        return Err(ExtractError::Unsupported);
    }
    Ok(flags & 1 != 0)
}

fn read_u32(reader: &mut impl Read) -> Result<u32, ExtractError> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes).map_err(corrupt)?;
    Ok(u32::from_le_bytes(bytes))
}

struct Text {
    output: String,
    remaining: usize,
}

impl Text {
    fn new(remaining: usize) -> Self {
        Self {
            output: String::new(),
            remaining,
        }
    }

    fn section(
        &mut self,
        mut stream: impl Read,
        compressed: bool,
        budget: &mut u64,
    ) -> Result<(), ExtractError> {
        let mut decoder;
        let reader: &mut dyn Read = if compressed {
            decoder = DeflateDecoder::new(stream);
            &mut decoder
        } else {
            &mut stream
        };
        let mut bytes = Vec::new();
        reader
            .take(budget.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(corrupt)?;
        *budget = budget
            .checked_sub(bytes.len() as u64)
            .ok_or(ExtractError::TooLarge)?;
        self.records(&bytes)
    }

    fn records(&mut self, mut bytes: &[u8]) -> Result<(), ExtractError> {
        while self.remaining > 0 && !bytes.is_empty() {
            let header = read_u32(&mut bytes)?;
            // Bits 10..20 encode nesting level. Include text at every level.
            let size = match header >> 20 {
                0xfff => read_u32(&mut bytes)?,
                size => size,
            };
            let (payload, rest) = bytes
                .split_at_checked(size as usize)
                .ok_or_else(|| ExtractError::Corrupt("truncated HWP record".into()))?;
            if header & 0x3ff == PARA_TEXT {
                if !self.output.is_empty() && !self.output.ends_with('\n') {
                    self.push('\n');
                }
                self.paragraph(payload)?;
            }
            bytes = rest;
        }
        Ok(())
    }

    fn push(&mut self, ch: char) {
        if self.remaining > 0 {
            self.output.push(ch);
            self.remaining -= 1;
        }
    }

    fn paragraph(&mut self, bytes: &[u8]) -> Result<(), ExtractError> {
        let (pairs, tail) = bytes.as_chunks::<2>();
        if !tail.is_empty() {
            return Err(ExtractError::Corrupt("odd HWP text length".into()));
        }
        let mut units = pairs.iter().copied().map(u16::from_le_bytes).peekable();
        while self.remaining > 0 {
            let Some(unit) = units.next() else { break };
            // Hancom HWP 5.0, table 6. Skip binary fields before decoding UTF-16.
            match unit {
                1..=9 | 11..=12 | 14..=23 => {
                    if units.nth(6).is_none() {
                        return Err(ExtractError::Corrupt("truncated HWP control".into()));
                    }
                    if unit == 9 {
                        self.push(' ');
                    }
                }
                10 | 13 => self.push('\n'),
                24 => self.push('-'),
                30 | 31 => self.push(' '),
                0 | 25..=29 => {}
                _ => {
                    let run = std::iter::once(unit)
                        .chain(std::iter::from_fn(|| units.next_if(|&u| u >= 32)));
                    for ch in char::decode_utf16(run).take(self.remaining) {
                        self.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    fn header(flags: u8) -> [u8; 256] {
        let mut bytes = [0; 256];
        bytes[..17].copy_from_slice(b"HWP Document File");
        bytes[35] = 5;
        bytes[36] = flags;
        bytes
    }

    fn record(text: &str) -> Vec<u8> {
        let payload: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let word = PARA_TEXT | (2 << 10) | ((payload.len() as u32) << 20);
        let mut bytes = word.to_le_bytes().to_vec();
        bytes.extend(payload);
        bytes
    }

    fn deflate(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn checks_header_and_protection() {
        for flags in [2, 4, 5] {
            assert!(matches!(read_header(&header(flags)[..]), Err(ExtractError::Unsupported)));
        }
        assert!(read_header(&header(1)[..]).unwrap());
        assert!(!read_header(&header(0)[..]).unwrap());
        assert!(read_header(&[0; 40][..]).is_err());
        let mut old = header(0);
        old[35] = 4;
        assert!(matches!(read_header(&old[..]), Err(ExtractError::Unsupported)));
    }

    #[test]
    fn controls_skip_binary_payloads() {
        let units: [u16; 24] = [
            '앞' as u16, 11, 65, 66, 13, 0xd800, 9, 67, 11, '뒤' as u16,
            9, 1, 2, 3, 4, 5, 6, 9, 24, 30, 31, 10, 0, 13,
        ];
        let mut text = Text::new(100);
        let bytes: Vec<_> = units.into_iter().flat_map(u16::to_le_bytes).collect();
        text.paragraph(&bytes).unwrap();
        assert_eq!(text.output, "앞뒤 -  \n\n");
    }

    #[test]
    fn extended_size_and_paragraph_boundaries() {
        let mut bytes = 66u32.to_le_bytes().to_vec();
        bytes.extend((0xfff00000 | PARA_TEXT).to_le_bytes());
        bytes.extend(2u32.to_le_bytes());
        bytes.extend(('글' as u16).to_le_bytes());
        bytes.extend(record("둘\r"));
        bytes.extend(record("셋"));
        let mut text = Text::new(100);
        text.records(&bytes).unwrap();
        assert_eq!(text.output, "글\n둘\n셋");
    }

    #[test]
    fn rejects_truncated_records_and_controls() {
        let mut truncated = record("한글");
        truncated.pop();
        for bytes in [
            truncated,
            vec![1],
            vec![67, 0, 240, 255],
            record("\u{b}"),
            vec![67, 0, 16, 0, 1],
        ] {
            assert!(matches!(Text::new(100).records(&bytes), Err(ExtractError::Corrupt(_))));
        }
    }

    #[test]
    fn raw_deflate_and_shared_budget() {
        let data = record("가😀나");
        let compressed = deflate(&data);
        let mut budget = (2 * data.len() - 1) as u64;
        let mut text = Text::new(100);
        text.section(&compressed[..], true, &mut budget).unwrap();
        assert_eq!(text.output, "가😀나");
        assert!(matches!(
            text.section(&compressed[..], true, &mut budget),
            Err(ExtractError::TooLarge)
        ));
        let mut limited = Text::new(2);
        limited.records(&data).unwrap();
        assert_eq!(limited.output, "가😀");
    }

    #[test]
    fn compound_sections_in_numeric_order() {
        for compressed in [false, true] {
            let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
            file.create_stream("/FileHeader")
                .unwrap()
                .write_all(&header(compressed as u8))
                .unwrap();
            file.create_storage("/BodyText").unwrap();
            for (number, value) in [(10, "학급"), (0, "가정통신문\r"), (2, "안내")] {
                let mut data = record(value);
                if compressed {
                    data = deflate(&data);
                }
                file.create_stream(format!("/BodyText/Section{number}"))
                    .unwrap()
                    .write_all(&data)
                    .unwrap();
            }
            file.flush().unwrap();
            let bytes = file.into_inner().into_inner();
            assert_eq!(extract_hwp_bytes(&bytes, &Limits::default()).unwrap(), "가정통신문\n안내\n학급");
        }
    }
}
