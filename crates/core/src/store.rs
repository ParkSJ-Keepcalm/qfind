//! Save and load a volume index, so the app starts with the last known
//! state instead of waiting for a full enumeration.
//!
//! Layout (little endian): magic(8) drive(1) pad(7) header u64 x 4, then
//! sections as (u64 byte length, bytes), then a FNV-1a 64 of everything
//! before it. Written to a temporary file and renamed, so a crash leaves
//! either the old file or the new one, never half of one.

use crate::segment::{OwnedColumns, Segment};
use crate::volume::{FrnTable, Volume};
use std::io::{self, Read, Write};
use std::path::Path;

const MAGIC: &[u8; 8] = b"QFIDX\x00\x01\x00";

/// Where the saved index fits in the change history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Header {
    pub journal_id: u64,
    pub next_usn: i64,
    /// Service event sequence number this snapshot includes.
    pub event_seq: u64,
    pub generation: u64,
}

struct Hasher(u64);
impl Hasher {
    fn new() -> Self {
        Hasher(0xcbf2_9ce4_8422_2325)
    }
    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

struct HashWriter<W: Write> {
    w: W,
    h: Hasher,
}
impl<W: Write> HashWriter<W> {
    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.h.update(bytes);
        self.w.write_all(bytes)
    }
    fn section<T: Pod>(&mut self, items: &[T]) -> io::Result<()> {
        let bytes = T::as_bytes(items);
        self.put(&(bytes.len() as u64).to_le_bytes())?;
        self.put(bytes)
    }
}

/// Plain integer types we store raw (this program only runs on
/// little-endian x64/ARM64 Windows).
trait Pod: Sized + Copy + Default {
    fn as_bytes(items: &[Self]) -> &[u8] {
        // SAFETY: plain integers, any bit pattern valid, no padding.
        unsafe { std::slice::from_raw_parts(items.as_ptr() as *const u8, std::mem::size_of_val(items)) }
    }
    fn from_bytes(bytes: &[u8]) -> Option<Vec<Self>> {
        let size = std::mem::size_of::<Self>();
        if bytes.len() % size != 0 {
            return None;
        }
        let mut v = vec![Self::default(); bytes.len() / size];
        // SAFETY: same as above; lengths checked.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), v.as_mut_ptr() as *mut u8, bytes.len());
        }
        Some(v)
    }
}
impl Pod for u8 {}
impl Pod for u16 {}
impl Pod for u32 {}
impl Pod for u64 {}

pub fn save(path: &Path, vol: &Volume, header: &Header) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let file = std::fs::File::create(&tmp)?;
        let mut w = HashWriter { w: io::BufWriter::with_capacity(1 << 20, file), h: Hasher::new() };
        w.put(MAGIC)?;
        w.put(&[vol.seg.drive, 0, 0, 0, 0, 0, 0, 0])?;
        for v in [header.journal_id, header.next_usn as u64, header.event_seq, header.generation] {
            w.put(&v.to_le_bytes())?;
        }
        let c = vol.seg.columns();
        w.section(c.names)?;
        w.section(c.name_off)?;
        w.section(c.name_len)?;
        w.section(c.shadow_off)?;
        w.section(c.shadows)?;
        w.section(c.orig_off)?;
        w.section(c.origs)?;
        w.section(c.flags)?;
        w.section(c.parent)?;
        w.section(c.size)?;
        w.section(c.mtime)?;
        let (item, seq) = vol.frns.raw();
        w.section(item)?;
        w.section(seq)?;
        let sum = w.h.0;
        w.w.write_all(&sum.to_le_bytes())?;
        w.w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// `Ok(None)` when the file is missing, corrupt or from another version:
/// the caller then enumerates the volume again.
pub fn load(path: &Path) -> io::Result<Option<(Volume, Header)>> {
    let mut bytes = Vec::new();
    match std::fs::File::open(path) {
        Ok(mut f) => f.read_to_end(&mut bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(parse(&bytes))
}

fn parse(bytes: &[u8]) -> Option<(Volume, Header)> {
    if bytes.len() < 56 + 8 || &bytes[..8] != MAGIC {
        return None;
    }
    let (body, sum) = bytes.split_at(bytes.len() - 8);
    let mut h = Hasher::new();
    h.update(body);
    if h.0 != u64::from_le_bytes(sum.try_into().ok()?) {
        return None;
    }
    let drive = body[8];
    let u = |o: usize| u64::from_le_bytes(body[o..o + 8].try_into().unwrap());
    let header = Header {
        journal_id: u(16),
        next_usn: u(24) as i64,
        event_seq: u(32),
        generation: u(40),
    };
    let mut pos = 48;
    let mut next = || -> Option<&[u8]> {
        let len = u64::from_le_bytes(body.get(pos..pos + 8)?.try_into().ok()?) as usize;
        let s = body.get(pos + 8..pos.checked_add(8)?.checked_add(len)?)?;
        pos += 8 + len;
        Some(s)
    };
    let cols = OwnedColumns {
        names: u8::from_bytes(next()?)?,
        name_off: u32::from_bytes(next()?)?,
        name_len: u16::from_bytes(next()?)?,
        shadow_off: u32::from_bytes(next()?)?,
        shadows: u8::from_bytes(next()?)?,
        orig_off: u32::from_bytes(next()?)?,
        origs: u8::from_bytes(next()?)?,
        flags: u8::from_bytes(next()?)?,
        parent: u32::from_bytes(next()?)?,
        size: u64::from_bytes(next()?)?,
        mtime: u32::from_bytes(next()?)?,
    };
    let item = u32::from_bytes(next()?)?;
    let seq = u16::from_bytes(next()?)?;
    let seg = Segment::from_columns(drive, cols)?;
    let frns = FrnTable::from_raw(item, seq)?;
    // Every table entry must point at a real slot.
    if frns.entries().any(|(_, i)| i as usize >= seg.len()) {
        return None;
    }
    Some((Volume { seg, frns, generation: header.generation }, header))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{flag, NONE};
    use crate::volume::{Change, ROOT_FRN};

    fn sample() -> Volume {
        let mut v = Volume::new(Segment::new(2), FrnTable::default());
        v.apply(&Change::Upsert {
            frn: (1 << 48) | 100,
            parent: ROOT_FRN,
            name: "학교문서".into(),
            flags: flag::DIR,
            size: 0,
            mtime: 5,
        })
        .unwrap();
        v.apply(&Change::Upsert {
            frn: (1 << 48) | 101,
            parent: (1 << 48) | 100,
            name: "Report.PDF".into(),
            flags: 0,
            size: 1234,
            mtime: 9,
        })
        .unwrap();
        v
    }

    #[test]
    fn round_trip_and_corruption() {
        let dir = std::env::temp_dir().join(format!("qfind-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("C.idx");
        let v = sample();
        let header = Header { journal_id: 7, next_usn: 99, event_seq: 3, generation: 1 };
        save(&path, &v, &header).unwrap();
        let (back, h) = load(&path).unwrap().unwrap();
        assert_eq!(h, header);
        let f = back.frns.get((1 << 48) | 101).unwrap();
        assert_eq!(back.seg.display_path(f).unwrap(), "C:\\학교문서\\Report.PDF");
        assert_eq!(back.seg.size(f), 1234);
        assert_eq!(back.seg.parent(back.seg.parent(f)), NONE);

        // Flip one byte anywhere: rejected, not a panic.
        let mut bytes = std::fs::read(&path).unwrap();
        for pos in [10, 60, bytes.len() / 2, bytes.len() - 9] {
            bytes[pos] ^= 0x40;
            assert!(parse(&bytes).is_none(), "corruption at {pos} not caught");
            bytes[pos] ^= 0x40;
        }
        assert!(parse(&bytes[..bytes.len() - 1]).is_none());
        assert!(load(&dir.join("missing.idx")).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
