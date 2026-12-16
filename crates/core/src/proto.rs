//! Messages between the service and the app (payloads of ipc frames).
//!
//! Flow: right after connecting, the app sends one `Subscribe` per drive
//! (generation and event number of the index it holds), then `GO`. From
//! then on only the service writes: it answers `Reload` (load this snapshot
//! file, then expect events after `snapshot_seq`) or streams `Changes` from
//! `have_seq + 1`. Events are numbered without gaps; on a gap the app
//! reconnects and subscribes again (Codex: no silent loss).
//!
//! Why one direction at a time: the pipe uses synchronous I/O, and Windows
//! serializes synchronous I/O on one file object, so a thread blocked in
//! ReadFile would also block WriteFile from another thread.

use crate::volume::Change;

pub mod kind {
    pub const SUBSCRIBE: u16 = 2;
    /// No more requests on this connection; the service starts writing.
    pub const GO: u16 = 3;
    pub const RELOAD: u16 = 10;
    pub const CHANGES: u16 = 11;
    pub const STATUS: u16 = 12;
}

pub const PROTOCOL: u32 = 1;
/// Largest payload either side accepts.
pub const MAX_PAYLOAD: usize = 16 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscribe {
    pub drive: u8,
    pub generation: u64,
    pub have_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reload {
    pub drive: u8,
    pub generation: u64,
    pub snapshot_seq: u64,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    pub drive: u8,
    pub generation: u64,
    /// Number of the first change; the rest follow without gaps.
    pub first_seq: u64,
    pub changes: Vec<Change>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    Enumerating = 1,
    Filling = 2,
    Live = 3,
    Error = 4,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub drive: u8,
    pub state: State,
    pub items: u64,
    pub message: String,
}

struct W(Vec<u8>);
impl W {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn str(&mut self, s: &str) -> &mut Self {
        let b = &s.as_bytes()[..s.len().min(u16::MAX as usize)];
        self.u16(b.len() as u16);
        self.0.extend_from_slice(b);
        self
    }
}

struct R<'a>(&'a [u8]);
impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u16()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn done(&self) -> bool {
        self.0.is_empty()
    }
}

impl Subscribe {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::new());
        w.u32(PROTOCOL).u8(self.drive).u64(self.generation).u64(self.have_seq);
        w.0
    }
    pub fn decode(b: &[u8]) -> Option<Subscribe> {
        let mut r = R(b);
        if r.u32()? != PROTOCOL {
            return None;
        }
        let s = Subscribe { drive: r.u8()?, generation: r.u64()?, have_seq: r.u64()? };
        (r.done() && s.drive < 26).then_some(s)
    }
}

impl Reload {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::new());
        w.u8(self.drive).u64(self.generation).u64(self.snapshot_seq).str(&self.path);
        w.0
    }
    pub fn decode(b: &[u8]) -> Option<Reload> {
        let mut r = R(b);
        let m = Reload { drive: r.u8()?, generation: r.u64()?, snapshot_seq: r.u64()?, path: r.str()? };
        (r.done() && m.drive < 26).then_some(m)
    }
}

impl Status {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::new());
        w.u8(self.drive).u8(self.state as u8).u64(self.items).str(&self.message);
        w.0
    }
    pub fn decode(b: &[u8]) -> Option<Status> {
        let mut r = R(b);
        let drive = r.u8()?;
        let state = match r.u8()? {
            1 => State::Enumerating,
            2 => State::Filling,
            3 => State::Live,
            4 => State::Error,
            _ => return None,
        };
        let m = Status { drive, state, items: r.u64()?, message: r.str()? };
        (r.done() && drive < 26).then_some(m)
    }
}

impl Changes {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::with_capacity(32 + self.changes.len() * 48));
        w.u8(self.drive).u64(self.generation).u64(self.first_seq).u32(self.changes.len() as u32);
        for c in &self.changes {
            match c {
                Change::Upsert { frn, parent, name, flags, size, mtime } => {
                    w.u8(1).u64(*frn).u64(*parent).u8(*flags).u64(*size).u32(*mtime).str(name);
                }
                Change::Meta { frn, flags, size, mtime } => {
                    w.u8(2).u64(*frn).u8(*flags).u64(*size).u32(*mtime);
                }
                Change::Delete { frn } => {
                    w.u8(3).u64(*frn);
                }
            }
        }
        w.0
    }

    pub fn decode(b: &[u8]) -> Option<Changes> {
        let mut r = R(b);
        let drive = r.u8()?;
        let generation = r.u64()?;
        let first_seq = r.u64()?;
        let n = r.u32()? as usize;
        // Each change is at least 9 bytes: refuse counts the payload cannot hold.
        if n > b.len() / 9 {
            return None;
        }
        let mut changes = Vec::with_capacity(n);
        for _ in 0..n {
            changes.push(match r.u8()? {
                1 => Change::Upsert {
                    frn: r.u64()?,
                    parent: r.u64()?,
                    flags: r.u8()?,
                    size: r.u64()?,
                    mtime: r.u32()?,
                    name: r.str()?,
                },
                2 => Change::Meta { frn: r.u64()?, flags: r.u8()?, size: r.u64()?, mtime: r.u32()? },
                3 => Change::Delete { frn: r.u64()? },
                _ => return None,
            });
        }
        (r.done() && drive < 26).then_some(Changes { drive, generation, first_seq, changes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_garbage() {
        let c = Changes {
            drive: 2,
            generation: 4,
            first_seq: 100,
            changes: vec![
                Change::Upsert { frn: 1, parent: 2, name: "가정통신문.hwp".into(), flags: 0, size: 3, mtime: 4 },
                Change::Meta { frn: 1, flags: 2, size: 9, mtime: 8 },
                Change::Delete { frn: 7 },
            ],
        };
        let b = c.encode();
        assert_eq!(Changes::decode(&b), Some(c));
        for cut in 0..b.len() {
            assert!(Changes::decode(&b[..cut]).is_none(), "cut at {cut}");
        }
        let s = Subscribe { drive: 2, generation: 1, have_seq: 5 };
        assert_eq!(Subscribe::decode(&s.encode()), Some(s));
        let r = Reload { drive: 3, generation: 2, snapshot_seq: 9, path: r"C:\ProgramData\qfind\C.idx".into() };
        assert_eq!(Reload::decode(&r.encode()), Some(r));
        let st = Status { drive: 2, state: State::Filling, items: 10, message: "크기 채우는 중".into() };
        assert_eq!(Status::decode(&st.encode()), Some(st));
        let mut huge = vec![2u8];
        huge.extend(0u64.to_le_bytes());
        huge.extend(0u64.to_le_bytes());
        huge.extend(u32::MAX.to_le_bytes());
        assert!(Changes::decode(&huge).is_none());
    }
}
