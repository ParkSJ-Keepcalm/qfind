//! Explorer tab operations run on the shell launch STA. Only Explorer sees
//! the folder contents. The selection uses a simple PIDL built from the path.
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use windows::core::{Interface, PCWSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, IServiceProvider, CLSCTX_ALL, CLSCTX_INPROC_SERVER,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::{Accessibility::*, Shell::*};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const NEW_TAB: usize = 0xA21B;

fn same_folder(left: &str, right: &str) -> bool {
    fn normalize(path: &str) -> Vec<u16> {
        let trimmed = path.trim_end_matches('\\');
        let mut wide: Vec<_> = trimmed.encode_utf16().collect();
        if trimmed.len() == 2 && trimmed.ends_with(':') && trimmed != path {
            wide.push(b'\\' as u16);
        }
        wide
    }
    let a = normalize(left);
    let b = normalize(right);
    !a.is_empty()
        && a.len() == b.len()
        && unsafe {
            CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) == CSTR_EQUAL
        }
}

struct Pidl(*mut Common::ITEMIDLIST);

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) }
    }
}

impl Pidl {
    fn name(&self, kind: SIGDN) -> Option<String> {
        unsafe {
            if self.0.is_null() {
                return None;
            }
            let value = SHGetNameFromIDList(self.0, kind).ok()?;
            let name = value.to_string().ok();
            CoTaskMemFree(Some(value.0.cast()));
            name
        }
    }
}

fn class_is(hwnd: HWND, class: &str) -> bool {
    let mut buffer = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    buffer[..len as usize].iter().copied().eq(class.encode_utf16())
}

fn top_explorer() -> Option<HWND> {
    unsafe extern "system" fn visit(hwnd: HWND, result: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd) != 0 && class_is(hwnd, "CabinetWClass") {
            *(result as *mut HWND) = hwnd;
            return 0;
        }
        1
    }
    let mut hwnd: HWND = null_mut();
    unsafe { EnumWindows(Some(visit), &mut hwnd as *mut HWND as LPARAM) };
    (!hwnd.is_null()).then_some(hwnd)
}

fn poll<T>(deadline: Instant, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    while Instant::now() < deadline {
        if let Some(value) = check() {
            return Some(value);
        }
        std::thread::sleep(Duration::from_millis(35));
    }
    None
}

fn foreground(hwnd: HWND, deadline: Instant) -> Option<()> {
    unsafe {
        if Instant::now() >= deadline || IsWindowVisible(hwnd) == 0 {
            return None;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindowAsync(hwnd, SW_RESTORE);
            poll(deadline, || (IsIconic(hwnd) == 0).then_some(()))?;
        }
        SetForegroundWindow(hwnd);
        Some(())
    }
}

fn tab_handles(window: HWND) -> impl Iterator<Item = HWND> {
    let mut previous = null_mut();
    std::iter::from_fn(move || unsafe {
        previous = FindWindowExW(
            window,
            previous,
            windows_sys::core::w!("ShellTabWindowClass"),
            std::ptr::null(),
        );
        (!previous.is_null()).then_some(previous)
    })
}

struct Tab {
    window: HWND,
    handle: HWND,
    browser: IShellBrowser,
}

impl Tab {
    fn at(windows: &IShellWindows, index: i32) -> Option<Self> {
        unsafe {
            let web: IWebBrowser2 = windows.Item(&index.into()).ok()?.cast().ok()?;
            let window = web.HWND().ok()?.0 as HWND;
            if IsWindowVisible(window) == 0 || !class_is(window, "CabinetWClass") {
                return None;
            }
            let provider: IServiceProvider = web.cast().ok()?;
            let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser).ok()?;
            let handle = browser.GetWindow().ok()?.0;
            if !class_is(handle, "ShellTabWindowClass") || GetAncestor(handle, GA_ROOT) != window {
                return None;
            }
            Some(Self {
                window,
                handle,
                browser,
            })
        }
    }

    fn active(&self) -> bool {
        // On 26H2 even inactive tab hosts keep WS_VISIBLE. Explorer raises
        // the selected host above its siblings when switching tabs.
        tab_handles(self.window).find(|&h| unsafe { IsWindowVisible(h) != 0 }) == Some(self.handle)
    }

    fn folder(&self) -> Option<Pidl> {
        unsafe {
            let view: IFolderView = self.browser.QueryActiveShellView().ok()?.cast().ok()?;
            let folder: IPersistFolder2 = view.GetFolder().ok()?;
            Some(Pidl(folder.GetCurFolder().ok()?))
        }
    }

    fn matches(&self, parent: &str) -> bool {
        self.folder()
            .and_then(|id| id.name(SIGDN_DESKTOPABSOLUTEPARSING))
            .is_some_and(|name| same_folder(&name, parent))
    }

    fn activate(&self, deadline: Instant) -> Option<()> {
        // SelectionItem can also bring Explorer forward when Windows refused
        // SetForegroundWindow. Verify both the host and its top-level window.
        let ready = || (self.active() && unsafe { GetForegroundWindow() } == self.window).then_some(());
        if ready().is_some() {
            return Some(());
        }
        if Instant::now() >= deadline {
            return None;
        }
        let name = self.folder()?.name(SIGDN_NORMALDISPLAY)?;
        unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            automation.SetConnectionTimeout(2000).ok()?;
            automation.SetTransactionTimeout(2000).ok()?;
            let root = automation
                .ElementFromHandle(windows::Win32::Foundation::HWND(self.window))
                .ok()?;
            let kind = automation
                .CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &VARIANT::from(UIA_TabItemControlTypeId.0),
                )
                .ok()?;
            let title = automation
                .CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(name.as_str()))
                .ok()?;
            let condition = automation.CreateAndCondition(&kind, &title).ok()?;
            let items = root.FindAll(TreeScope_Descendants, &condition).ok()?;
            for index in 0..items.Length().ok()? {
                let Ok(item) = items.GetElement(index) else {
                    continue;
                };
                let Ok(pattern) =
                    item.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                else {
                    continue;
                };
                if Instant::now() >= deadline {
                    return None;
                }
                if pattern.Select().is_ok() {
                    // Equal display names can belong to different parents.
                    let until = deadline.min(Instant::now() + Duration::from_millis(250));
                    if poll(until, ready).is_some() {
                        return Some(());
                    }
                }
            }
        }
        None
    }

    fn select(&self, path: &str, deadline: Instant) {
        unsafe {
            let item = Pidl(SHSimpleIDListFromPath(PCWSTR(crate::w(path).as_ptr())));
            if item.0.is_null() {
                return;
            }
            let child = ILFindLastID(item.0);
            if child.is_null() {
                return;
            }
            let flags = SVSI_SELECT.0 | SVSI_DESELECTOTHERS.0 | SVSI_ENSUREVISIBLE.0 | SVSI_FOCUSED.0;
            let until = deadline.min(Instant::now() + Duration::from_millis(600));
            poll(until, || {
                let view = self.browser.QueryActiveShellView().ok()?;
                if !self.active() || Instant::now() >= until {
                    return None;
                }
                view.SelectItem(child, flags as u32).ok()
            });
        }
    }
}

fn new_tab(windows: &IShellWindows, top: HWND, parent: &str, deadline: Instant) -> Option<Tab> {
    foreground(top, deadline)?;
    unsafe {
        let mut folder = Pidl(null_mut());
        SHParseDisplayName(PCWSTR(crate::w(parent).as_ptr()), None, &mut folder.0, 0, None).ok()?;
        if folder.0.is_null() || Instant::now() >= deadline || !class_is(top, "CabinetWClass") {
            return None;
        }
        // Snapshot native handles. A tab still registering with ShellWindows
        // must never be mistaken for our newly requested tab.
        let previous: Vec<_> = tab_handles(top).collect();
        let active = previous.iter().copied().find(|&h| IsWindowVisible(h) != 0)?;
        if PostMessageW(active, WM_COMMAND, NEW_TAB, 0) == 0 {
            return None;
        }
        let until = deadline.min(Instant::now() + Duration::from_secs(2));
        let tab = poll(until, || {
            let mut added = tab_handles(top).filter(|h| !previous.contains(h));
            let handle = added.next()?;
            if added.next().is_some() {
                return None;
            }
            for index in (0..windows.Count().ok()?).rev() {
                if Instant::now() >= until {
                    return None;
                }
                let Some(tab) = Tab::at(windows, index) else {
                    continue;
                };
                if tab.window == top && tab.handle == handle && tab.active() {
                    return Some(tab);
                }
            }
            None
        })?;
        if Instant::now() >= until {
            return None;
        }
        tab.browser
            .BrowseObject(folder.0, SBSP_SAMEBROWSER | SBSP_ABSOLUTE)
            .ok()?;
        let until = deadline.min(Instant::now() + Duration::from_secs(3));
        poll(until, || (tab.active() && tab.matches(parent)).then_some(()))?;
        tab.activate(deadline)?;
        Some(tab)
    }
}

pub(super) fn open(folder: &str, select: Option<&str>, deadline: Instant) -> bool {
    let Some(tab) = find_or_create(folder, deadline) else {
        return false;
    };
    if let Some(path) = select {
        if Instant::now() < deadline && tab.active() {
            tab.select(path, deadline);
        }
    }
    tab.active()
}

fn find_or_create(folder: &str, deadline: Instant) -> Option<Tab> {
    let top = top_explorer()?;
    let windows: IShellWindows = unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()? };
    let mut matching = Vec::new();
    for index in 0..unsafe { windows.Count().ok()? } {
        if Instant::now() >= deadline {
            return None;
        }
        let Some(tab) = Tab::at(&windows, index) else {
            continue;
        };
        if tab.matches(folder) {
            matching.push(tab);
        }
    }
    matching.sort_by_cached_key(|tab| (!tab.active(), tab.window != top));
    for tab in matching {
        if Instant::now() >= deadline {
            return None;
        }
        // One window refusing to come forward should not skip the others or a new tab.
        if foreground(tab.window, deadline).is_none() {
            continue;
        }
        if tab.activate(deadline).is_some() && tab.matches(folder) {
            return Some(tab);
        }
    }
    new_tab(&windows, top, folder, deadline)
}

#[cfg(test)]
mod tests {
    use super::same_folder;

    #[test]
    fn drive_roots() {
        assert!(same_folder(r"C:\", r"c:\\"));
        assert!(!same_folder(r"C:\", r"C:"));
        assert!(!same_folder(r"C:\", r"D:\"));
    }

    #[test]
    fn folder_case_and_trailing_slashes() {
        assert!(same_folder(r"C:\ÄBC\한글\\", r"c:\äbc\한글"));
        assert!(!same_folder(r"C:\abc", r"C:\abcd\"));
    }

    #[test]
    fn unc_paths() {
        assert!(same_folder(r"\\Server\Share\", r"\\server\share"));
        assert!(same_folder(r"\\server\Share\A", r"\\SERVER\share\a\"));
        assert!(!same_folder(r"\\one\share", r"\\two\share"));
    }
}
