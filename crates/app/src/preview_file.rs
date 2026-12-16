use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::{
    fs::{MetadataExt, OpenOptionsExt},
    io::{AsRawHandle, FromRawHandle},
};
use std::ptr::null;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, GENERIC_READ, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::*;

use super::{preview_image, w};

const TEXT_LIMIT: usize = 64 * 1024;
const IMAGE_LIMIT: usize = 12 * 1024 * 1024;
pub const CLOUD: &str = "클라우드 파일은 내려받지 않도록 미리보기를 하지 않습니다";
const LINK: &str = "연결된 경로는 미리보기를 표시할 수 없습니다";
const UNAVAILABLE: &str = "파일을 읽을 수 없습니다";
const LARGE_IMAGE: &str = "이미지가 너무 커서 미리보기를 표시할 수 없습니다";
const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const OPEN_FLAGS: u32 = FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Image,
    Other,
}

pub fn classify(ext: &str) -> Kind {
    match ext {
        "txt" | "md" | "markdown" | "csv" | "tsv" | "log" | "json" | "jsonl" | "xml" | "ini" | "cfg" | "conf"
        | "toml" | "yaml" | "yml" | "html" | "htm" | "css" | "js" | "jsx" | "ts" | "tsx" | "rs" | "py" | "c"
        | "h" | "cc" | "cpp" | "hpp" | "cs" | "java" | "kt" | "go" | "rb" | "php" | "lua" | "sh" | "ps1"
        | "bat" | "cmd" | "sql" => Kind::Text,
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "tif" | "tiff" => Kind::Image,
        _ => Kind::Other,
    }
}

pub enum Body {
    Text(Box<str>),
    Image(preview_image::Bitmap),
}

pub fn read(
    path: &str,
    drive: u8,
    kind: Kind,
    bounds: (u32, u32),
    cancelled: impl Fn() -> bool,
) -> Result<Body, &'static str> {
    let file = open_local(path, drive, &cancelled)?;
    if cancelled() {
        return Err(UNAVAILABLE);
    }
    match kind {
        Kind::Text => {
            let bytes = read_prefix(file, TEXT_LIMIT).map_err(io_reason)?;
            Ok(Body::Text(decode(&bytes)))
        }
        Kind::Image => {
            let size = file.metadata().map_err(io_reason)?.len();
            if size > IMAGE_LIMIT as u64 {
                return Err(LARGE_IMAGE);
            }
            let mut bytes = Vec::with_capacity(size as usize + 1);
            file.take(size + 1).read_to_end(&mut bytes).map_err(io_reason)?;
            if bytes.len() as u64 > size {
                return Err("파일 크기가 바뀌었습니다");
            }
            if cancelled() {
                return Err(UNAVAILABLE);
            }
            preview_image::decode(&mut bytes, bounds)
                .map(Body::Image)
                .map_err(|e| match e {
                    preview_image::Error::TooLarge => LARGE_IMAGE,
                    preview_image::Error::Decode => "이미지를 읽을 수 없습니다 (형식 또는 코덱 확인)",
                })
        }
        Kind::Other => unreachable!(),
    }
}

fn skip(cloud: bool, attributes: u32) -> bool {
    cloud
        || attributes
            & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
            != 0
}

pub fn drive_reason(cloud: bool) -> Option<&'static str> {
    skip(cloud, 0).then_some(CLOUD)
}

fn check_attributes(attributes: u32) -> Result<(), &'static str> {
    if skip(false, attributes) {
        return Err(CLOUD);
    }
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(LINK);
    }
    Ok(())
}

fn open_local(path: &str, drive: u8, cancelled: impl Fn() -> bool) -> Result<File, &'static str> {
    let root = format!("{}:\\", (b'A' + drive) as char);
    let rest = path.strip_prefix(&root).ok_or(UNAVAILABLE)?;
    if rest.contains(['*', '?', ':', '/', '\0', '\u{fffd}'])
        || rest.split('\\').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(UNAVAILABLE);
    }
    let mut volume = [0u16; 64];
    let root = w(&root);
    // Bind the path to a local volume, even if the letter is reassigned during the request.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != 3  // DRIVE_FIXED
        || unsafe { GetVolumeNameForVolumeMountPointW(root.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) } == 0
    {
        return Err(CLOUD);
    }
    let mut full = String::from_utf16_lossy(&volume[..volume.iter().position(|&c| c == 0).ok_or(UNAVAILABLE)?]);
    let mut names = rest.split('\\').peekable();
    while let Some(name) = names.next() {
        if cancelled() {
            return Err(UNAVAILABLE);
        }
        if !full.ends_with('\\') {
            full.push('\\');
        }
        full.push_str(name);
        let wide = w(&full);
        let attributes = if names.peek().is_some() {
            let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
            if attrs == INVALID_FILE_ATTRIBUTES {
                return Err(io_reason(io::Error::last_os_error()));
            }
            attrs
        } else {
            // RECALL_ON_OPEN is exposed by directory enumeration, including FindFirstFileW.
            let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
            let found = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
            if found == INVALID_HANDLE_VALUE {
                return Err(io_reason(io::Error::last_os_error()));
            }
            unsafe { FindClose(found) };
            data.dwFileAttributes
        };
        check_attributes(attributes)?;
    }
    if cancelled() {
        return Err(UNAVAILABLE);
    }
    let metadata_handle = OpenOptions::new()
        .access_mode(0)
        .share_mode(SHARE)
        .custom_flags(OPEN_FLAGS)
        .open(&full)
        .map_err(io_reason)?;
    let mut metadata: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(metadata_handle.as_raw_handle(), &mut metadata) } == 0 {
        return Err(io_reason(io::Error::last_os_error()));
    }
    check_attributes(metadata.dwFileAttributes)?;
    if metadata.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(UNAVAILABLE);
    }

    // Verify where the metadata open landed before granting data access to that object.
    let expected = w(&full);
    let mut actual = vec![0u16; expected.len()];
    let len = unsafe {
        GetFinalPathNameByHandleW(
            metadata_handle.as_raw_handle(),
            actual.as_mut_ptr(),
            actual.len() as u32,
            VOLUME_NAME_GUID,
        )
    };
    if len as usize != expected.len() - 1 || actual != expected {
        return Err(LINK);
    }
    if cancelled() {
        return Err(UNAVAILABLE);
    }

    let mut id: FILE_ID_DESCRIPTOR = unsafe { std::mem::zeroed() };
    id.dwSize = std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32;
    id.Type = FileIdType;
    id.Anonymous.FileId = ((i64::from(metadata.nFileIndexHigh)) << 32) | i64::from(metadata.nFileIndexLow);
    let handle = unsafe {
        OpenFileById(
            metadata_handle.as_raw_handle(),
            &id,
            GENERIC_READ,
            SHARE,
            null(),
            OPEN_FLAGS,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io_reason(io::Error::last_os_error()));
    }
    let file = unsafe { File::from_raw_handle(handle) };
    check_attributes(file.metadata().map_err(io_reason)?.file_attributes())?;
    Ok(file)
}

fn io_reason(e: io::Error) -> &'static str {
    match e.raw_os_error().map(|code| code as u32) {
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION | ERROR_ACCESS_DENIED) => {
            "파일이 잠겨 있거나 읽기 권한이 없습니다"
        }
        _ if e.kind() == io::ErrorKind::NotFound => "파일을 찾을 수 없습니다",
        _ => UNAVAILABLE,
    }
}

fn read_prefix(input: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(limit as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Box<str> {
    let text = if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        String::from_utf8_lossy(rest)
    } else if let Some(rest) = bytes.strip_prefix(&[0xff, 0xfe]) {
        encoding_rs::UTF_16LE.decode_without_bom_handling(rest).0
    } else if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        encoding_rs::UTF_16BE.decode_without_bom_handling(rest).0
    } else {
        match std::str::from_utf8(bytes) {
            Ok(s) => s.into(),
            // A capped read can end partway through a UTF-8 character.
            Err(e) if bytes.len() == TEXT_LIMIT && e.error_len().is_none() => {
                std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap().into()
            }
            Err(_) => encoding_rs::EUC_KR.decode_without_bom_handling(bytes).0,
        }
    };
    text[..text.floor_char_boundary(TEXT_LIMIT)].into()
}

#[test]
fn encodings() {
    for bytes in [
        b"\xed\x95\x9c\xea\xb8\x80".as_slice(),
        b"\xef\xbb\xbf\xed\x95\x9c\xea\xb8\x80",
        b"\xff\xfe\x5c\xd5\x00\xae",
        b"\xfe\xff\xd5\x5c\xae\x00",
        b"\xc7\xd1\xb1\xdb",
    ] {
        assert_eq!(&*decode(bytes), "한글");
    }
    assert_eq!(&*decode(b"\x81\x41"), "갂");
}

#[test]
fn text_cap() {
    let mut input = io::Cursor::new(vec![b'a'; TEXT_LIMIT + 100]);
    input.get_mut()[TEXT_LIMIT - 1..TEXT_LIMIT + 2].copy_from_slice("한".as_bytes());
    let bytes = read_prefix(&mut input, TEXT_LIMIT).unwrap();
    assert_eq!(input.position(), TEXT_LIMIT as u64);
    assert_eq!(&*decode(&bytes), "a".repeat(TEXT_LIMIT - 1));
    assert_eq!(decode(&[0xc7, 0xd1].repeat(TEXT_LIMIT / 2)).len(), TEXT_LIMIT - 1);
}

#[test]
fn extension_and_placeholder_flags() {
    assert_eq!(classify("rs"), Kind::Text);
    assert_eq!(classify("csv"), Kind::Text);
    assert_eq!(classify("webp"), Kind::Image);
    assert_eq!(classify("tif"), Kind::Image);
    assert_eq!(classify("hwpx"), Kind::Other);
    assert_eq!(classify(""), Kind::Other);
    assert_eq!(drive_reason(true), Some(CLOUD));
    assert_eq!(drive_reason(false), None);
    for flag in [
        FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    ] {
        assert_eq!(check_attributes(FILE_ATTRIBUTE_ARCHIVE | flag), Err(CLOUD));
    }
    assert_eq!(check_attributes(FILE_ATTRIBUTE_ARCHIVE), Ok(()));
    assert_eq!(check_attributes(FILE_ATTRIBUTE_REPARSE_POINT), Err(LINK));
}

#[test]
fn previews_local_text_with_an_open_writer() {
    use std::io::Write;
    use std::path::Path;

    let path = std::env::temp_dir().join(format!("qfind-preview-{}.txt", std::process::id()));
    let path_str = path.to_str().unwrap();
    let drive = path_str.as_bytes()[0].to_ascii_uppercase() - b'A';
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(SHARE)
        .open(&path)
        .unwrap();
    struct Cleanup<'a>(&'a Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _cleanup = Cleanup(&path);
    writer.write_all(b"\xc7\xd1\xb1\xdb").unwrap();
    let result = read(path_str, drive, Kind::Text, (320, 400), || false);
    assert!(
        matches!(result, Ok(Body::Text(ref text)) if text.as_ref() == "한글"),
        "{:?}",
        result.err()
    );
}
