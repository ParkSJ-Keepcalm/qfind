use super::*;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::System::Registry::*;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub fn enabled() -> bool {
    unsafe {
        let mut bytes = 0;
        RegGetValueW(
            HKEY_CURRENT_USER,
            w(RUN).as_ptr(),
            w("qfind").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut bytes,
        ) == ERROR_SUCCESS
            && bytes > 2
    }
}

pub fn set(on: bool) -> bool {
    let key = w(RUN);
    let name = w("qfind");
    unsafe {
        if !on {
            return matches!(
                RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()),
                ERROR_SUCCESS | ERROR_FILE_NOT_FOUND
            );
        }
        let Ok(exe) = std::env::current_exe() else { return false };
        let mut command = vec![b'"' as u16];
        command.extend(exe.as_os_str().encode_wide());
        command.extend(w("\" --background"));
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            command.as_ptr().cast(),
            (command.len() * 2) as u32,
        ) == ERROR_SUCCESS
    }
}
