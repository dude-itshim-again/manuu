use crate::capture;
use crate::launcher;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedWindow {
    pub exe_path: String,
    pub exe_name: String,
    pub title: String,
    pub app_url: Option<String>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreWorkspaceSummary {
    pub total: usize,
    pub restored: usize,
    pub launched: usize,
}

#[cfg(windows)]
#[derive(Clone)]
struct LiveWindow {
    hwnd_raw: isize,
    exe_path: String,
    exe_name: String,
    title: String,
}

#[cfg(windows)]
fn enumerate_user_windows(include_minimized: bool) -> Vec<LiveWindow> {
    use windows::core::{BOOL, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_EXSTYLE, WS_EX_APPWINDOW,
        WS_EX_TOOLWINDOW,
    };

    struct CollectState {
        include_minimized: bool,
        list: Vec<LiveWindow>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut CollectState);

        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        if !state.include_minimized && IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 && (ex_style & WS_EX_APPWINDOW.0) == 0 {
            return BOOL(1);
        }

        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]);
        if matches!(
            title.as_str(),
            "Manuu Command Bar"
                | "Manuu Dashboard"
                | "Manuu Region Snipper"
                | "Program Manager"
                | "Windows Input Experience"
        ) {
            return BOOL(1);
        }

        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return BOOL(1);
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w < 120 || h < 80 {
            return BOOL(1);
        }

        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return BOOL(1);
        }

        let mut exe_path = String::new();
        let mut exe_name = String::new();
        if let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut path_buf = vec![0u16; 512];
            let mut size = path_buf.len() as u32;
            if QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(path_buf.as_mut_ptr()),
                &mut size,
            )
            .is_ok()
            {
                exe_path = String::from_utf16_lossy(&path_buf[..size as usize]);
                exe_name = Path::new(&exe_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
            }
            let _ = CloseHandle(handle);
        }

        if exe_name.is_empty()
            || matches!(
                exe_name.to_lowercase().as_str(),
                "textinputhost.exe"
                    | "shellexperiencehost.exe"
                    | "searchhost.exe"
                    | "lockapp.exe"
                    | "startmenuexperiencehost.exe"
                    | "systemsettings.exe"
            )
        {
            return BOOL(1);
        }

        state.list.push(LiveWindow {
            hwnd_raw: hwnd.0 as isize,
            exe_path,
            exe_name,
            title,
        });

        BOOL(1)
    }

    let mut state = CollectState {
        include_minimized,
        list: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            LPARAM(&mut state as *mut CollectState as isize),
        );
    }
    state.list
}

#[cfg(windows)]
pub fn capture_current_workspace() -> Vec<SavedWindow> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let live = enumerate_user_windows(false);
    let mut saved = Vec::new();
    for win in live {
        let mut rect = RECT::default();
        let hwnd = HWND(win.hwnd_raw as *mut std::ffi::c_void);
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            continue;
        }
        let app_url = if capture::is_browser_process(&win.exe_name) {
            capture::extract_browser_url_with_timeout(win.hwnd_raw, Duration::from_millis(120))
        } else {
            None
        };

        saved.push(SavedWindow {
            exe_path: win.exe_path,
            exe_name: win.exe_name,
            title: win.title,
            app_url,
            x: rect.left,
            y: rect.top,
            width: (rect.right - rect.left).max(160),
            height: (rect.bottom - rect.top).max(100),
        });
    }
    saved
}

#[cfg(not(windows))]
pub fn capture_current_workspace() -> Vec<SavedWindow> {
    Vec::new()
}

#[cfg(windows)]
fn find_unclaimed_match(
    live: &[LiveWindow],
    target: &SavedWindow,
    claimed: &HashSet<isize>,
) -> Option<isize> {
    let target_exe = target.exe_name.to_lowercase();
    let target_title = target.title.to_lowercase();

    // 1. Exact title + exe
    if let Some(w) = live.iter().find(|w| {
        !claimed.contains(&w.hwnd_raw)
            && w.exe_name.to_lowercase() == target_exe
            && w.title.to_lowercase() == target_title
    }) {
        return Some(w.hwnd_raw);
    }

    // 2. Title prefix/substring + exe
    let hint_prefix: String = target_title.split(" - ").next().unwrap_or(&target_title).to_string();
    if !hint_prefix.is_empty() {
        if let Some(w) = live.iter().find(|w| {
            !claimed.contains(&w.hwnd_raw)
                && w.exe_name.to_lowercase() == target_exe
                && w.title.to_lowercase().contains(&hint_prefix)
        }) {
            return Some(w.hwnd_raw);
        }
    }

    // 3. Same executable fallback
    live.iter()
        .find(|w| !claimed.contains(&w.hwnd_raw) && w.exe_name.to_lowercase() == target_exe)
        .map(|w| w.hwnd_raw)
}

#[cfg(windows)]
fn apply_window_bounds(hwnd_raw: isize, w: &SavedWindow) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER, SW_RESTORE,
    };

    unsafe {
        let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            w.x,
            w.y,
            w.width,
            w.height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
fn launch_saved_window(w: &SavedWindow) -> Result<(), String> {
    if let Some(url) = w.app_url.as_deref().filter(|u| !u.trim().is_empty()) {
        launcher::open_path_or_url(url)?;
        return Ok(());
    }

    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    let target = if !w.exe_path.trim().is_empty() && Path::new(&w.exe_path).is_file() {
        &w.exe_path
    } else {
        &w.exe_name
    };

    Command::new(target)
        .creation_flags(DETACHED_PROCESS)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to launch '{target}': {e}"))
}

#[cfg(windows)]
pub fn restore_workspace(windows: &[SavedWindow]) -> Result<RestoreWorkspaceSummary, String> {
    let mut claimed: HashSet<isize> = HashSet::new();
    let mut restored = 0usize;
    let mut launched = 0usize;
    let mut pending_launch: Vec<&SavedWindow> = Vec::new();

    let live_initial = enumerate_user_windows(true);
    for w in windows {
        if let Some(hwnd) = find_unclaimed_match(&live_initial, w, &claimed) {
            claimed.insert(hwnd);
            apply_window_bounds(hwnd, w);
            restored += 1;
        } else {
            pending_launch.push(w);
        }
    }

    for w in &pending_launch {
        if launch_saved_window(w).is_ok() {
            launched += 1;
        }
    }

    if !pending_launch.is_empty() {
        let mut remaining = pending_launch;
        for _ in 0..8 {
            if remaining.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
            let live_now = enumerate_user_windows(true);
            let mut next_remaining = Vec::new();
            for w in remaining {
                if let Some(hwnd) = find_unclaimed_match(&live_now, w, &claimed) {
                    claimed.insert(hwnd);
                    apply_window_bounds(hwnd, w);
                    restored += 1;
                } else {
                    next_remaining.push(w);
                }
            }
            remaining = next_remaining;
        }
    }

    Ok(RestoreWorkspaceSummary {
        total: windows.len(),
        restored,
        launched,
    })
}

#[cfg(not(windows))]
pub fn restore_workspace(windows: &[SavedWindow]) -> Result<RestoreWorkspaceSummary, String> {
    Ok(RestoreWorkspaceSummary {
        total: windows.len(),
        restored: 0,
        launched: 0,
    })
}
