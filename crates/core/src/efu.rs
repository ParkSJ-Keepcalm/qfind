//! Read Everything file lists (EFU) into a segment.
//! Used for benchmarks and for importing existing lists; the real scanners
//! fill segments directly.

use crate::segment::{filetime_to_secs, flag, PushError, Segment, NONE};
use crate::text::fold;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader};

const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;
const ATTR_DIRECTORY: u32 = 0x10;
const MAX_COMPONENTS: usize = 16_384;

#[derive(Debug, Default)]
pub struct LoadReport {
    pub items: usize,
    /// Lines on another drive, without `X:\`, or with an unusable name.
    pub skipped: usize,
}

/// Load one drive's list. Lines for other drives are skipped and counted:
/// a segment never mixes drives.
pub fn load(path: &str) -> io::Result<(Segment, LoadReport)> {
    let reader = BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
    let mut seg: Option<Segment> = None;
    let mut report = LoadReport::default();
    // Folded folder path (no trailing '\') -> item. Folded because Windows
    // treats "Docs" and "docs" as the same folder.
    let mut dirs: HashMap<String, u32> = HashMap::new();
    // Placeholders created for parents the list had not mentioned yet.
    let mut placeholders: HashMap<u32, ()> = HashMap::new();
    for line in reader.lines().skip(1) {
        let line = line?;
        let Some((full, rest)) = split_quoted(&line) else { continue };
        let full = full.trim_end_matches('\\');
        // Windows paths stop at 32,767 chars, so more components than that
        // halved is corrupt input; it would also make ancestor lookup slow.
        if full.bytes().filter(|&b| b == b'\\').count() > MAX_COMPONENTS {
            report.skipped += 1;
            continue;
        }
        let Some(drive) = drive_of(full) else {
            report.skipped += 1;
            continue;
        };
        let seg = seg.get_or_insert_with(|| Segment::new(drive));
        if seg.drive != drive {
            report.skipped += 1;
            continue;
        }
        let mut fields = rest.split(',');
        let size: u64 = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let mtime: u64 = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let _created = fields.next();
        let attrs: u32 = fields.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        let Some((parent_path, name)) = full.rsplit_once('\\') else {
            report.skipped += 1; // the drive root itself
            continue;
        };
        let mut f = 0;
        if attrs & ATTR_DIRECTORY != 0 {
            f |= flag::DIR;
        }
        if attrs & ATTR_HIDDEN != 0 {
            f |= flag::HIDDEN;
        }
        if attrs & ATTR_SYSTEM != 0 {
            f |= flag::SYSTEM;
        }
        let mtime = filetime_to_secs(mtime);
        let result = (|| -> Result<(), PushError> {
            let parent = ensure_dir(seg, &mut dirs, &mut placeholders, parent_path)?;
            if f & flag::DIR != 0 {
                let key = fold(full);
                if let Some(&idx) = dirs.get(&key) {
                    if placeholders.remove(&idx).is_some() {
                        seg.set_meta(idx, f, mtime); // real row for a placeholder
                    }
                    return Ok(());
                }
                let idx = seg.push(name, parent, f, 0, mtime)?;
                dirs.insert(key, idx);
            } else {
                seg.push(name, parent, f, size, mtime)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => report.items += 1,
            Err(PushError::Full) => {
                return Err(io::Error::new(io::ErrorKind::OutOfMemory, "segment full"))
            }
            Err(_) => report.skipped += 1,
        }
    }
    let mut seg = seg.unwrap_or_default();
    seg.shrink_to_fit();
    Ok((seg, report))
}

/// `X:\...` -> drive index. UNC and relative paths are rejected.
fn drive_of(path: &str) -> Option<u8> {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        Some(b[0].to_ascii_uppercase() - b'A')
    } else {
        None
    }
}

/// Parent folder item for `path` ("G:\a\b"), creating placeholder folders for
/// ancestors the list did not mention first. Iterative: a hostile list with
/// thousands of levels must not overflow the stack. Drive root is NONE.
fn ensure_dir(
    seg: &mut Segment,
    dirs: &mut HashMap<String, u32>,
    placeholders: &mut HashMap<u32, ()>,
    path: &str,
) -> Result<u32, PushError> {
    // Walk up to the nearest folder we already know.
    let mut missing: Vec<&str> = Vec::new();
    let mut cur = path;
    let mut parent = NONE;
    while let Some((up, _)) = cur.rsplit_once('\\') {
        if let Some(&idx) = dirs.get(&fold(cur)) {
            parent = idx;
            break;
        }
        missing.push(cur);
        cur = up;
    }
    // Create the missing ones top-down.
    for p in missing.into_iter().rev() {
        let name = p.rsplit_once('\\').map_or(p, |(_, n)| n);
        let idx = seg.push(name, parent, flag::DIR, 0, 0)?;
        dirs.insert(fold(p), idx);
        placeholders.insert(idx, ());
        parent = idx;
    }
    Ok(parent)
}

fn split_quoted(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some((&rest[..end], rest[end + 1..].strip_prefix(',').unwrap_or("")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_str(text: &str) -> (Segment, LoadReport) {
        let dir = std::env::temp_dir().join(format!("qfind-efu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{}.efu", text.len()));
        std::fs::write(&file, text).unwrap();
        let out = load(file.to_str().unwrap()).unwrap();
        let _ = std::fs::remove_file(&file);
        out
    }

    #[test]
    fn child_before_folder_keeps_folder_metadata() {
        let (s, r) = load_str(
            "Filename,Size,Date Modified,Date Created,Attributes\n\
             \"G:\\A\\b.txt\",5,0,0,32\n\
             \"G:\\a\",,133000000000000000,0,18\n\
             \"D:\\other.txt\",1,0,0,32\n\
             \"\\\\server\\x\",1,0,0,32\n",
        );
        assert_eq!((r.items, r.skipped), (2, 2));
        assert_eq!(s.live_count(), 2, "folder row reused the placeholder");
        let folder = s.parent(1);
        assert!(s.flags(folder) & flag::HIDDEN != 0);
        assert!(s.mtime(folder) > 0);
        assert_eq!(s.display_path(1).unwrap(), "G:\\A\\b.txt");
    }

    #[test]
    fn very_deep_list_does_not_overflow() {
        let deep = format!("G:{}\\f.txt", "\\d".repeat(3_000));
        let too_deep = format!("G:{}\\f.txt", "\\d".repeat(MAX_COMPONENTS + 1));
        let (s, r) = load_str(&format!("h\n\"{deep}\",1,0,0,32\n\"{too_deep}\",1,0,0,32\n"));
        assert_eq!((r.items, r.skipped), (1, 1));
        assert_eq!(s.live_count(), 3_001);
    }
}
