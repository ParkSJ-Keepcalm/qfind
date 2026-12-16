use qfind_core::segment::{filetime_to_secs, flag, Segment, NONE};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::*;

#[derive(Debug, Default)]
pub struct ScanReport {
    pub items: u64,
    pub dir_errors: u64,
    pub elapsed_ms: u64,
    pub cancelled: bool,
}

struct Search(HANDLE);

impl Drop for Search {
    fn drop(&mut self) {
        unsafe { FindClose(self.0); }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn flags(attrs: u32) -> u8 {
    let mut f = 0;
    if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 { f |= flag::DIR; }
    if attrs & FILE_ATTRIBUTE_HIDDEN != 0 { f |= flag::HIDDEN; }
    if attrs & FILE_ATTRIBUTE_SYSTEM != 0 { f |= flag::SYSTEM; }
    f
}

fn directory(path: &str) -> io::Result<u32> {
    let attrs = unsafe { GetFileAttributesW(wide(path).as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    if attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        != FILE_ATTRIBUTE_DIRECTORY
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a non-reparse directory"));
    }
    Ok(attrs)
}

/// Enumerate a drive or absolute drive subdirectory without opening files.
/// As in EFU, the drive is implicit. Subdirectory prefix rows count toward items.
pub fn scan(root: &str, cancel: &AtomicBool, mut progress: impl FnMut(u64))
    -> io::Result<(Segment, ScanReport)>
{
    let start = Instant::now();
    let root = root.replace('/', "\\");
    let root = root.strip_prefix(r"\\?\").unwrap_or(&root);
    if !root.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || root.get(1..3) != Some(":\\") || root.contains(['\0', '*', '?'])
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected absolute drive path"));
    }
    let mut seg = Segment::new(root.as_bytes()[0].to_ascii_uppercase() - b'A');
    let mut report = ScanReport::default();
    let mut path = format!(r"\\?\{}", &root[..3]);
    let mut parent = NONE;
    for part in root[3..].split('\\').filter(|s| !s.is_empty()) {
        if part == "." || part == ".." || part.contains(':') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid path component"));
        }
        path.push_str(part);
        let attrs = directory(&path)?;
        parent = seg.push(part, parent, flags(attrs), 0, 0)
            .map_err(|e| io::Error::other(format!("{e:?}")))?;
        path.push('\\');
    }
    if parent == NONE { directory(&path)?; }
    let mut queue = VecDeque::from([(path, parent, true)]);
    'walk: while let Some((path, parent, is_root)) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) { break; }
        progress(seg.len() as u64);
        let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        let pattern = wide(&format!("{path}*"));
        let handle = unsafe {
            FindFirstFileExW(pattern.as_ptr(), FindExInfoBasic,
                (&mut data as *mut WIN32_FIND_DATAW).cast(), FindExSearchNameMatch,
                std::ptr::null(), FIND_FIRST_EX_LARGE_FETCH)
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) { continue; }
            if is_root { return Err(error); }
            report.dir_errors += 1;
            continue;
        }
        let search = Search(handle);
        loop {
            if cancel.load(Ordering::Relaxed) { break 'walk; }
            let end = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
            // One odd name (unpaired surrogate) must not fail the whole
            // drive: show it with U+FFFD and do not descend into it, since
            // the lossy name would not open (Claude, review of Codex scan).
            let raw = &data.cFileName[..end];
            let exact = String::from_utf16(raw).ok();
            let name = exact.clone().unwrap_or_else(|| String::from_utf16_lossy(raw));
            if name != "." && name != ".." {
                let attrs = data.dwFileAttributes;
                let dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                let size = (data.nFileSizeHigh as u64) << 32 | data.nFileSizeLow as u64;
                let t = data.ftLastWriteTime;
                let mtime = filetime_to_secs((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64);
                match seg.push(&name, parent, flags(attrs), if dir { 0 } else { size }, mtime) {
                    Ok(idx) => {
                        if dir && attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 && exact.is_some() {
                            queue.push_back((format!("{path}{name}\\"), idx, false));
                        }
                    }
                    Err(qfind_core::segment::PushError::Full) => {
                        return Err(io::Error::other("too many items for one drive"));
                    }
                    // Name too long or empty: skip this entry only.
                    Err(_) => {}
                }
                progress(seg.len() as u64);
            }
            if cancel.load(Ordering::Relaxed) { break 'walk; }
            if unsafe { FindNextFileW(search.0, &mut data) } == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
                    if is_root { return Err(error); }
                    report.dir_errors += 1;
                }
                break;
            }
        }
    }
    report.items = seg.len() as u64;
    report.cancelled = cancel.load(Ordering::Relaxed);
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok((seg, report))
}
