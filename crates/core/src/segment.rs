//! One drive's worth of index, stored as columns.
//!
//! Each drive is its own segment so a cloud rescan can build a fresh segment
//! off to the side and swap it in whole (design §4: "새 세대를 만들어 교체"),
//! while a local NTFS segment is patched in place from USN batches.
//!
//! Common items need 14.5 bytes of fixed columns plus name arenas,
//! sparse spelling/shadow offsets and rare size, name and parent exceptions.

use crate::columns::{Names, Offsets, Parents, Sizes};
use crate::text::{chosung_shadow, fold};

pub const NONE: u32 = u32::MAX;

/// Item numbers must fit the 27 bits a search `Hit` keeps for them.
pub const MAX_ITEMS: usize = 1 << 27;

/// Windows names are at most 255 UTF-16 units (≤ 765 UTF-8 bytes); anything
/// far longer is corrupt input, not a file name.
pub const MAX_NAME_BYTES: usize = 4096;

/// Deeper than any real path (Windows long paths stop at 32,767 chars).
const MAX_DEPTH: usize = 16_384;

pub mod flag {
    pub const DIR: u8 = 1;
    pub const HIDDEN: u8 = 2;
    pub const SYSTEM: u8 = 4;
    pub const DELETED: u8 = 8;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    /// The segment already holds MAX_ITEMS items or 4 GiB of names.
    Full,
    NameTooLong,
    EmptyName,
}

/// FILETIME of 1970-01-01. Times are kept as seconds since then in a u32
/// (until 2106). 0 = unknown; anything before 1970 is stored as 1.
pub const FILETIME_1970: u64 = 116_444_736_000_000_000;

pub fn filetime_to_secs(ft: u64) -> u32 {
    if ft == 0 {
        0
    } else if ft <= FILETIME_1970 {
        1
    } else {
        ((ft - FILETIME_1970) / 10_000_000).clamp(1, u32::MAX as u64) as u32
    }
}

#[derive(Default)]
pub struct Segment {
    /// Drive letter index: 0 = A:, 2 = C:, ...
    pub drive: u8,
    pub(crate) names: Vec<u8>,
    pub(crate) name_refs: Names,
    /// Same length as the name, in `shadows`; NONE when the name has no Hangul.
    pub(crate) shadow_off: Offsets,
    pub(crate) shadows: Vec<u8>,
    /// Original spelling as a case mask or a length followed by the original bytes.
    pub(crate) orig_off: Offsets,
    pub(crate) origs: Vec<u8>,
    orig_wire_bytes: usize,
    pub(crate) flags: Vec<u8>,
    /// Item index of the parent folder; NONE for top-level items.
    pub(crate) parent: Parents,
    pub(crate) size: Sizes,
    pub(crate) mtime: Vec<u32>,
    pub(crate) live: usize,
    dead_bytes: usize,
}

/// Make room for `extra` more elements, growing by 1/16 (at least 4096
/// elements) instead of doubling. See `Segment::push`.
pub(crate) fn room<T>(v: &mut Vec<T>, extra: usize) {
    if v.capacity() - v.len() < extra {
        v.reserve_exact((v.len() / 16).max(4096).max(extra));
    }
}

fn arena_room(arena: &[u8], extra: usize) -> Result<u32, PushError> {
    let off = arena.len();
    // NONE is reserved as "absent", so the last offset must stay below it.
    if off + extra >= NONE as usize {
        return Err(PushError::Full);
    }
    Ok(off as u32)
}

const CASE_MASK: u16 = 1 << 15;

fn original_header(folded: &[u8], original: &[u8]) -> u16 {
    if folded.len() == original.len() {
        let mut mask = 0;
        for (i, (&f, &o)) in folded.iter().zip(original).rev().enumerate() {
            if f == o { continue; }
            if i >= 15 || !o.is_ascii_uppercase() || o.to_ascii_lowercase() != f { return original.len() as u16; }
            mask |= 1 << i;
        }
        return CASE_MASK | mask;
    }
    original.len() as u16
}

fn original_bytes(header: u16) -> usize {
    2 + if header & CASE_MASK == 0 { header as usize } else { 0 }
}

impl Segment {
    pub fn new(drive: u8) -> Self {
        assert!(drive < 26, "drive index out of range");
        Segment { drive, ..Default::default() }
    }

    /// Slots, including deleted ones.
    pub fn len(&self) -> usize {
        self.flags.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    pub fn live_count(&self) -> usize {
        self.live
    }

    pub fn drive_letter(&self) -> char {
        (b'A' + self.drive) as char
    }

    /// Append an item. `name` is the on-disk spelling.
    ///
    /// Columns grow by 1/16 of their size, not the usual doubling: a loaded
    /// snapshot has exact-size columns, and doubling them all on the first
    /// live change would add ~100 MB for C: alone (measured: 104 -> 206 MB).
    pub fn push(
        &mut self,
        name: &str,
        parent: u32,
        flags: u8,
        size: u64,
        mtime: u32,
    ) -> Result<u32, PushError> {
        if name.is_empty() {
            return Err(PushError::EmptyName);
        }
        if self.len() >= MAX_ITEMS {
            return Err(PushError::Full);
        }
        let folded = fold(name);
        if folded.len() > MAX_NAME_BYTES || name.len() > MAX_NAME_BYTES {
            return Err(PushError::NameTooLong);
        }
        let shadow = chosung_shadow(&folded);
        let differs = folded != name;
        let header = if differs { original_header(folded.as_bytes(), name.as_bytes()) } else { 0 };
        // Check every arena before touching any, so a failure leaves all
        // columns the same length.
        let name_off = arena_room(&self.names, folded.len())?;
        let shadow_off = match &shadow {
            Some(s) => arena_room(&self.shadows, s.len())?,
            None => NONE,
        };
        let orig_off = if differs { self.original_room(header, name.len())? } else { NONE };

        let idx = self.len() as u32;
        room(&mut self.flags, 1);
        room(&mut self.mtime, 1);
        room(&mut self.names, folded.len());
        self.name_refs.push(name_off, folded.len() as u16);
        self.names.extend_from_slice(folded.as_bytes());
        if let Some(s) = shadow {
            self.shadow_off.set(idx as usize, shadow_off);
            room(&mut self.shadows, s.len());
            self.shadows.extend_from_slice(s.as_bytes());
        }
        if differs {
            self.orig_off.set(idx as usize, orig_off);
            self.push_original(header, name.as_bytes());
        }
        self.flags.push(flags & !flag::DELETED);
        self.parent.push(parent);
        self.size.push(size);
        self.mtime.push(mtime);
        self.live += 1;
        Ok(idx)
    }

    /// Mark an item deleted. Its slot stays so other item numbers do not move.
    pub fn delete(&mut self, idx: u32) {
        let f = &mut self.flags[idx as usize];
        if *f & flag::DELETED == 0 {
            *f |= flag::DELETED;
            self.live -= 1;
        }
    }

    /// Give an existing item a new name in place: the slot, its children and
    /// every result that points at it stay valid (Codex #5). The old name
    /// bytes become garbage, counted in `dead_bytes` for later compaction.
    pub fn rename(&mut self, idx: u32, name: &str) -> Result<(), PushError> {
        if name.is_empty() {
            return Err(PushError::EmptyName);
        }
        let folded = fold(name);
        if folded.len() > MAX_NAME_BYTES || name.len() > MAX_NAME_BYTES {
            return Err(PushError::NameTooLong);
        }
        let i = idx as usize;
        if self.folded(idx) == folded.as_bytes() && self.with_display_name(idx, |old| old == name) {
            return Ok(());
        }
        let shadow = chosung_shadow(&folded);
        let differs = folded != name;
        let header = if differs { original_header(folded.as_bytes(), name.as_bytes()) } else { 0 };
        let name_off = arena_room(&self.names, folded.len())?;
        let shadow_off = match &shadow {
            Some(s) => arena_room(&self.shadows, s.len())?,
            None => NONE,
        };
        let orig_off = if differs { self.original_room(header, name.len())? } else { NONE };

        let (_, len) = self.name_refs.get(i);
        self.dead_bytes += len;
        if self.shadow_off.get(i) != NONE {
            self.dead_bytes += len;
        }
        let old = self.orig_off.get(i);
        if old != NONE {
            self.dead_bytes += original_bytes(self.original_header_at(old));
        }
        self.name_refs.set(i, name_off, folded.len() as u16);
        room(&mut self.names, folded.len());
        self.names.extend_from_slice(folded.as_bytes());
        self.shadow_off.set(i, shadow_off);
        if let Some(s) = shadow {
            room(&mut self.shadows, s.len());
            self.shadows.extend_from_slice(s.as_bytes());
        }
        self.orig_off.set(i, orig_off);
        if differs {
            self.push_original(header, name.as_bytes());
        }
        Ok(())
    }

    /// Bytes of names no item uses any more. When this passes ~30% of the
    /// arenas, build a compacted copy in the background and swap it in.
    pub fn dead_bytes(&self) -> usize {
        self.dead_bytes
    }

    /// Re-point an item's parent. Refuses a parent that is out of range or
    /// the item itself; deeper cycles are caught by the bounded path walk.
    pub fn set_parent(&mut self, idx: u32, parent: u32) -> bool {
        if parent != NONE && (parent as usize >= self.len() || parent == idx) {
            return false;
        }
        self.parent.set(idx as usize, parent);
        true
    }

    /// Update size of an existing item.
    pub fn set_size(&mut self, idx: u32, size: u64) {
        self.size.set(idx as usize, size);
    }

    /// Update attributes and time of an existing item (DELETED is kept as is).
    pub fn set_meta(&mut self, idx: u32, flags: u8, mtime: u32) {
        let i = idx as usize;
        self.flags[i] = (self.flags[i] & flag::DELETED) | (flags & !flag::DELETED);
        self.mtime[i] = mtime;
    }

    #[inline]
    pub fn flags(&self, idx: u32) -> u8 {
        self.flags[idx as usize]
    }

    #[inline]
    pub fn parent(&self, idx: u32) -> u32 {
        self.parent.get(idx as usize)
    }

    #[inline]
    pub fn size(&self, idx: u32) -> u64 {
        self.size.get(idx as usize)
    }

    /// Seconds since 1970; 0 = unknown.
    #[inline]
    pub fn mtime(&self, idx: u32) -> u32 {
        self.mtime[idx as usize]
    }

    #[inline]
    pub fn is_live(&self, idx: u32) -> bool {
        self.flags[idx as usize] & flag::DELETED == 0
    }

    #[inline]
    pub fn is_dir(&self, idx: u32) -> bool {
        self.flags[idx as usize] & flag::DIR != 0
    }

    /// Folded (lowercase NFC) name bytes.
    #[inline]
    pub fn folded(&self, idx: u32) -> &[u8] {
        let (off, len) = self.name_refs.get(idx as usize);
        &self.names[off..off + len]
    }

    /// Chosung shadow bytes, same length as `folded`. Names without Hangul
    /// syllables are their own shadow.
    #[inline]
    pub fn shadow(&self, idx: u32) -> &[u8] {
        self.shadow_with_name(idx, self.folded(idx))
    }

    #[inline]
    pub(crate) fn shadow_with_name<'a>(&'a self, idx: u32, folded: &'a [u8]) -> &'a [u8] {
        match self.shadow_off.get(idx as usize) {
            NONE => folded,
            off => &self.shadows[off as usize..off as usize + folded.len()],
        }
    }

    fn original_header_at(&self, off: u32) -> u16 {
        let o = off as usize;
        u16::from_le_bytes([self.origs[o], self.origs[o + 1]])
    }

    fn original_room(&self, header: u16, len: usize) -> Result<u32, PushError> {
        if self.orig_wire_bytes + 2 + len >= NONE as usize { return Err(PushError::Full); }
        arena_room(&self.origs, original_bytes(header))
    }

    fn push_original(&mut self, header: u16, name: &[u8]) {
        self.orig_wire_bytes += 2 + name.len();
        room(&mut self.origs, original_bytes(header));
        self.origs.extend_from_slice(&header.to_le_bytes());
        if header & CASE_MASK == 0 { self.origs.extend_from_slice(name); }
    }

    pub(crate) fn import_original(&mut self, i: usize, name: &[u8]) -> Option<u32> {
        if name.len() > MAX_NAME_BYTES { return None; }
        let header = original_header(self.folded(i as u32), name);
        let off = self.original_room(header, name.len()).ok()?;
        self.push_original(header, name);
        Some(off)
    }

    pub(crate) fn original_len(&self, idx: u32, off: u32) -> usize {
        let header = self.original_header_at(off);
        if header & CASE_MASK != 0 { self.name_refs.get(idx as usize).1 } else { header as usize }
    }

    pub fn with_display_name<T>(&self, idx: u32, use_name: impl FnOnce(&str) -> T) -> T {
        let off = self.orig_off.get(idx as usize);
        if off == NONE {
            return use_name(std::str::from_utf8(self.folded(idx)).unwrap_or(""));
        }
        let header = self.original_header_at(off);
        if header & CASE_MASK == 0 {
            let start = off as usize + 2;
            return use_name(std::str::from_utf8(&self.origs[start..start + header as usize]).unwrap_or(""));
        }
        let folded = self.folded(idx);
        fn expand(bytes: &mut [u8], folded: &[u8], header: u16) {
            bytes.copy_from_slice(folded);
            let mut mask = header & !CASE_MASK;
            while mask != 0 {
                let i = mask.trailing_zeros() as usize;
                bytes[bytes.len() - 1 - i].make_ascii_uppercase();
                mask &= mask - 1;
            }
        }
        let mut short = [0; 64];
        let mut long;
        let out = if let Some(out) = short.get_mut(..folded.len()) {
            out
        } else {
            long = vec![0; folded.len()];
            &mut long
        };
        expand(out, folded, header);
        use_name(std::str::from_utf8(out).unwrap_or(""))
    }

    /// Name as spelled on disk. Case-only originals are expanded on demand.
    pub fn display_name(&self, idx: u32) -> String {
        self.with_display_name(idx, str::to_owned)
    }

    /// Full path as spelled on disk, e.g. `C:\Users\x\a.txt`. `None` when the
    /// parent chain is broken (cycle or bad index): never a wrong path.
    pub fn display_path(&self, idx: u32) -> Option<String> {
        self.build_path(idx, self.drive_letter(), |s, i, out| {
            s.with_display_name(i, |name| out.extend_from_slice(name.as_bytes()));
        })
    }

    /// Folded full path (lowercase drive letter too), for `\` path terms.
    pub fn folded_path(&self, idx: u32) -> Option<String> {
        self.build_path(idx, self.drive_letter().to_ascii_lowercase(), |s, i, out| out.extend_from_slice(s.folded(i)))
    }

    pub(crate) fn append_folded_path(&self, idx: u32, out: &mut Vec<u8>) -> bool {
        self.append_path(idx, self.drive_letter().to_ascii_lowercase(), out, |s, i, out| out.extend_from_slice(s.folded(i)))
    }

    /// Folder that contains the item, as spelled on disk, e.g. `C:\Users\x`.
    pub fn display_parent_path(&self, idx: u32) -> Option<String> {
        match self.parent(idx) {
            NONE => Some(format!("{}:\\", self.drive_letter())),
            p => self.display_path(p),
        }
    }

    fn build_path(
        &self,
        idx: u32,
        letter: char,
        part: impl Fn(&Self, u32, &mut Vec<u8>),
    ) -> Option<String> {
        let mut out = Vec::new();
        self.append_path(idx, letter, &mut out, part).then(|| String::from_utf8(out).ok()).flatten()
    }

    fn append_path(&self, idx: u32, letter: char, out: &mut Vec<u8>, part: impl Fn(&Self, u32, &mut Vec<u8>)) -> bool {
        let mut chain = [0; 16];
        let mut deep = Vec::new();
        let mut len = 0;
        let mut cur = idx;
        while cur != NONE {
            // Bounded walk: a corrupt parent chain must never hang the UI.
            if (cur as usize) >= self.len() || len == MAX_DEPTH {
                return false;
            }
            if let Some(slot) = chain.get_mut(len) { *slot = cur } else { deep.push(cur) }
            len += 1;
            cur = self.parent(cur);
        }
        out.reserve(len * 16 + 3);
        out.push(letter as u8);
        out.push(b':');
        for &i in chain[..len.min(chain.len())].iter().chain(&deep).rev() {
            out.push(b'\\');
            part(self, i, out);
        }
        true
    }

    /// Bytes held by this segment's arrays (not peak process memory).
    pub fn heap_bytes(&self) -> usize {
        self.heap_columns().iter().map(|(_, (_, cap))| cap).sum()
    }

    /// Logical lengths and allocated capacities in bytes.
    pub fn heap_columns(&self) -> [(&'static str, (usize, usize)); 10] {
        fn bytes<T>(v: &Vec<T>) -> (usize, usize) {
            let size = std::mem::size_of::<T>();
            (v.len() * size, v.capacity() * size)
        }
        [
            ("names", bytes(&self.names)), ("name refs", self.name_refs.heap_bytes()),
            ("shadow offsets", self.shadow_off.heap_bytes()), ("shadows", bytes(&self.shadows)),
            ("original offsets", self.orig_off.heap_bytes()), ("originals", bytes(&self.origs)),
            ("flags", bytes(&self.flags)), ("parents", self.parent.heap_bytes()),
            ("sizes", self.size.heap_bytes()), ("mtime", bytes(&self.mtime)),
        ]
    }

    pub fn shrink_to_fit(&mut self) {
        self.names.shrink_to_fit();
        self.shadows.shrink_to_fit();
        self.origs.shrink_to_fit();
        self.name_refs.shrink_to_fit();
        self.shadow_off.shrink_to_fit();
        self.orig_off.shrink_to_fit();
        self.flags.shrink_to_fit();
        self.parent.shrink_to_fit();
        self.size.shrink_to_fit();
        self.mtime.shrink_to_fit();
    }

    #[cfg(test)]
    pub(crate) fn corrupt_parent(&mut self, idx: u32, parent: u32) {
        self.parent.set(idx as usize, parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_names() {
        let mut s = Segment::new(2);
        let users = s.push("Users", NONE, flag::DIR, 0, 0).unwrap();
        let doc = s.push("가정통신문.HWP", users, 0, 10, 0).unwrap();
        assert_eq!(s.display_path(doc).unwrap(), "C:\\Users\\가정통신문.HWP");
        assert_eq!(s.folded_path(doc).unwrap(), "c:\\users\\가정통신문.hwp");
        assert_eq!(s.display_parent_path(doc).unwrap(), "C:\\Users");
        assert_eq!(s.shadow(doc), "ㄱㅈㅌㅅㅁ.hwp".as_bytes());
        assert_eq!(s.shadow(users), b"users");
        s.delete(doc);
        s.delete(doc);
        assert!(!s.is_live(doc));
        assert_eq!(s.live_count(), 1);
    }

    #[test]
    fn deep_paths_are_whole_and_cycles_fail() {
        let mut s = Segment::new(2);
        let mut p = NONE;
        for _ in 0..200 {
            p = s.push("d", p, flag::DIR, 0, 0).unwrap();
        }
        assert_eq!(s.display_path(p).unwrap().len(), 2 + 200 * 2);
        s.corrupt_parent(0, p); // root now points at the deepest folder
        assert!(s.display_path(p).is_none());
        s.corrupt_parent(0, 9_999_999);
        assert!(s.display_path(p).is_none());
    }

    #[test]
    fn push_rejects_bad_input_and_keeps_columns_aligned() {
        let mut s = Segment::new(2);
        assert_eq!(s.push("", NONE, 0, 0, 0), Err(PushError::EmptyName));
        let long = "a".repeat(MAX_NAME_BYTES + 1);
        assert_eq!(s.push(&long, NONE, 0, 0, 0), Err(PushError::NameTooLong));
        let i = s.push("x", NONE, flag::DELETED, 0, 0).unwrap();
        assert!(s.is_live(i), "push must not create a deleted item");
        assert_eq!((s.len(), s.live_count()), (1, 1));
    }

    #[test]
    fn rename_in_place_keeps_children() {
        let mut s = Segment::new(2);
        let dir = s.push("Docs", NONE, flag::DIR, 0, 0).unwrap();
        let f = s.push("a.txt", dir, 0, 0, 0).unwrap();
        s.rename(dir, "학교문서").unwrap();
        assert_eq!(s.display_path(f).unwrap(), "C:\\학교문서\\a.txt");
        assert_eq!(s.shadow(dir), "ㅎㄱㅁㅅ".as_bytes());
        assert!(s.dead_bytes() > 0);
        s.rename(f, "B.TXT").unwrap();
        assert_eq!(s.display_name(f), "B.TXT");
        assert_eq!(s.folded(f), b"b.txt");
    }

    #[test]
    fn changing_sparse_names_preserves_neighbours() {
        let mut s = Segment::new(2);
        for i in 0..=crate::columns::PAGE + 1 {
            let name = if i % 2 == 0 { "학교.PDF" } else { "plain.txt" };
            s.push(name, NONE, 0, 0, 0).unwrap();
        }
        let edge = crate::columns::PAGE as u32;
        s.rename(edge - 1, "회의록.TXT").unwrap();
        s.rename(edge, "plain.txt").unwrap();
        s.rename(edge + 1, "Plan.pdf").unwrap();
        assert_eq!(s.shadow(edge - 1), "ㅎㅇㄹ.txt".as_bytes());
        assert_eq!(s.shadow(edge), b"plain.txt");
        assert_eq!(s.display_name(edge + 1), "Plan.pdf");
        assert_eq!(s.display_name(edge - 2), "학교.PDF");
        let next = s.push("끝.TXT", NONE, 0, 0, 0).unwrap();
        assert_eq!(s.display_name(next), "끝.TXT");
        assert_eq!(s.shadow(next), "ㄲ.txt".as_bytes());
    }

    #[test]
    fn times() {
        assert_eq!(filetime_to_secs(0), 0);
        assert_eq!(filetime_to_secs(FILETIME_1970 - 1), 1);
        assert_eq!(filetime_to_secs(FILETIME_1970 + 10_000_000), 1);
        assert_eq!(filetime_to_secs(FILETIME_1970 + 20_000_000), 2);
    }
}
