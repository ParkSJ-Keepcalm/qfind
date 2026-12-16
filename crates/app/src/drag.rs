//! Shell data object with absolute PIDLs (selections can span folders).
use super::*;
use std::ffi::c_void;
use std::sync::atomic::AtomicU32;
use windows_sys::core::GUID;
use windows_sys::Win32::System::{Com::CoTaskMemFree, Ole::*};

const DATA: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
#[repr(C)]
struct Source {
    table: &'static Table,
    refs: AtomicU32,
}
#[repr(C)]
struct Table {
    query: unsafe extern "system" fn(*mut Source, *const GUID, *mut *mut c_void) -> i32,
    add: unsafe extern "system" fn(*mut Source) -> u32,
    release: unsafe extern "system" fn(*mut Source) -> u32,
    next: extern "system" fn(*mut Source, BOOL, u32) -> i32,
    feedback: extern "system" fn(*mut Source, u32) -> i32,
}
unsafe extern "system" fn query(this: *mut Source, id: *const GUID, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    if id.is_null() {
        return E_POINTER;
    }
    let id = &*id;
    // IUnknown or IDropSource.
    if matches!(id.data1, 0 | 0x121) && id.data2 == 0 && id.data3 == 0 && id.data4 == DATA.data4 {
        add(this);
        *out = this.cast();
        S_OK
    } else {
        E_NOINTERFACE
    }
}
unsafe extern "system" fn add(this: *mut Source) -> u32 {
    (*this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn release(this: *mut Source) -> u32 {
    let n = (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if n == 0 {
        drop(Box::from_raw(this))
    }
    n
}
extern "system" fn next(_: *mut Source, esc: BOOL, keys: u32) -> i32 {
    if esc != 0 {
        DRAGDROP_S_CANCEL
    } else if keys & 1 == 0 {
        DRAGDROP_S_DROP
    } else {
        S_OK
    }
}
extern "system" fn feedback(_: *mut Source, _: u32) -> i32 {
    DRAGDROP_S_USEDEFAULTCURSORS
}
static TABLE: Table = Table { query, add, release, next, feedback };

use windows_sys::Win32::System::Com::{FORMATETC, STGMEDIUM};

// Only the initial methods of IDataObject are needed.
#[repr(C)]
struct DataTable {
    query: *const c_void,
    add: *const c_void,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> i32,
    get_data_here: *const c_void,
    query_get_data: *const c_void,
    canonical_format: *const c_void,
    set_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM, BOOL) -> i32,
}
struct Data(*mut c_void);
impl Data {
    fn table(&self) -> &DataTable {
        unsafe { &**self.0.cast::<*const DataTable>() }
    }
}
impl Drop for Data {
    fn drop(&mut self) {
        unsafe {
            (self.table().release)(self.0);
        }
    }
}

pub fn begin(u: &Ui) {
    if !u.ole {
        return;
    }
    // Snapshot before Shell calls, which may pump messages.
    let mut paths = Vec::new();
    let mut row = usize::MAX;
    for _ in 0..1000 {
        let i = unsafe { SendMessageW(u.list, LVM_GETNEXTITEM, row, LVNI_SELECTED as isize) };
        if i < 0 {
            break;
        }
        row = i as usize;
        if let Some(path) = u.hits.borrow().get(row).and_then(|&h| full_path(u, h)) {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return;
    }
    history::record(u);
    unsafe {
        let Some(data) = shell_data(paths) else { return };
        let source = Box::into_raw(Box::new(Source { table: &TABLE, refs: AtomicU32::new(1) }));
        let mut effect = 0;
        DoDragDrop(data.0, source.cast(), DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK, &mut effect);
        release(source);
    }
}

unsafe fn shell_data(paths: Vec<String>) -> Option<Data> {
    let mut ids = Vec::new();
    let mut names = Vec::new();
    for path in paths {
        let mut id = null_mut();
        if SHParseDisplayName(w(&path).as_ptr(), null_mut(), &mut id, 0, null_mut()) >= 0 && !id.is_null() {
            ids.push(id.cast_const());
            names.extend(w(&path));
        }
    }
    if ids.is_empty() {
        return None;
    }
    let mut data = null_mut();
    let hr = SHCreateDataObject(null(), ids.len() as u32, ids.as_ptr(), null_mut(), &DATA, &mut data);
    for id in ids {
        CoTaskMemFree(id.cast())
    }
    if hr < 0 || data.is_null() {
        return None;
    }
    let data = Data(data);
    // A desktop-relative Shell selection may only expose PIDLs. Also supply
    // CF_HDROP explicitly for clients that accept only filesystem paths.
    names.push(0);
    let header = std::mem::size_of::<DROPFILES>();
    let mem = GlobalAlloc(GMEM_MOVEABLE, header + names.len() * 2);
    if mem.is_null() {
        return None;
    }
    let p = GlobalLock(mem);
    if p.is_null() {
        GlobalFree(mem);
        return None;
    }
    p.cast::<DROPFILES>().write(DROPFILES { pFiles: header as u32, pt: POINT { x: 0, y: 0 }, fNC: 0, fWide: 1 });
    std::ptr::copy_nonoverlapping(names.as_ptr(), p.cast::<u8>().add(header).cast(), names.len());
    GlobalUnlock(mem);
    let mut medium: STGMEDIUM = std::mem::zeroed();
    medium.tymed = drop_format().tymed;
    medium.u.hGlobal = mem;
    if (data.table().set_data)(data.0, &drop_format(), &mut medium, 1) < 0 {
        GlobalFree(mem);
        return None;
    }
    Some(data)
}
fn drop_format() -> FORMATETC {
    use windows_sys::Win32::System::Com::{DVASPECT_CONTENT, TYMED_HGLOBAL};
    FORMATETC {
        cfFormat: CF_HDROP,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    }
}

#[test]
fn shell_drop_from_different_folders() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let paths = ["Cargo.toml", "src/main.rs"].map(|p| root.join(p).to_string_lossy().replace('/', "\\"));
    unsafe {
        assert!(OleInitialize(null()) >= 0);
        let data = shell_data(paths.to_vec()).unwrap();
        let format = drop_format();
        let mut medium = std::mem::zeroed();
        assert_eq!((data.table().get_data)(data.0, &format, &mut medium), S_OK);
        let files = medium.u.hGlobal;
        assert_eq!(DragQueryFileW(files, u32::MAX, null_mut(), 0), 2);
        for (i, path) in paths.iter().enumerate() {
            let mut buf = vec![0; path.len() + 1];
            let n = DragQueryFileW(files, i as u32, buf.as_mut_ptr(), buf.len() as u32);
            assert_eq!(&String::from_utf16_lossy(&buf[..n as usize]), path);
        }
        ReleaseStgMedium(&mut medium);
        drop(data);
        OleUninitialize();
    }
}

#[test]
fn left_drag() {
    assert_eq!(next(null_mut(), 0, 1), S_OK);
    assert_eq!(next(null_mut(), 0, 8), DRAGDROP_S_DROP);
    assert_eq!(next(null_mut(), 1, 1), DRAGDROP_S_CANCEL);
}
