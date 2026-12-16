//! Win32 pieces of qfind. Anything here may block on the file system, so it
//! runs only in the service, in scanner child processes, or on worker
//! threads with a deadline: never on the UI thread.

pub mod changes;
pub mod dirinfo;
pub mod drives;
pub mod ntfs;
pub mod usn;

/// Null-terminated UTF-16 for Win32 calls.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// UTF-16 from Win32 to String. Unpaired surrogates become U+FFFD; callers
/// that need the exact name must keep the UTF-16 (decisions.md, Codex #12).
pub fn from_wide(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}
