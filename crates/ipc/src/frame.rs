use std::io::{self, Read, Write};

pub const MAGIC: u32 = u32::from_le_bytes(*b"QFIP");
pub const VERSION: u16 = 1;

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u16,
    pub seq: u64,
    pub payload: Vec<u8>,
}

pub fn write_frame(w: &mut impl Write, kind: u16, seq: u64, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "payload exceeds u32"))?;
    let mut header = [0u8; 20];
    header[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    header[4..6].copy_from_slice(&VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&kind.to_le_bytes());
    header[8..16].copy_from_slice(&seq.to_le_bytes());
    header[16..20].copy_from_slice(&len.to_le_bytes());
    w.write_all(&header)?;
    w.write_all(payload)
}

pub fn read_frame(r: &mut impl Read, max: usize) -> io::Result<Frame> {
    let mut header = [0u8; 20];
    r.read_exact(&mut header)?;
    let magic = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let version = u16::from_le_bytes(header[4..6].try_into().unwrap());
    let len = u32::from_le_bytes(header[16..20].try_into().unwrap()) as usize;
    if magic != MAGIC || version != VERSION || len > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame header"));
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload)?;
    Ok(Frame { kind: u16::from_le_bytes(header[6..8].try_into().unwrap()), seq: u64::from_le_bytes(header[8..16].try_into().unwrap()), payload })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct OneByte<R>(R);
    impl<R: Read> Read for OneByte<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(1);
            self.0.read(&mut buf[..n])
        }
    }
    #[test]
    fn round_trip_and_partial_reads() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, 42, 123456, b"hello").unwrap();
        assert_eq!(read_frame(&mut OneByte(&bytes[..]), 5).unwrap(), Frame { kind: 42, seq: 123456, payload: b"hello".to_vec() });
    }
    #[test]
    fn invalid_and_truncated_frames() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, 1, 2, b"abc").unwrap();
        for i in [0, 4] {
            let mut bad = bytes.clone();
            bad[i] ^= 1;
            assert_eq!(read_frame(&mut &bad[..], 10).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        assert_eq!(read_frame(&mut &bytes[..], 2).unwrap_err().kind(), io::ErrorKind::InvalidData);
        for len in 0..bytes.len() {
            assert_eq!(read_frame(&mut &bytes[..len], 10).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        }
    }
}
