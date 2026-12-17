use super::*;
use std::sync::OnceLock;
use windows_sys::core::w;

const CLASS: *const u16 = w!("qfind.list");
static LIST_PROC: OnceLock<WNDPROC> = OnceLock::new();

pub unsafe fn register(inst: HINSTANCE) -> bool {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    *REGISTERED.get_or_init(|| {
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = std::mem::size_of_val(&class) as u32;
        if GetClassInfoExW(null_mut(), w!("SysListView32"), &mut class) == 0 {
            return false;
        }
        LIST_PROC.set(class.lpfnWndProc).unwrap();
        class.style &= !CS_GLOBALCLASS;
        class.hInstance = inst;
        class.lpszClassName = CLASS;
        class.lpszMenuName = null();
        class.lpfnWndProc = Some(list_proc);
        RegisterClassExW(&class) != 0
    })
}

unsafe extern "system" fn list_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Keep the generic HWND accessibility. The native list procedure can
    // advertise the ListView proxy even under a different window class name.
    if msg == WM_GETOBJECT {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    CallWindowProcW(*LIST_PROC.get().unwrap(), hwnd, msg, wp, lp)
}

pub unsafe fn create(parent: HWND, inst: HINSTANCE) -> HWND {
    let list = CreateWindowExW(
        0, CLASS, w!(""),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_SHAREIMAGELISTS | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS,
        0, 0, 0, 0, parent, ID_LIST as HMENU, inst, null(),
    );
    if !list.is_null() {
        SetWindowTheme(list, w!("Explorer"), null());
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0,
            (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP) as isize);
    }
    list
}

#[cfg(test)]
mod tests;
