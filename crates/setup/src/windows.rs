use super::*;
use std::{
    mem::{size_of, zeroed},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use windows_sys::Win32::{
    Security::*,
    System::{
        Com::CoTaskMemFree, Diagnostics::ToolHelp::*, Registry::*, Services::*, Threading::*,
    },
    UI::Shell::*,
};

pub fn folder(id: &windows_sys::core::GUID) -> io::Result<PathBuf> {
    unsafe {
        let mut path = null_mut();
        let hr = SHGetKnownFolderPath(id, 0, null_mut(), &mut path);
        if hr < 0 {
            return Err(io::Error::other(format!("폴더 경로 확인 실패 ({hr:#x})")));
        }
        let mut len = 0;
        while *path.add(len) != 0 {
            len += 1
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(path, len));
        CoTaskMemFree(path.cast());
        Ok(PathBuf::from(s))
    }
}

unsafe fn owned(h: HANDLE) -> io::Result<OwnedHandle> {
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(OwnedHandle::from_raw_handle(h))
    }
}

fn wait(h: HANDLE) -> io::Result<()> {
    match unsafe { WaitForSingleObject(h, 30000) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::ErrorKind::TimedOut.into()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn stop_apps() -> io::Result<()> {
    unsafe {
        let snapshot = owned(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0))?;
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
        while more != 0 {
            let name = String::from_utf16_lossy(&entry.szExeFile);
            if name
                .split('\0')
                .next()
                .unwrap()
                .eq_ignore_ascii_case("qfind.exe")
            {
                match owned(OpenProcess(
                    PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                    0,
                    entry.th32ProcessID,
                )) {
                    Ok(process) => {
                        let h = process.as_raw_handle();
                        if TerminateProcess(h, 0) == 0 && WaitForSingleObject(h, 0) != WAIT_OBJECT_0
                        {
                            return Err(io::Error::last_os_error());
                        }
                        wait(h)?;
                    }
                    Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => (),
                    Err(e) => return Err(e),
                }
            }
            more = Process32NextW(snapshot.as_raw_handle(), &mut entry);
        }
        if GetLastError() != ERROR_NO_MORE_FILES {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub fn desktop_app(dir: &Path, arg: &str) -> io::Result<()> {
    desktop_process(dir, &dir.join("qfind.exe"), arg)
}

// Use Explorer's primary token, including when UAC used another account.
// A null environment asks Windows to construct the token user's environment.
pub fn desktop_process(dir: &Path, exe: &Path, arg: &str) -> io::Result<()> {
    unsafe {
        let mut pid = 0;
        if GetWindowThreadProcessId(GetShellWindow(), &mut pid) == 0 {
            return Err(io::Error::other(
                "로그인한 사용자의 탐색기를 찾을 수 없습니다.",
            ));
        }
        let shell = owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid))?;
        let mut token = null_mut();
        if OpenProcessToken(
            shell.as_raw_handle(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY,
            &mut token,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let shell_token = owned(token)?;
        // CreateProcessWithTokenW needs a primary token of our own, not
        // Explorer's handle: duplicate it first (passing it directly gives
        // ERROR_ACCESS_DENIED).
        let mut dup = null_mut();
        if DuplicateTokenEx(
            shell_token.as_raw_handle(),
            TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut dup,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let token = owned(dup)?;
        let mut si: STARTUPINFOW = zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        let mut pi = zeroed();
        if CreateProcessWithTokenW(
            token.as_raw_handle(),
            0,
            w(&exe.to_string_lossy()).as_ptr(),
            w(&format!("\"{}\" {arg}", exe.display())).as_mut_ptr(),
            0,
            null(),
            w(&dir.to_string_lossy()).as_ptr(),
            &si,
            &mut pi,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        CloseHandle(pi.hThread);
        let _process = owned(pi.hProcess)?;
        if !arg.is_empty() {
            wait(pi.hProcess)?;
            let mut code = 0;
            if GetExitCodeProcess(pi.hProcess, &mut code) == 0 {
                return Err(io::Error::last_os_error());
            }
            if code != 0 {
                return Err(io::Error::other(format!("{arg} 오류 코드 {code}")));
            }
        }
        Ok(())
    }
}

pub fn service_exists() -> io::Result<bool> {
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(io::Error::last_os_error());
        }
        let svc = OpenServiceW(scm, w("qfind").as_ptr(), SERVICE_QUERY_STATUS);
        let error = GetLastError();
        CloseServiceHandle(scm);
        if !svc.is_null() {
            CloseServiceHandle(svc);
            Ok(true)
        } else if error == ERROR_SERVICE_DOES_NOT_EXIST {
            Ok(false)
        } else {
            Err(io::Error::from_raw_os_error(error as i32))
        }
    }
}

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\qfind";
fn check(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

pub fn register(dir: &Path) -> io::Result<()> {
    let key = w(KEY);
    let uninstall = format!("\"{}\" /uninstall", dir.join(SETUP).display());
    let icon = dir.join("qfind.exe").display().to_string();
    unsafe {
        for (name, value) in [
            ("DisplayName", "qfind"),
            ("DisplayVersion", env!("CARGO_PKG_VERSION")),
            ("Publisher", "qfind contributors"),
            ("DisplayIcon", &icon),
            ("UninstallString", &uninstall),
        ] {
            let value = w(value);
            check(RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                w(name).as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            ))?;
        }
        for name in ["NoModify", "NoRepair"] {
            check(RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                w(name).as_ptr(),
                REG_DWORD,
                (&1u32 as *const u32).cast(),
                4,
            ))?;
        }
    }
    Ok(())
}

pub fn unregister() -> io::Result<()> {
    match unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, w(KEY).as_ptr()) } {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
        code => check(code),
    }
}
