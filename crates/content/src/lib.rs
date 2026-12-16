//! Plain-text content extraction for qfind.
//!
//! Designed to run inside an isolated worker process (`qfind-content-worker`)
//! and never panic on malformed or hostile inputs.

mod hwp;
mod hwpx;
mod pdf;
mod text;

use std::fmt;
use std::io::Read;
use std::path::Path;

/// Extraction resource limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum input file size in bytes (default: 20 MiB).
    pub max_bytes: u64,
    /// Maximum extracted Unicode scalar values (default: 2_000_000).
    pub max_chars: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: 20 * 1024 * 1024,
            max_chars: 2_000_000,
        }
    }
}

/// Errors returned by [`extract_text`].
#[derive(Debug)]
pub enum ExtractError {
    Unsupported,
    TooLarge,
    CloudPlaceholder,
    Corrupt(String),
    Io(std::io::Error),
}

impl ExtractError {
    /// Short, single-token error kind for the worker wire protocol.
    pub fn kind(&self) -> &'static str {
        match self {
            ExtractError::Unsupported => "Unsupported",
            ExtractError::TooLarge => "TooLarge",
            ExtractError::CloudPlaceholder => "CloudPlaceholder",
            ExtractError::Corrupt(_) => "Corrupt",
            ExtractError::Io(_) => "Io",
        }
    }
}

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtractError::Unsupported => write!(f, "unsupported file format"),
            ExtractError::TooLarge => write!(f, "file exceeds size limit"),
            ExtractError::CloudPlaceholder => {
                write!(f, "cloud placeholder would trigger download")
            }
            ExtractError::Corrupt(msg) => write!(f, "corrupt file: {msg}"),
            ExtractError::Io(err) => write!(f, "i/o error: {err}"),
        }
    }
}

impl std::error::Error for ExtractError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ExtractError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ExtractError {
    fn from(err: std::io::Error) -> Self {
        ExtractError::Io(err)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Hwp,
    Hwpx,
    Pdf,
}

fn detect_format(path: &Path) -> Option<Format> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("hwpx") {
        Some(Format::Hwpx)
    } else if ext.eq_ignore_ascii_case("hwp") {
        Some(Format::Hwp)
    } else if ext.eq_ignore_ascii_case("pdf") {
        Some(Format::Pdf)
    } else if ext.eq_ignore_ascii_case("txt")
        || ext.eq_ignore_ascii_case("md")
        || ext.eq_ignore_ascii_case("csv")
        || ext.eq_ignore_ascii_case("log")
    {
        Some(Format::Text)
    } else {
        None
    }
}

/// True if opening the file would make a cloud provider download it:
/// `FILE_ATTRIBUTE_OFFLINE` (0x1000), `FILE_ATTRIBUTE_RECALL_ON_OPEN` (0x40000),
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` (0x400000).
///
/// Uses `GetFileAttributesW` and does not open the file.
#[cfg(windows)]
pub fn would_download(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};

    // WinNT attribute flags (winnt.h).
    const ATTR_OFFLINE: u32 = 0x0000_1000;
    const ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
    const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    const CLOUD_MASK: u32 = ATTR_OFFLINE | ATTR_RECALL_ON_OPEN | ATTR_RECALL_ON_DATA_ACCESS;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return false;
    }
    wide.push(0);

    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return false;
    }
    (attrs & CLOUD_MASK) != 0
}

/// Non-Windows stub.
#[cfg(not(windows))]
pub fn would_download(_path: &Path) -> bool {
    false
}

/// Extract plain text for searching. Never panics on hostile input.
pub fn extract_text(path: &Path, limits: &Limits) -> Result<String, ExtractError> {
    if would_download(path) {
        return Err(ExtractError::CloudPlaceholder);
    }

    let format = match detect_format(path) {
        Some(f) => f,
        None => return Err(ExtractError::Unsupported),
    };

    let bytes = read_bounded(path, limits.max_bytes)?;

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match format {
        Format::Text => Ok(text::extract_text_bytes(&bytes, limits.max_chars)),
        Format::Hwp => hwp::extract_hwp_bytes(&bytes, limits),
        Format::Hwpx => hwpx::extract_hwpx_bytes(&bytes, limits),
        Format::Pdf => pdf::extract_pdf_bytes(&bytes, limits),
    }));

    match result {
        Ok(Ok(mut extracted)) => {
            truncate_chars(&mut extracted, limits.max_chars);
            Ok(extracted)
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(ExtractError::Corrupt("extractor panicked".to_string())),
    }
}

fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, ExtractError> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(ExtractError::Unsupported);
    }
    if meta.len() > max_bytes {
        return Err(ExtractError::TooLarge);
    }

    let file = std::fs::File::open(path)?;
    let initial_cap = meta.len().min(max_bytes).min(1024 * 1024) as usize;
    let mut buf = Vec::with_capacity(initial_cap);
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(ExtractError::TooLarge);
    }
    Ok(buf)
}

pub(crate) fn truncate_chars(s: &mut String, max_chars: usize) {
    if let Some((byte_idx, _)) = s.char_indices().nth(max_chars) {
        s.truncate(byte_idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "qfind-content-test-{}-{}-{}",
                std::process::id(),
                label,
                id
            ));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct XorShift64(u64);

    impl XorShift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn fill_bytes(&mut self, buf: &mut [u8]) {
            for chunk in buf.chunks_mut(8) {
                let bytes = self.next_u64().to_le_bytes();
                chunk.copy_from_slice(&bytes[..chunk.len()]);
            }
        }
    }

    fn build_hwpx_fixture(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut zw = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for &(name, body) in entries {
            zw.start_file(name, opts).expect("start zip entry");
            zw.write_all(body.as_bytes()).expect("write zip entry");
        }
        zw.finish().expect("finish zip").into_inner()
    }

    fn build_minimal_pdf(text: &str) -> Vec<u8> {
        let escaped: String = text
            .chars()
            .flat_map(|c| match c {
                '\\' => vec!['\\', '\\'],
                '(' => vec!['\\', '('],
                ')' => vec!['\\', ')'],
                _ => vec![c],
            })
            .collect();
        let stream = format!("BT /F1 12 Tf 72 720 Td ({escaped}) Tj ET");

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");

        let mut offsets = Vec::new();

        offsets.push(pdf.len());
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

        offsets.push(pdf.len());
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
        );

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            b"4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>\nendobj\n",
        );

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "5 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
                stream.len(),
                stream
            )
            .as_bytes(),
        );

        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", offsets.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for off in &offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                offsets.len() + 1,
                xref_offset
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn txt_encodings_korean() {
        let dir = TempDir::new("txt-enc");
        let limits = Limits::default();
        let sample = "가정통신문 - 2026년 안내";

        // UTF-8 without BOM
        let p_utf8 = dir.path().join("utf8.txt");
        std::fs::write(&p_utf8, sample.as_bytes()).unwrap();
        assert_eq!(extract_text(&p_utf8, &limits).unwrap(), sample);

        // UTF-8 with BOM
        let p_utf8_bom = dir.path().join("utf8_bom.md");
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(sample.as_bytes());
        std::fs::write(&p_utf8_bom, &utf8_bom).unwrap();
        assert_eq!(extract_text(&p_utf8_bom, &limits).unwrap(), sample);

        // UTF-16LE with BOM
        let p_utf16le = dir.path().join("utf16le.csv");
        let mut utf16le = vec![0xFF, 0xFE];
        for unit in sample.encode_utf16() {
            utf16le.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&p_utf16le, &utf16le).unwrap();
        assert_eq!(extract_text(&p_utf16le, &limits).unwrap(), sample);

        // UTF-16BE with BOM
        let p_utf16be = dir.path().join("utf16be.log");
        let mut utf16be = vec![0xFE, 0xFF];
        for unit in sample.encode_utf16() {
            utf16be.extend_from_slice(&unit.to_be_bytes());
        }
        std::fs::write(&p_utf16be, &utf16be).unwrap();
        assert_eq!(extract_text(&p_utf16be, &limits).unwrap(), sample);

        // CP949 (EUC-KR / UHC)
        let p_cp949 = dir.path().join("cp949.txt");
        let (cp949_bytes, _, had_unmappable) = encoding_rs::EUC_KR.encode(sample);
        assert!(!had_unmappable);
        assert!(std::str::from_utf8(&cp949_bytes).is_err());
        std::fs::write(&p_cp949, cp949_bytes.as_ref()).unwrap();
        assert_eq!(extract_text(&p_cp949, &limits).unwrap(), sample);
    }

    #[test]
    fn hwpx_extracts_sections_in_numeric_order() {
        let dir = TempDir::new("hwpx");
        let path = dir.path().join("notice.hwpx");

        let sec0 = r#"<?xml version="1.0" encoding="UTF-8"?>
<hs:sec xmlns:hs="http://www.hancom.co.kr/hwpml/2011/section"
        xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph">
  <hp:p><hp:run><hp:t>가정</hp:t></hp:run><hp:run><hp:t>통신문</hp:t></hp:run></hp:p>
  <hp:p><hp:run><hp:t>첫째 &amp; 안내</hp:t></hp:run></hp:p>
</hs:sec>"#;

        let sec1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<sec xmlns:custom="http://example.invalid/ns">
  <custom:p><custom:run><custom:t>둘째 섹션</custom:t></custom:run></custom:p>
</sec>"#;

        let sec2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<sec><p><t>셋째 섹션</t></p></sec>"#;

        let sec10 = r#"<?xml version="1.0" encoding="UTF-8"?>
<sec><p><t>열번째 섹션</t></p></sec>"#;

        let header = r#"<?xml version="1.0" encoding="UTF-8"?><hh:head><hp:t>무시됨</hp:t></hh:head>"#;

        // Intentionally store sections out of order inside the ZIP.
        let zip_bytes = build_hwpx_fixture(&[
            ("Contents/header.xml", header),
            ("Contents/section10.xml", sec10),
            ("Contents/section1.xml", sec1),
            ("Contents/section0.xml", sec0),
            ("Contents/section2.xml", sec2),
        ]);
        std::fs::write(&path, zip_bytes).unwrap();

        let text = extract_text(&path, &Limits::default()).unwrap();
        assert!(text.contains("가정통신문"), "got: {text:?}");
        assert!(text.contains("첫째 & 안내"), "got: {text:?}");
        assert!(text.contains("둘째 섹션"), "got: {text:?}");
        assert!(text.contains("셋째 섹션"), "got: {text:?}");
        assert!(text.contains("열번째 섹션"), "got: {text:?}");
        assert!(!text.contains("무시됨"), "got: {text:?}");

        let idx0 = text.find("가정통신문").unwrap();
        let idx1 = text.find("둘째 섹션").unwrap();
        let idx2 = text.find("셋째 섹션").unwrap();
        let idx10 = text.find("열번째 섹션").unwrap();
        assert!(idx0 < idx1 && idx1 < idx2 && idx2 < idx10);
    }

    #[test]
    fn minimal_valid_pdf_extracts_text() {
        let dir = TempDir::new("pdf");
        let path = dir.path().join("minimal.pdf");
        let pdf_bytes = build_minimal_pdf("Hello qfind PDF");
        std::fs::write(&path, pdf_bytes).unwrap();

        let text = extract_text(&path, &Limits::default()).unwrap();
        assert!(
            text.contains("Hello qfind PDF"),
            "expected extracted pdf text, got: {text:?}"
        );
    }

    #[test]
    fn truncated_hwp_is_corrupt() {
        let dir = TempDir::new("hwp");
        let path = dir.path().join("legacy.hwp");
        std::fs::write(&path, b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1").unwrap();
        assert!(matches!(
            extract_text(&path, &Limits::default()),
            Err(ExtractError::Corrupt(_))
        ));
    }

    #[test]
    fn enforces_max_bytes_and_max_chars() {
        let dir = TempDir::new("limits");
        let path = dir.path().join("sample.txt");
        std::fs::write(&path, "가나다라마바사아자차").unwrap();

        let small_bytes = Limits {
            max_bytes: 5,
            max_chars: 100,
        };
        assert!(matches!(
            extract_text(&path, &small_bytes),
            Err(ExtractError::TooLarge)
        ));

        let small_chars = Limits {
            max_bytes: 1024,
            max_chars: 4,
        };
        assert_eq!(extract_text(&path, &small_chars).unwrap(), "가나다라");
    }

    #[test]
    fn hostile_random_inputs_never_panic() {
        let dir = TempDir::new("hostile");
        let limits = Limits::default();
        let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);

        let sizes = [0usize, 1, 4, 16, 64, 512, 4096];
        for (i, &size) in sizes.iter().enumerate() {
            let mut data = vec![0u8; size];
            rng.fill_bytes(&mut data);

            let hwp_path = dir.path().join(format!("rand_{i}.hwp"));
            std::fs::write(&hwp_path, &data).unwrap();
            assert!(extract_text(&hwp_path, &limits).is_err());

            let hwpx_path = dir.path().join(format!("rand_{i}.hwpx"));
            std::fs::write(&hwpx_path, &data).unwrap();
            assert!(extract_text(&hwpx_path, &limits).is_err());

            let pdf_path = dir.path().join(format!("rand_{i}.pdf"));
            std::fs::write(&pdf_path, &data).unwrap();
            assert!(extract_text(&pdf_path, &limits).is_err());
        }

        // Magic-prefixed hostile payloads.
        let mut bad_pdf = b"%PDF-1.4\n".to_vec();
        bad_pdf.resize(1024, 0);
        rng.fill_bytes(&mut bad_pdf[9..]);
        let bad_pdf_path = dir.path().join("magic_bad.pdf");
        std::fs::write(&bad_pdf_path, &bad_pdf).unwrap();
        assert!(extract_text(&bad_pdf_path, &limits).is_err());

        let mut bad_zip = b"PK\x03\x04".to_vec();
        bad_zip.resize(1024, 0);
        rng.fill_bytes(&mut bad_zip[4..]);
        let bad_zip_path = dir.path().join("magic_bad.hwpx");
        std::fs::write(&bad_zip_path, &bad_zip).unwrap();
        assert!(extract_text(&bad_zip_path, &limits).is_err());

        // Valid ZIP container with malformed XML in Contents/section0.xml.
        let corrupt_xml_hwpx = build_hwpx_fixture(&[(
            "Contents/section0.xml",
            "<hp:sec><hp:t>unclosed</hp:wrong>",
        )]);
        let bad_xml_path = dir.path().join("corrupt_xml.hwpx");
        std::fs::write(&bad_xml_path, corrupt_xml_hwpx).unwrap();
        assert!(extract_text(&bad_xml_path, &limits).is_err());
    }

    #[test]
    fn would_download_false_for_local_and_missing_files() {
        let dir = TempDir::new("local");
        let existing = dir.path().join("local.txt");
        std::fs::write(&existing, "hello").unwrap();
        assert!(!would_download(&existing));

        let missing = dir.path().join("does-not-exist.txt");
        assert!(!would_download(&missing));
    }

    #[cfg(windows)]
    #[test]
    fn would_download_detects_offline_attribute() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;

        const ATTR_NORMAL: u32 = 0x0000_0080;
        const ATTR_OFFLINE: u32 = 0x0000_1000;

        let dir = TempDir::new("offline");
        let path = dir.path().join("cloud.txt");
        std::fs::write(&path, "placeholder").unwrap();

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let set_ok = unsafe { SetFileAttributesW(wide.as_ptr(), ATTR_OFFLINE) } != 0;
        if set_ok {
            let detected = would_download(&path);
            let res = extract_text(&path, &Limits::default());
            unsafe {
                SetFileAttributesW(wide.as_ptr(), ATTR_NORMAL);
            }
            assert!(detected);
            assert!(matches!(res, Err(ExtractError::CloudPlaceholder)));
        }
    }
}
