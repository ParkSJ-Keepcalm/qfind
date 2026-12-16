//! Save and load a volume snapshot. The v1 wire columns remain little endian
//! even when their in-memory representations are packed or sparse.

use crate::columns::{Names, Offsets, Parents, Sizes, PAGE};
use crate::segment::{flag, Segment, MAX_ITEMS, MAX_NAME_BYTES, NONE};
use crate::volume::{FrnTable, Volume};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::mpsc;

const MAGIC: &[u8; 8] = b"QFIDX\x00\x01\x00";

/// Where the saved index fits in the change history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Header {
    pub journal_id: u64,
    pub next_usn: i64,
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
    fn column<T: Pod>(&mut self, n: usize, mut item: impl FnMut(usize) -> T) -> io::Result<()> {
        self.put(&(n as u64 * std::mem::size_of::<T>() as u64).to_le_bytes())?;
        let mut chunk = [T::default(); PAGE];
        for start in (0..n).step_by(PAGE) {
            let values = &mut chunk[..(n - start).min(PAGE)];
            for (i, v) in values.iter_mut().enumerate() { *v = item(start + i); }
            self.put(T::as_bytes(values))?;
        }
        Ok(())
    }
}

// The four integer implementations have no padding or invalid bit patterns.
trait Pod: Sized + Copy + Default {
    fn as_bytes(items: &[Self]) -> &[u8] {
        unsafe { std::slice::from_raw_parts(items.as_ptr().cast(), std::mem::size_of_val(items)) }
    }
    fn as_bytes_mut(items: &mut [Self]) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(items.as_mut_ptr().cast(), std::mem::size_of_val(items)) }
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
        let s = &vol.seg;
        let n = s.len();
        w.section(&s.names)?;
        w.column(n, |i| s.name_refs.get(i).0 as u32)?;
        w.column(n, |i| s.name_refs.get(i).1 as u16)?;
        w.column(n, |i| s.shadow_off.get(i))?;
        w.section(&s.shadows)?;
        let mut orig_len = 0u64;
        w.column(n, |i| {
            let off = s.orig_off.get(i);
            if off == NONE { return NONE; }
            let wire_off = orig_len;
            orig_len += 2 + s.original_len(i as u32, off) as u64;
            wire_off.min(u64::from(NONE)) as u32
        })?;
        if orig_len >= u64::from(NONE) { return Err(invalid()); }
        w.put(&orig_len.to_le_bytes())?;
        for (i, _) in s.orig_off.entries() {
            s.with_display_name(i as u32, |name| {
                w.put(&(name.len() as u16).to_le_bytes())?;
                w.put(name.as_bytes())
            })?;
        }
        w.section(&s.flags)?;
        w.column(n, |i| s.parent(i as u32))?;
        w.column(n, |i| s.size(i as u32))?;
        w.section(&s.mtime)?;
        w.column(vol.frns.len(), |r| vol.frns.entry(r).0)?;
        w.column(vol.frns.len(), |r| vol.frns.entry(r).1)?;
        w.w.write_all(&w.h.0.to_le_bytes())?;
        w.w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

fn invalid() -> io::Error { io::ErrorKind::InvalidData.into() }

struct Sections<R> {
    r: R,
    left: u64,
}

impl<R: Read> Sections<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<()> {
        self.left = self.left.checked_sub(bytes.len() as u64).ok_or_else(invalid)?;
        self.r.read_exact(bytes)
    }

    fn u64(&mut self) -> io::Result<u64> {
        let mut bytes = [0; 8];
        self.read(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn count<T: Pod>(&mut self, min: usize, max: usize) -> io::Result<usize> {
        let bytes = self.u64()?;
        let size = std::mem::size_of::<T>() as u64;
        let n = bytes / size;
        if bytes > self.left || bytes % size != 0 || n < min as u64 || n > max as u64 {
            return Err(invalid());
        }
        Ok(n as usize)
    }

    fn section<T: Pod>(&mut self, min: usize, max: usize) -> io::Result<Vec<T>> {
        let mut values = vec![T::default(); self.count::<T>(min, max)?];
        self.read(T::as_bytes_mut(&mut values))?;
        Ok(values)
    }

    fn column<T: Pod>(&mut self, n: usize, mut chunk: impl FnMut(&[T]) -> io::Result<()>) -> io::Result<()> {
        self.count::<T>(n, n)?;
        let mut values = [T::default(); PAGE];
        for start in (0..n).step_by(PAGE) {
            let values = &mut values[..(n - start).min(PAGE)];
            self.read(T::as_bytes_mut(values))?;
            chunk(values)?;
        }
        Ok(())
    }
}

pub fn load(path: &Path) -> io::Result<Option<(Volume, Header)>> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    let result = if len >= 16 << 20 {
        load_large(file, len - 8)
    } else {
        load_small(io::BufReader::new(file), len)
    };
    match result {
        Ok(result) => Ok(Some(result)),
        Err(e) if matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof) => Ok(None),
        Err(e) => Err(e),
    }
}

struct Checked<R> {
    r: R,
    h: Hasher,
}

impl<R: Read> Read for Checked<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = self.r.read(bytes)?;
        self.h.update(&bytes[..n]);
        Ok(n)
    }
}

fn checksum(mut r: impl Read, h: Hasher) -> io::Result<()> {
    let mut sum = [0; 8];
    r.read_exact(&mut sum)?;
    if u64::from_le_bytes(sum) == h.0 { Ok(()) } else { Err(invalid()) }
}

fn load_small(r: impl Read, len: u64) -> io::Result<(Volume, Header)> {
    let mut r = Checked { r, h: Hasher::new() };
    let result = parse(&mut r, len.checked_sub(8).ok_or_else(invalid)?)?;
    checksum(r.r, r.h)?;
    Ok(result)
}

struct Chunks {
    incoming: mpsc::Receiver<Vec<u8>>,
    recycle: mpsc::Sender<Vec<u8>>,
    current: io::Cursor<Vec<u8>>,
}

impl Read for Chunks {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.current.position() == self.current.get_ref().len() as u64 {
            let finished = std::mem::take(&mut self.current).into_inner();
            if !finished.is_empty() { let _ = self.recycle.send(finished); }
            let Ok(next) = self.incoming.recv() else { return Ok(0) };
            self.current = io::Cursor::new(next);
        }
        self.current.read(bytes)
    }
}

fn load_large(mut file: std::fs::File, body: u64) -> io::Result<(Volume, Header)> {
    const BLOCK: usize = 1 << 20;
    // Overlap the serial v1 checksum with column conversion on the same file
    // handle. Only two blocks can be in flight.
    std::thread::scope(|scope| {
        let (send, incoming) = mpsc::channel();
        let (recycle, free) = mpsc::channel();
        for _ in 0..2 { recycle.send(vec![0; BLOCK]).unwrap(); }
        let reader = std::thread::Builder::new().name("snapshot read".into()).spawn_scoped(scope, move || {
            let mut left = body;
            let mut h = Hasher::new();
            while left != 0 {
                let Ok(mut bytes) = free.recv() else { return Ok(()) };
                let n = left.min(BLOCK as u64) as usize;
                bytes.truncate(n);
                file.read_exact(&mut bytes)?;
                h.update(&bytes);
                left -= n as u64;
                if send.send(bytes).is_err() { return Ok(()); }
            }
            checksum(file, h)
        })?;
        let result = parse(Chunks { incoming, recycle, current: io::Cursor::default() }, body);
        reader.join().unwrap()?;
        result
    })
}

fn parse(r: impl Read, body: u64) -> io::Result<(Volume, Header)> {
    let mut r = Sections { r, left: body };
    let mut signature = [0; 16];
    r.read(&mut signature)?;
    if &signature[..8] != MAGIC || signature[8] >= 26 { return Err(invalid()); }
    let header = Header {
        journal_id: r.u64()?, next_usn: r.u64()? as i64, event_seq: r.u64()?, generation: r.u64()?,
    };
    let mut seg = Segment::new(signature[8]);
    seg.names = r.section(0, NONE as usize)?;
    let offsets: Vec<u32> = r.section(0, MAX_ITEMS)?;
    let n = offsets.len();
    seg.name_refs = Names::with_capacity(n);
    let mut offsets = offsets.into_iter();
    r.column::<u16>(n, |lens| {
        for (&len, off) in lens.iter().zip(&mut offsets) {
            let i = off as usize;
            if len as usize > MAX_NAME_BYTES { return Err(invalid()); }
            let name = seg.names.get(i..i + len as usize).ok_or_else(invalid)?;
            std::str::from_utf8(name).map_err(|_| invalid())?;
            seg.name_refs.push(off, len);
        }
        Ok(())
    })?;
    drop(offsets);
    seg.shadow_off = read_offsets(&mut r, n)?;
    seg.shadows = r.section(0, NONE as usize)?;
    let mut orig_offsets = read_offsets(&mut r, n)?;
    let origs: Vec<u8> = r.section(0, NONE as usize)?;
    for (i, orig) in orig_offsets.entries_mut() {
        let o = *orig as usize;
        let len = origs.get(o..o + 2).ok_or_else(invalid)?;
        let end = o + 2 + u16::from_le_bytes([len[0], len[1]]) as usize;
        let name = origs.get(o + 2..end).ok_or_else(invalid)?;
        std::str::from_utf8(name).map_err(|_| invalid())?;
        *orig = seg.import_original(i, name).ok_or_else(invalid)?;
    }
    drop(origs);
    seg.orig_off = orig_offsets;
    seg.origs.shrink_to_fit();
    seg.flags = r.section(n, n)?;
    seg.live = seg.flags.iter().filter(|&&f| f & flag::DELETED == 0).count();
    validate_aux(&seg)?;
    seg.parent = Parents::with_capacity(n);
    r.column::<u32>(n, |parents| {
        for &p in parents {
            if p != NONE && p as usize >= n { return Err(invalid()); }
            seg.parent.push(p);
        }
        Ok(())
    })?;
    seg.size = Sizes::with_capacity(n);
    r.column::<u64>(n, |sizes| {
        for &size in sizes { seg.size.push(size); }
        Ok(())
    })?;
    seg.size.shrink_to_fit();
    seg.mtime = r.section(n, n)?;
    let items = r.section::<u32>(0, (1 << 31) + 1)?;
    let seq = r.section::<u16>(items.len(), items.len())?;
    let mut seq = seq.into_iter();
    let frns = FrnTable::from_v1(items, || seq.next(), n).ok_or_else(invalid)?;
    if r.left != 0 { return Err(invalid()); }
    Ok((Volume { seg, frns, generation: header.generation }, header))
}

fn read_offsets(r: &mut Sections<impl Read>, n: usize) -> io::Result<Offsets> {
    let mut offsets = Offsets::default();
    r.column::<u32>(n, |chunk| { offsets.append_page(chunk); Ok(()) })?;
    offsets.shrink_to_fit();
    Ok(offsets)
}

fn validate_aux(seg: &Segment) -> io::Result<()> {
    for (i, shadow) in seg.shadow_off.entries() {
        if shadow as usize + seg.name_refs.get(i).1 > seg.shadows.len() {
            return Err(invalid());
        }
    }
    Ok(())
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
            assert!(load_small(bytes.as_slice(), bytes.len() as u64).is_err(), "corruption at {pos} not caught");
            bytes[pos] ^= 0x40;
        }
        assert!(load_small(&bytes[..bytes.len() - 1], bytes.len() as u64 - 1).is_err());
        assert!(load(&dir.join("missing.idx")).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_v1_columns_after_a_rename() {
        let mut w = HashWriter { w: Vec::new(), h: Hasher::new() };
        w.put(MAGIC).unwrap();
        w.put(&[2, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        w.put(&[0; 32]).unwrap();
        w.section(b"oldfile.txtnew").unwrap();
        w.section(&[11u32, 3]).unwrap();
        w.section(&[3u16, 8]).unwrap();
        w.section(&[NONE, NONE]).unwrap();
        w.section(b"").unwrap();
        w.section(&[0u32, NONE]).unwrap();
        w.section(b"\x03\x00New").unwrap();
        w.section(&[flag::DIR, 0]).unwrap();
        w.section(&[NONE, 0]).unwrap();
        w.section(&[0u64, u64::MAX]).unwrap();
        w.section(&[0u32, 17]).unwrap();
        w.section(&[NONE, 1]).unwrap();
        w.section(&[0u16, u16::MAX]).unwrap();
        w.w.extend(w.h.0.to_le_bytes());
        let (mut v, _) = load_small(w.w.as_slice(), w.w.len() as u64).unwrap();
        assert_eq!(v.frns.get((u64::from(u16::MAX) << 48) | 1), Some(1));
        assert_eq!(v.seg.size(1), u64::MAX);
        assert_eq!(v.seg.display_path(1).unwrap(), r"C:\New\file.txt");
        v.seg.rename(0, "다시").unwrap();
        assert_eq!(v.seg.display_path(1).unwrap(), r"C:\다시\file.txt");
    }

    #[test]
    fn streaming_load_checks_checksum_across_blocks() {
        use std::io::{Seek, SeekFrom};
        let path = std::env::temp_dir().join(format!("qfind-store-stream-{}.idx", std::process::id()));
        let mut v = sample();
        v.seg.names.resize(3 << 20, 0);
        save(&path, &v, &Header::default()).unwrap();
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        let (back, _) = load_large(std::fs::File::open(&path).unwrap(), len - 8).unwrap();
        assert_eq!(back.seg.display_path(1).unwrap(), "C:\\학교문서\\Report.PDF");
        file.seek(SeekFrom::End(-1)).unwrap();
        let mut byte = [0];
        file.read_exact(&mut byte).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        file.write_all(&[byte[0] ^ 1]).unwrap();
        drop(file);
        assert_eq!(load_large(std::fs::File::open(&path).unwrap(), len - 8).err().unwrap().kind(), io::ErrorKind::InvalidData);
        let _ = std::fs::remove_file(path);
    }
}
