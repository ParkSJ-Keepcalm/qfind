use super::*;
use crate::opens::Opens;
use std::sync::Mutex;
use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};

pub const WM_JOBS: u32 = WM_APP + 6;

pub enum Reply {
    OpensChanged,
    Startup(bool),
    OpensCleared(bool),
    Warning(&'static str),
    Renamed,
    Deleted(Vec<(Hit, u64)>),
    OperationDone,
    Drag(Option<drag::Marshaled>),
    Type(Option<String>, usize, i32, String),
    Preview(u64, Result<preview_file::Body, &'static str>),
}

#[derive(Clone)]
pub struct Replies(Arc<Shared>, mpsc::Sender<Reply>);

impl Replies {
    pub fn new(shared: Arc<Shared>) -> (Self, mpsc::Receiver<Reply>) {
        let (tx, rx) = mpsc::channel();
        (Self(shared, tx), rx)
    }

    pub fn post(&self, reply: Reply) {
        if self.1.send(reply).is_ok() {
            self.0.post(WM_JOBS);
        }
    }
}

pub type OpenSnapshot = Arc<Mutex<Arc<Opens>>>;

pub enum Disk {
    Settings(Settings),
    History(String),
    ClearHistory,
    RecordOpen(String, u64),
    ClearOpens(u64),
    ToggleStartup,
    ReadStartup,
    Quit,
}

pub fn disk(
    replies: Replies, published: OpenSnapshot,
) -> (mpsc::Sender<Disk>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::Builder::new().name("preferences".into()).spawn(move || {
        let mut opens = Opens::load();
        let mut open_epoch = 0;
        let publish = |opens: &Opens| {
            let snapshot = Arc::new(opens.clone());
            let old = std::mem::replace(&mut *published.lock().unwrap(), snapshot);
            drop(old);
        };
        publish(&opens);
        replies.post(Reply::OpensChanged);
        replies.post(Reply::Startup(startup::enabled()));
        while let Ok(job) = rx.recv() {
            match job {
                Disk::Settings(s) => s.save(),
                Disk::History(text) => history::save(text),
                Disk::ClearHistory if !history::remove_file() => {
                    replies.post(Reply::Warning("검색 기록 파일을 지울 수 없습니다."));
                }
                Disk::ClearHistory => {}
                Disk::RecordOpen(path, epoch) if epoch == open_epoch => {
                    opens.record(path);
                    publish(&opens);
                    opens.save();
                }
                Disk::RecordOpen(..) => {}
                Disk::ClearOpens(epoch) => {
                    open_epoch = epoch;
                    opens = Opens::default();
                    publish(&opens);
                    replies.post(Reply::OpensCleared(Opens::remove_file()));
                }
                Disk::ToggleStartup => {
                    if !startup::set(!startup::enabled()) {
                        replies.post(Reply::Warning("자동 실행 설정을 변경할 수 없습니다."));
                    }
                    replies.post(Reply::Startup(startup::enabled()));
                }
                Disk::ReadStartup => replies.post(Reply::Startup(startup::enabled())),
                Disk::Quit => break,
            }
        }
    }).unwrap();
    (tx, thread)
}

pub fn shell_thread(name: &str, run: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().name(name.into()).spawn(move || {
        let ole = unsafe { OleInitialize(null()) >= 0 };
        run();
        if ole {
            unsafe { OleUninitialize() };
        }
    }).unwrap();
}

#[derive(Clone)]
pub enum OpenTarget {
    Item(String, u64),
    Location(String),
}

impl OpenTarget {
    fn try_tab(&self, deadline: Instant) -> bool {
        match self {
            Self::Item(folder, _) => explorer_tabs::open(folder, None, deadline),
            Self::Location(path) => std::path::Path::new(path)
                .parent()
                .and_then(|folder| folder.to_str())
                .is_some_and(|folder| explorer_tabs::open(folder, Some(path), deadline)),
        }
    }

    // Only the STA that owns completion may launch the fallback or record the open.
    fn finish(self, opened_in_tab: bool, disk: &mpsc::Sender<Disk>) {
        match self {
            Self::Item(path, epoch) => {
                if opened_in_tab || execute("open", &path, None, 0) {
                    let _ = disk.send(Disk::RecordOpen(path, epoch));
                }
            }
            Self::Location(path) if !opened_in_tab => {
                execute("open", "explorer.exe", Some(&format!("/select,\"{path}\"")), 0);
            }
            Self::Location(_) => {}
        }
    }
}

pub enum Shell {
    Open { target: OpenTarget, tabs: bool },
    Properties(String),
    Config,
    HangFolder,
}

pub fn shell(disk: mpsc::Sender<Disk>) -> mpsc::SyncSender<Shell> {
    let (tx, rx) = mpsc::sync_channel(8);
    let queue = Arc::new(ShellQueue { rx: Mutex::new(rx), disk, tab_attempt: Mutex::new(()) });
    shell_thread("shell launch", move || queue.run());
    tx
}

struct ShellQueue {
    rx: Mutex<mpsc::Receiver<Shell>>,
    disk: mpsc::Sender<Disk>,
    tab_attempt: Mutex<()>,
}

impl ShellQueue {
    fn run(self: Arc<Self>) {
        loop {
            let Ok(job) = self.rx.lock().unwrap().recv() else { return };
            match job {
                Shell::Open { target, tabs: false } => target.finish(false, &self.disk),
                Shell::Open { target, tabs: true } => {
                    if !self.open_folder(target) { return; }
                }
                Shell::Properties(path) => {
                    execute("properties", &path, None, SEE_MASK_INVOKEIDLIST);
                }
                Shell::Config => {
                    let dir = settings::app_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    execute("open", &dir.to_string_lossy(), None, 0);
                }
                Shell::HangFolder => {
                    if let Some(dir) = hang::directory() {
                        if std::fs::create_dir_all(&dir).is_ok() {
                            execute("open", &dir.to_string_lossy(), None, 0);
                        }
                    }
                }
            }
        }
    }

    // A synchronous shell extension or COM call can outlive its polling deadline.
    // Only the winner of the rendezvous owns the fallback and the next job.
    fn open_folder(self: &Arc<Self>, target: OpenTarget) -> bool {
        let Ok(_attempt) = self.tab_attempt.try_lock() else {
            // One STA is still stuck. Keep subsequent requests on the legacy path.
            target.finish(false, &self.disk);
            return true;
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let (done, timer) = mpsc::sync_channel(0);
        let queue = self.clone();
        let fallback = target.clone();
        let watchdog = std::thread::Builder::new().name("Explorer timeout".into()).spawn(move || {
            if timer.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_err() {
                drop(timer);
                shell_thread("shell launch", move || {
                    fallback.finish(false, &queue.disk);
                    queue.run();
                });
            }
        });
        if watchdog.is_err() {
            target.finish(false, &self.disk);
            return true;
        }
        let opened = target.try_tab(deadline);
        if done.send(()).is_err() {
            return false;
        }
        target.finish(opened, &self.disk);
        true
    }
}

fn execute(verb: &str, file: &str, parameters: Option<&str>, mask: u32) -> bool {
    let verb = w(verb);
    let file = w(file);
    let parameters = parameters.map(w);
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of_val(&info) as u32;
        // This STA has no message loop to finish a deferred DDE exchange.
        info.fMask = mask | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = parameters.as_ref().map_or(null(), |p| p.as_ptr());
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info) != 0
    }
}

pub enum Desktop {
    Tray(usize, bool),
    Copy(usize, String),
}

pub fn desktop() -> (mpsc::Sender<Desktop>, mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let (finish, stopped) = mpsc::channel();
    shell_thread("desktop", move || {
        while let Ok(job) = rx.recv() {
            match job {
                Desktop::Tray(hwnd, true) => add_tray(hwnd as HWND),
                Desktop::Tray(hwnd, false) => remove_tray(hwnd as HWND),
                Desktop::Copy(hwnd, text) => copy_text(hwnd as HWND, &text),
            }
        }
        let _ = finish.send(());
    });
    (tx, stopped)
}
