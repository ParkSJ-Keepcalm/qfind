//! State shared between the UI thread and the background threads.
//!
//! Lock order (never take them the other way round): `index` before `drives`.
//! The UI thread only attempts nonblocking reads.

use qfind_core::{search::{Hit, Index}, segment::Segment};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock, TryLockError};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Background -> UI notifications (lparam/wparam unused).
pub const WM_INDEX_CHANGED: u32 = WM_APP + 1;
pub const WM_RESULTS: u32 = WM_APP + 2;
pub const WM_STATUS: u32 = WM_APP + 3;
pub const WM_TRAY: u32 = WM_APP + 4;
pub const WM_SHOW_ME: u32 = WM_APP + 5;

#[derive(Debug, PartialEq, Eq)]
pub struct Busy;

pub fn live_segment(index: &Index, hit: Hit, generation: u64) -> Option<&Segment> {
    let seg = index.seg(hit.drive())?;
    (index.generation(hit.drive()) == generation && (hit.idx() as usize) < seg.len() && seg.is_live(hit.idx()))
        .then_some(seg)
}

#[derive(Clone, Debug, Default)]
pub struct DriveState {
    pub drive: u8,
    /// Short Korean status for the status bar, e.g. "실시간", "크기 읽는 중".
    pub status: String,
    pub items: u64,
}

pub struct Shared {
    pub cloud_live: std::sync::atomic::AtomicBool,
    pub index: RwLock<Index>,
    /// Bumped after every change to `index`, so the UI can tell whether its
    /// results are older than the index.
    pub version: AtomicU64,
    pub drives: Mutex<Vec<DriveState>>,
    pub hwnd: AtomicIsize,
}

impl Shared {
    pub fn new(drives: Vec<DriveState>) -> Shared {
        Shared {
            cloud_live: Default::default(),
            index: RwLock::new(Index::default()),
            version: AtomicU64::new(0),
            drives: Mutex::new(drives),
            hwnd: AtomicIsize::new(0),
        }
    }

    pub fn post(&self, msg: u32) {
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            unsafe { PostMessageW(h as _, msg, 0, 0) };
        }
    }

    pub fn try_index<T>(&self, read: impl FnOnce(&Index) -> T) -> Result<T, Busy> {
        let index = match self.index.try_read() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(Busy),
        };
        Ok(read(&index))
    }

    pub fn index_changed(&self) {
        self.version.fetch_add(1, Ordering::Release);
    }


    pub fn set_status(&self, drive: u8, status: impl Into<String>, items: Option<u64>) {
        let mut d = self.drives.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = d.iter_mut().find(|s| s.drive == drive) {
            s.status = status.into();
            if let Some(n) = items {
                s.items = n;
            }
        }
        drop(d);
        self.post(WM_STATUS);
    }
}
