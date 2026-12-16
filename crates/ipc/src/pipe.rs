//! Local byte-mode named pipes. See the crate documentation for backpressure
//! and authorization requirements.
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{LocalFree, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{SECURITY_ATTRIBUTES, Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1}};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_READ_DATA, FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeClientSessionId, WaitNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES};

fn wide(s: &str) -> io::Result<Vec<u16>> {
    if s.contains('\0') { return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in pipe name")); }
    Ok(s.encode_utf16().chain(Some(0)).collect())
}

const SERVICE_ACL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100083;;;IU)";

fn instance(name: &[u16], first: bool, acl: &str) -> io::Result<File> {
    // SY and BA get full access; interactive users get exactly 0x100083:
    // SYNCHRONIZE | FILE_READ_ATTRIBUTES | FILE_WRITE_DATA | FILE_READ_DATA.
    let sddl: Vec<u16> = acl.encode_utf16().chain(Some(0)).collect();
    let mut descriptor = null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut descriptor, null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let attrs = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor, bInheritHandle: 0 };
    let handle = unsafe { CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 }, PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES, 65536, 65536, 0, &attrs) };
    let result = if handle == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(unsafe { File::from_raw_handle(handle) }) };
    unsafe { LocalFree(descriptor as _); }
    result
}

pub struct Server { name: Vec<u16>, pending: File, connected: bool, acl: &'static str }
impl Server {
    pub fn bind(name: &str) -> io::Result<Self> {
        Self::bind_with_acl(name, SERVICE_ACL)
    }
    fn bind_with_acl(name: &str, acl: &'static str) -> io::Result<Self> {
        let name = wide(name)?;
        let pending = instance(&name, true, acl)?;
        Ok(Self { name, pending, connected: false, acl })
    }
    /// Blocks for a connection and creates a listening instance for the next call.
    pub fn accept(&mut self) -> io::Result<Conn> {
        if !self.connected {
            let ok = unsafe { ConnectNamedPipe(self.pending.as_raw_handle() as _, null_mut()) };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) { return Err(err); }
            }
            self.connected = true;
        }
        // Retain the connected instance if creation fails, so accept can retry.
        let next = instance(&self.name, false, self.acl)?;
        let file = std::mem::replace(&mut self.pending, next);
        self.connected = false;
        Ok(Conn { file })
    }
}

pub struct Conn { file: File }
impl Conn {
    pub fn client_process_id(&self) -> Option<u32> {
        let mut id = 0;
        (unsafe { GetNamedPipeClientProcessId(self.file.as_raw_handle() as _, &mut id) } != 0).then_some(id)
    }
    pub fn client_session_id(&self) -> Option<u32> {
        let mut id = 0;
        (unsafe { GetNamedPipeClientSessionId(self.file.as_raw_handle() as _, &mut id) } != 0).then_some(id)
    }
}
impl Read for Conn { fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.file.read(buf) } }
impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> { self.file.write(buf) }
    fn flush(&mut self) -> io::Result<()> { self.file.flush() }
}

pub fn connect(name: &str, timeout: Duration) -> io::Result<Conn> {
    let name = wide(name)?;
    let start = Instant::now();
    loop {
        let handle = unsafe { CreateFileW(name.as_ptr(), FILE_READ_DATA | FILE_WRITE_DATA, 0, null(), OPEN_EXISTING, 0, null_mut()) };
        if handle != INVALID_HANDLE_VALUE { return Ok(Conn { file: unsafe { File::from_raw_handle(handle) } }); }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) { return Err(err); }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() { return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe connect timed out")); }
        // Zero means the server default timeout to WaitNamedPipe, so round up.
        let ms = remaining.as_millis().saturating_add(u128::from(remaining.subsec_nanos() % 1_000_000 != 0)).min((u32::MAX - 1) as u128) as u32;
        if unsafe { WaitNamedPipeW(name.as_ptr(), ms) } == 0 { return Err(io::Error::last_os_error()); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{read_frame, write_frame};
    #[test]
    fn exchanges_frames() {
        let name = format!(r"\\.\pipe\qfind-ipc-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        // The test process is not SYSTEM and must create a second instance.
        // This test-only ACL also permits restricted test-runner tokens.
        let mut server = Server::bind_with_acl(&name, "D:P(A;;GA;;;WD)").unwrap();
        assert!(Server::bind(&name).is_err());
        let thread = std::thread::spawn(move || {
            let mut conn = server.accept().unwrap();
            assert_eq!(conn.client_process_id(), Some(std::process::id()));
            assert!(conn.client_session_id().is_some());
            for seq in 0..3 {
                let frame = read_frame(&mut conn, 100).unwrap();
                assert_eq!((frame.kind, frame.seq, &frame.payload[..]), (1, seq, &b"request"[..]));
                write_frame(&mut conn, 2, seq, b"response").unwrap();
            }
        });
        let mut conn = connect(&name, Duration::from_secs(5)).unwrap();
        for seq in 0..3 {
            write_frame(&mut conn, 1, seq, b"request").unwrap();
            let frame = read_frame(&mut conn, 100).unwrap();
            assert_eq!((frame.kind, frame.seq, &frame.payload[..]), (2, seq, &b"response"[..]));
        }
        thread.join().unwrap();
    }
}
