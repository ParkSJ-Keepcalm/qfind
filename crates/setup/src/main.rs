#![windows_subsystem = "windows"]
mod windows;
use std::{
    env, fs, io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
};
use windows::*;
use windows_sys::Win32::{
    Foundation::*,
    System::{LibraryLoader::GetModuleHandleW, Threading::CREATE_NO_WINDOW},
    UI::{
        Controls::*,
        Shell::{FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_System},
        WindowsAndMessaging::*,
    },
};

const SETUP: &str = "qfind-setup.exe";
const TITLE: &str = "qfind 설치";
macro_rules! payload {
    ($name:literal) => {
        (
            $name,
            include_bytes!(concat!(env!("QFIND_PAYLOAD_DIR"), "/", $name)) as &[u8],
        )
    };
}
static FILES: [(&str, &[u8]); 5] = [
    payload!("qfind.exe"),
    payload!("qfind-svc.exe"),
    payload!("qfind-scan-worker.exe"),
    payload!("qfind-watch-worker.exe"),
    payload!("qfind-content-worker.exe"),
];

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn message(s: &str, style: u32) -> i32 {
    unsafe { MessageBoxW(null_mut(), w(s).as_ptr(), w(TITLE).as_ptr(), style) }
}

unsafe extern "system" fn dialog(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    match msg {
        WM_INITDIALOG => {
            CheckDlgButton(hwnd, 101, BST_CHECKED);
            if lp == 0 {
                ShowWindow(GetDlgItem(hwnd, 102), SW_HIDE);
            }
            1
        }
        WM_COMMAND => {
            let choice = match wp as u16 {
                1 => {
                    if IsDlgButtonChecked(hwnd, 101) == BST_CHECKED {
                        1
                    } else {
                        2
                    }
                }
                2 => 0,
                102 => 3,
                _ => return 0,
            };
            EndDialog(hwnd, choice);
            1
        }
        _ => 0,
    }
}

fn step<T>(name: &str, r: io::Result<T>) -> io::Result<T> {
    r.map_err(|e| io::Error::other(format!("{name} 실패\n{e}")))
}

fn service(dir: &Path, arg: &str) -> io::Result<()> {
    let output = Command::new(dir.join("qfind-svc.exe"))
        .arg(arg)
        .current_dir(dir)
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "qfind-svc {arg} ({}) {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}
fn remove_service(dir: &Path) -> io::Result<()> {
    if service_exists()? {
        service(dir, "uninstall")?
    }
    Ok(())
}

fn write_files(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for (name, data) in FILES {
        let tmp = dir.join(format!("{name}.tmp"));
        step(name, fs::write(&tmp, data))?;
        step(name, fs::rename(tmp, dir.join(name)))?;
    }
    let exe = env::current_exe()?;
    let dest = dir.join(SETUP);
    if exe != dest {
        let tmp = dir.join("qfind-setup.exe.tmp");
        fs::copy(exe, &tmp)?;
        fs::rename(tmp, dest)?;
    }
    Ok(())
}

fn install(dir: &Path, start: bool) -> io::Result<()> {
    step("프로그램 파일 복사", write_files(dir))?;
    let result = (|| {
        step("서비스 설치", service(dir, "install"))?;
        step("제거 정보 등록", register(dir))
    })();
    if result.is_ok() {
        // Optional steps: a failure here must not undo the installed service.
        let auto = step(
            "자동 실행 설정",
            desktop_app(
                dir,
                if start {
                    "--enable-autostart"
                } else {
                    "--disable-autostart"
                },
            ),
        );
        let launch = step("qfind 실행", desktop_app(dir, ""));
        let warnings: Vec<String> = [auto, launch]
            .into_iter()
            .filter_map(|r| r.err().map(|e| e.to_string()))
            .collect();
        if !warnings.is_empty() {
            let _ = fs::write(env::temp_dir().join("qfind-setup-warning.txt"), warnings.join("\n"));
        }
    }
    if let Err(e) = result {
        if let Err(cleanup) = remove_service(dir) {
            return Err(io::Error::other(format!(
                "{e}\n서비스 정리 실패: {cleanup}"
            )));
        }
        if let Err(cleanup) = unregister() {
            return Err(io::Error::other(format!(
                "{e}\n제거 정보 정리 실패: {cleanup}"
            )));
        }
        return Err(e);
    }
    Ok(())
}

fn remove_dir(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn uninstall(dir: &Path) -> io::Result<()> {
    // Older ZIP installations don't understand --cleanup-user. Run our
    // embedded version from a separate path in the protected install dir.
    step("사용자 설정 정리 준비", fs::create_dir_all(dir))?;
    let helper = dir.join("qfind-cleanup.exe");
    let tmp = helper.with_extension("tmp");
    step("사용자 설정 정리 준비", fs::write(&tmp, FILES[0].1))?;
    step("사용자 설정 정리 준비", fs::rename(tmp, &helper))?;
    let cleanup = desktop_process(dir, &helper, "--cleanup-user");
    let removed = fs::remove_file(helper);
    step("사용자 설정 삭제", cleanup)?;
    step("정리 도구 삭제", removed)?;
    step(
        "색인 삭제",
        remove_dir(&folder(&FOLDERID_ProgramData)?.join("qfind")),
    )?;
    if env::current_exe()?.starts_with(dir) {
        let system = folder(&FOLDERID_System)?;
        // Leave only the running image to the delayed removal command.
        for (name, _) in FILES {
            let path = dir.join(name);
            if path.try_exists()? {
                step(name, fs::remove_file(path))?;
            }
        }
        step(
            "제거 예약",
            Command::new(system.join("cmd.exe"))
                .current_dir(&system)
                .env("QFIND_REMOVE", dir)
                .creation_flags(CREATE_NO_WINDOW)
                .raw_arg(
                    r#"/d /v:off /c .\ping.exe -n 2 127.0.0.1 >nul & rmdir /s /q "%QFIND_REMOVE%""#,
                )
                .spawn(),
        )?;
    } else {
        step("프로그램 삭제", remove_dir(dir))?;
    }
    step("제거 정보 삭제", unregister())
}

fn run(silent: bool) -> io::Result<()> {
    let dir = step("설치 경로 확인", folder(&FOLDERID_ProgramFiles))?.join("qfind");
    let choice = if env::args().any(|a| a.eq_ignore_ascii_case("/uninstall")) {
        3
    } else if silent {
        1
    } else {
        let installed = step("기존 설치 확인", dir.join("qfind.exe").try_exists())?;
        unsafe {
            DialogBoxParamW(
                GetModuleHandleW(null()),
                100 as *const u16,
                null_mut(),
                Some(dialog),
                installed as isize,
            )
        }
    };
    match choice {
        -1 => return step("설치 창 열기", Err(io::Error::last_os_error())),
        0 => return Ok(()),
        3 if !silent
            && message(
                "qfind와 색인 및 사용자 설정을 제거하시겠습니까?",
                MB_YESNO | MB_ICONQUESTION,
            ) != IDYES =>
        {
            return Ok(())
        }
        _ => (),
    }
    step("기존 서비스 제거", remove_service(&dir))?;
    step("qfind 종료", stop_apps())?;
    if choice == 3 {
        return step("qfind 제거", uninstall(&dir));
    }
    install(&dir, choice == 1)?;
    if !silent {
        message(
            "설치 완료. Ctrl+Alt+F로 검색 창을 엽니다.",
            MB_ICONINFORMATION,
        );
    }
    Ok(())
}
fn main() {
    let silent = env::args().any(|a| a.eq_ignore_ascii_case("/S"));
    if let Err(e) = run(silent) {
        // Silent runs show no dialog, so the reason must land somewhere readable.
        let _ = fs::write(env::temp_dir().join("qfind-setup-error.txt"), e.to_string());
        if !silent {
            message(&e.to_string(), MB_ICONERROR);
        }
        std::process::exit(1)
    }
}
