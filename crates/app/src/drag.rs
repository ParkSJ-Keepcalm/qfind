//! Shell data object with absolute PIDLs (selections can span folders).
use super::*;
use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::AtomicU32;
use windows_sys::core::GUID;
use windows_sys::Win32::System::Com::Marshal::{CoMarshalInterThreadInterfaceInStream, CoReleaseMarshalData};
use windows_sys::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, INFINITE};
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

struct Pidl(usize);

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(self.0 as _) };
    }
}

enum Task {
    Prepare(Vec<String>, jobs::Replies),
    Release(usize),
    Quit,
}

#[derive(Clone)]
struct Queue {
    tx: mpsc::Sender<Task>,
    wake: Arc<OwnedHandle>,
}

impl Queue {
    fn send(&self, task: Task) -> bool {
        if self.tx.send(task).is_err() { return false; }
        unsafe { SetEvent(self.wake.as_raw_handle()) };
        true
    }
}

pub struct Worker(Queue);

impl Worker {
    fn start() -> Option<Self> {
        let event = unsafe { CreateEventW(null(), 0, 0, null()) };
        if event.is_null() { return None; }
        let (tx, rx) = mpsc::channel();
        let queue = Queue { tx, wake: Arc::new(unsafe { OwnedHandle::from_raw_handle(event) }) };
        let worker = queue.clone();
        // Drop targets can retain the data object after DoDragDrop returns.
        jobs::shell_thread("drag objects", move || unsafe {
            let event = worker.wake.as_raw_handle();
            let mut msg = std::mem::zeroed();
            loop {
                match MsgWaitForMultipleObjects(1, &event, 0, INFINITE, QS_ALLINPUT) {
                    WAIT_OBJECT_0 => for task in rx.try_iter() {
                        match task {
                            Task::Prepare(paths, replies) => {
                                let (ids, names) = parse_paths(paths);
                                let data = shell_data(ids, names).and_then(|data| Marshaled::new(&data, &worker));
                                replies.post(jobs::Reply::Drag(data));
                            }
                            Task::Release(stream) => {
                                let stream = Data(stream as _);
                                CoReleaseMarshalData(stream.0);
                            }
                            Task::Quit => return,
                        }
                    },
                    n if n == WAIT_OBJECT_0 + 1 => {
                        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                    _ => return,
                }
            }
        });
        Some(Self(queue))
    }
}

impl Drop for Worker {
    fn drop(&mut self) { self.0.send(Task::Quit); }
}

pub struct Marshaled {
    stream: Option<usize>,
    worker: Queue,
}

impl Marshaled {
    unsafe fn new(data: &Data, worker: &Queue) -> Option<Self> {
        let mut stream = null_mut();
        let hr = CoMarshalInterThreadInterfaceInStream(&DATA, data.0, &mut stream);
        (hr >= 0).then(|| Self { stream: Some(stream as usize), worker: worker.clone() })
    }

    unsafe fn take(&mut self) -> Option<Data> {
        let stream = self.stream.take()?;
        let mut data = null_mut();
        let hr = CoGetInterfaceAndReleaseStream(stream as _, &DATA, &mut data);
        (hr >= 0 && !data.is_null()).then(|| Data(data))
    }
}

impl Drop for Marshaled {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() { self.worker.send(Task::Release(stream)); }
    }
}

pub fn begin(u: &Ui) {
    if !u.ole || u.drag_pending.get() {
        return;
    }
    let paths = actions::selection(u, 1000).into_iter().map(|(_, _, path)| path).collect::<Vec<_>>();
    if paths.is_empty() {
        return;
    }
    let Some(worker) = u.drag_worker.get_or_init(Worker::start) else { return };
    if worker.0.send(Task::Prepare(paths, u.replies.clone())) {
        history::record(u);
        u.drag_pending.set(true);
        u.drag_cancelled.set(false);
    }
}

pub fn ready(u: &Ui, data: Option<Marshaled>) {
    u.drag_pending.set(false);
    unsafe {
        if u.drag_cancelled.get() || GetAsyncKeyState(VK_LBUTTON as i32) >= 0
            || GetForegroundWindow() != u.hwnd
        {
            return;
        }
        let _mark = hang::enter(hang::Area::Drag);
        let Some(mut marshaled) = data else { return };
        let Some(data) = marshaled.take() else { return };
        let source = Box::into_raw(Box::new(Source { table: &TABLE, refs: AtomicU32::new(1) }));
        let mut effect = 0;
        DoDragDrop(data.0, source.cast(), DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK, &mut effect);
        release(source);
    }
}

fn parse_paths(paths: Vec<String>) -> (Vec<Pidl>, Vec<u16>) {
    let mut ids = Vec::new();
    let mut names = Vec::new();
    for path in paths {
        let mut id = null_mut();
        if unsafe { SHParseDisplayName(w(&path).as_ptr(), null_mut(), &mut id, 0, null_mut()) } >= 0
            && !id.is_null()
        {
            ids.push(Pidl(id as usize));
            names.extend(w(&path));
        }
    }
    (ids, names)
}

unsafe fn shell_data(pidls: Vec<Pidl>, mut names: Vec<u16>) -> Option<Data> {
    if pidls.is_empty() {
        return None;
    }
    let ids = pidls.iter().map(|id| id.0 as *const _).collect::<Vec<_>>();
    let mut data = null_mut();
    let hr = SHCreateDataObject(null(), ids.len() as u32, ids.as_ptr(), null_mut(), &DATA, &mut data);
    drop(pidls);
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
        let worker = Worker::start().unwrap();
        let (replies, rx) = jobs::Replies::new(Arc::new(Shared::new(vec![])));
        let prepare = || {
            assert!(worker.0.send(Task::Prepare(paths.to_vec(), replies.clone())));
            let jobs::Reply::Drag(Some(data)) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
                panic!("no marshaled drag object");
            };
            data
        };
        drop(prepare()); // Cancel before unmarshaling.
        let data = prepare().take().unwrap();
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
        let mut shell_format = format;
        shell_format.cfFormat = RegisterClipboardFormatW(w("Shell IDList Array").as_ptr()) as u16;
        assert_ne!(shell_format.cfFormat, 0);
        let (ids, names) = parse_paths(paths.to_vec());
        let original = shell_data(ids, names).unwrap();
        let expected = (original.table().get_data)(original.0, &shell_format, &mut medium);
        if expected >= 0 { ReleaseStgMedium(&mut medium); }
        let actual = (data.table().get_data)(data.0, &shell_format, &mut medium);
        if actual >= 0 { ReleaseStgMedium(&mut medium); }
        assert_eq!(actual, expected);
        drop(original);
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
