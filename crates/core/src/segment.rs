//! One drive's worth of index, stored as columns.
//!
//! Each drive is its own segment so a cloud rescan can build a fresh segment
//! off to the side and swap it in whole (design §4: "새 세대를 만들어 교체"),
//! while a local NTFS segment is patched in place from USN batches.
//!
//! Per item: name_off 4 + name_len 2 + flags 1 + parent 4 + size 8 + mtime 4
//! + shadow_off 4 + orig_off 4 = 31 bytes, plus the name bytes themselves.
//! Columns are private so every array always has the same length.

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
    names: Vec<u8>,
    name_off: Vec<u32>,
    name_len: Vec<u16>,
    /// Same length as the name, in `shadows`; NONE when the name has no Hangul.
    shadow_off: Vec<u32>,
    shadows: Vec<u8>,
    /// Original spelling when it differs from the folded name: u16 length
    /// prefix then bytes, in `origs`; NONE when the folded name is the original.
    orig_off: Vec<u32>,
    origs: Vec<u8>,
    flags: Vec<u8>,
    /// Item index of the parent folder; NONE for top-level items.
    parent: Vec<u32>,
    size: Vec<u64>,
    mtime: Vec<u32>,
    live: usize,
    dead_bytes: usize,
}

pub(crate) struct SegmentColumns<'a> {
    pub names: &'a [u8],
    pub name_off: &'a [u32],
    pub name_len: &'a [u16],
    pub shadow_off: &'a [u32],
    pub shadows: &'a [u8],
    pub orig_off: &'a [u32],
    pub origs: &'a [u8],
    pub flags: &'a [u8],
    pub parent: &'a [u32],
    pub size: &'a [u64],
    pub mtime: &'a [u32],
}

pub(crate) struct OwnedColumns {
    pub names: Vec<u8>,
    pub name_off: Vec<u32>,
    pub name_len: Vec<u16>,
    pub shadow_off: Vec<u32>,
    pub shadows: Vec<u8>,
    pub orig_off: Vec<u32>,
    pub origs: Vec<u8>,
    pub flags: Vec<u8>,
    pub parent: Vec<u32>,
    pub size: Vec<u64>,
    pub mtime: Vec<u32>,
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
        // Check every arena before touching any, so a failure leaves all
        // columns the same length.
        let name_off = arena_room(&self.names, folded.len())?;
        let shadow_off = match &shadow {
            Some(s) => arena_room(&self.shadows, s.len())?,
            None => NONE,
        };
        let orig_off = if differs { arena_room(&self.origs, 2 + name.len())? } else { NONE };

        let idx = self.len() as u32;
        room(&mut self.name_off, 1);
        room(&mut self.name_len, 1);
        room(&mut self.shadow_off, 1);
        room(&mut self.orig_off, 1);
        room(&mut self.flags, 1);
        room(&mut self.parent, 1);
        room(&mut self.size, 1);
        room(&mut self.mtime, 1);
        room(&mut self.names, folded.len());
        self.name_off.push(name_off);
        self.name_len.push(folded.len() as u16);
        self.names.extend_from_slice(folded.as_bytes());
        self.shadow_off.push(shadow_off);
        if let Some(s) = shadow {
            room(&mut self.shadows, s.len());
            self.shadows.extend_from_slice(s.as_bytes());
        }
        self.orig_off.push(orig_off);
        if differs {
            room(&mut self.origs, 2 + name.len());
            self.origs.extend_from_slice(&(name.len() as u16).to_le_bytes());
            self.origs.extend_from_slice(name.as_bytes());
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
        if self.folded(idx) == folded.as_bytes() && self.display_name(idx) == name {
            return Ok(());
        }
        let shadow = chosung_shadow(&folded);
        let differs = folded != name;
        let name_off = arena_room(&self.names, folded.len())?;
        let shadow_off = match &shadow {
            Some(s) => arena_room(&self.shadows, s.len())?,
            None => NONE,
        };
        let orig_off = if differs { arena_room(&self.origs, 2 + name.len())? } else { NONE };

        self.dead_bytes += self.name_len[i] as usize;
        if self.shadow_off[i] != NONE {
            self.dead_bytes += self.name_len[i] as usize;
        }
        if self.orig_off[i] != NONE {
            self.dead_bytes += 2 + self.display_name(idx).len();
        }
        self.name_off[i] = name_off;
        self.name_len[i] = folded.len() as u16;
        room(&mut self.names, folded.len());
        self.names.extend_from_slice(folded.as_bytes());
        self.shadow_off[i] = shadow_off;
        if let Some(s) = shadow {
            room(&mut self.shadows, s.len());
            self.shadows.extend_from_slice(s.as_bytes());
        }
        self.orig_off[i] = orig_off;
        if differs {
            room(&mut self.origs, 2 + name.len());
            self.origs.extend_from_slice(&(name.len() as u16).to_le_bytes());
            self.origs.extend_from_slice(name.as_bytes());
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
        self.parent[idx as usize] = parent;
        true
    }

    /// Update size of an existing item.
    pub fn set_size(&mut self, idx: u32, size: u64) {
        self.size[idx as usize] = size;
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
        self.parent[idx as usize]
    }

    #[inline]
    pub fn size(&self, idx: u32) -> u64 {
        self.size[idx as usize]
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
        let i = idx as usize;
        let off = self.name_off[i] as usize;
        &self.names[off..off + self.name_len[i] as usize]
    }

    /// Chosung shadow bytes, same length as `folded`. Names without Hangul
    /// syllables are their own shadow.
    #[inline]
    pub fn shadow(&self, idx: u32) -> &[u8] {
        let i = idx as usize;
        match self.shadow_off[i] {
            NONE => self.folded(idx),
            off => &self.shadows[off as usize..off as usize + self.name_len[i] as usize],
        }
    }

    /// Name as it is spelled on disk, for display and for opening the file.
    pub fn display_name(&self, idx: u32) -> &str {
        let bytes = match self.orig_off[idx as usize] {
            NONE => self.folded(idx),
            off => {
                let off = off as usize;
                let len = u16::from_le_bytes([self.origs[off], self.origs[off + 1]]) as usize;
                &self.origs[off + 2..off + 2 + len]
            }
        };
        // Only ever filled from &str, so this cannot fail.
        std::str::from_utf8(bytes).unwrap_or("")
    }

    /// Full path as spelled on disk, e.g. `C:\Users\x\a.txt`. `None` when the
    /// parent chain is broken (cycle or bad index): never a wrong path.
    pub fn display_path(&self, idx: u32) -> Option<String> {
        self.build_path(idx, self.drive_letter(), |s, i| s.display_name(i).as_bytes())
    }

    /// Folded full path (lowercase drive letter too), for `\` path terms.
    pub fn folded_path(&self, idx: u32) -> Option<String> {
        self.build_path(idx, self.drive_letter().to_ascii_lowercase(), |s, i| s.folded(i))
    }

    /// Folder that contains the item, as spelled on disk, e.g. `C:\Users\x`.
    pub fn display_parent_path(&self, idx: u32) -> Option<String> {
        match self.parent(idx) {
            NONE => Some(format!("{}:\\", self.drive_letter())),
            p => self.display_path(p),
        }
    }

    fn build_path<'a>(
        &'a self,
        idx: u32,
        letter: char,
        part: impl Fn(&'a Self, u32) -> &'a [u8],
    ) -> Option<String> {
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut cur = idx;
        while cur != NONE {
            // Bounded walk: a corrupt parent chain must never hang the UI.
            if (cur as usize) >= self.len() || chain.len() >= MAX_DEPTH {
                return None;
            }
            chain.push(cur);
            cur = self.parent[cur as usize];
        }
        let mut out = Vec::with_capacity(chain.len() * 16 + 3);
        out.push(letter as u8);
        out.push(b':');
        for &i in chain.iter().rev() {
            out.push(b'\\');
            out.extend_from_slice(part(self, i));
        }
        String::from_utf8(out).ok()
    }

    /// Bytes held by this segment's arrays (not peak process memory).
    pub fn heap_bytes(&self) -> usize {
        self.names.capacity()
            + self.shadows.capacity()
            + self.origs.capacity()
            + self.name_off.capacity() * 4
            + self.name_len.capacity() * 2
            + self.shadow_off.capacity() * 4
            + self.orig_off.capacity() * 4
            + self.flags.capacity()
            + self.parent.capacity() * 4
            + self.size.capacity() * 8
            + self.mtime.capacity() * 4
    }

    pub fn shrink_to_fit(&mut self) {
        self.names.shrink_to_fit();
        self.shadows.shrink_to_fit();
        self.origs.shrink_to_fit();
        self.name_off.shrink_to_fit();
        self.name_len.shrink_to_fit();
        self.shadow_off.shrink_to_fit();
        self.orig_off.shrink_to_fit();
        self.flags.shrink_to_fit();
        self.parent.shrink_to_fit();
        self.size.shrink_to_fit();
        self.mtime.shrink_to_fit();
    }

    /// Raw columns for the store module, in a fixed order.
    pub(crate) fn columns(&self) -> SegmentColumns<'_> {
        SegmentColumns {
            names: &self.names,
            name_off: &self.name_off,
            name_len: &self.name_len,
            shadow_off: &self.shadow_off,
            shadows: &self.shadows,
            orig_off: &self.orig_off,
            origs: &self.origs,
            flags: &self.flags,
            parent: &self.parent,
            size: &self.size,
            mtime: &self.mtime,
        }
    }

    /// Rebuild from raw columns, checking every offset so a corrupt file is
    /// rejected instead of causing out-of-bounds panics later.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_columns(drive: u8, c: OwnedColumns) -> Option<Segment> {
        let n = c.flags.len();
        if drive >= 26
            || n > MAX_ITEMS
            || [c.name_off.len(), c.name_len.len(), c.shadow_off.len(), c.orig_off.len()]
                .iter()
                .chain([c.parent.len(), c.size.len(), c.mtime.len()].iter())
                .any(|&l| l != n)
        {
            return None;
        }
        let mut live = 0;
        for i in 0..n {
            let (off, len) = (c.name_off[i] as usize, c.name_len[i] as usize);
            if off.checked_add(len)? > c.names.len() || std::str::from_utf8(&c.names[off..off + len]).is_err() {
                return None;
            }
            if c.shadow_off[i] != NONE && (c.shadow_off[i] as usize).checked_add(len)? > c.shadows.len() {
                return None;
            }
            if c.orig_off[i] != NONE {
                let o = c.orig_off[i] as usize;
                if o + 2 > c.origs.len() {
                    return None;
                }
                let l = u16::from_le_bytes([c.origs[o], c.origs[o + 1]]) as usize;
                if o + 2 + l > c.origs.len() || std::str::from_utf8(&c.origs[o + 2..o + 2 + l]).is_err() {
                    return None;
                }
            }
            if c.parent[i] != NONE && c.parent[i] as usize >= n {
                return None;
            }
            if c.flags[i] & flag::DELETED == 0 {
                live += 1;
            }
        }
        Some(Segment {
            drive,
            names: c.names,
            name_off: c.name_off,
            name_len: c.name_len,
            shadow_off: c.shadow_off,
            shadows: c.shadows,
            orig_off: c.orig_off,
            origs: c.origs,
            flags: c.flags,
            parent: c.parent,
            size: c.size,
            mtime: c.mtime,
            live,
            dead_bytes: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn corrupt_parent(&mut self, idx: u32, parent: u32) {
        self.parent[idx as usize] = parent;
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
    fn times() {
        assert_eq!(filetime_to_secs(0), 0);
        assert_eq!(filetime_to_secs(FILETIME_1970 - 1), 1);
        assert_eq!(filetime_to_secs(FILETIME_1970 + 10_000_000), 1);
        assert_eq!(filetime_to_secs(FILETIME_1970 + 20_000_000), 2);
    }
}
