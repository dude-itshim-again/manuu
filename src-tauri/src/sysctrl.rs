use std::sync::Mutex;

#[derive(Default)]
pub struct LastActiveWindow(pub Mutex<Option<isize>>);

impl LastActiveWindow {
    pub fn capture_current(&self) {
        #[cfg(windows)]
        {
            if let Some(hwnd) = current_non_manuu_foreground_hwnd() {
                if let Ok(mut guard) = self.0.lock() {
                    *guard = Some(hwnd);
                }
            }
        }
    }

    pub fn get(&self) -> Option<isize> {
        self.0.lock().ok().and_then(|g| *g)
    }
}

pub fn is_guarded_sys_action(action: &str) -> bool {
    matches!(action, "sleep" | "restart" | "shutdown")
}

pub fn execute_system_command(
    action: &str,
    value: Option<i64>,
    last_hwnd: Option<isize>,
) -> Result<String, String> {
    match action {
        "mute" => {
            set_mute(true)?;
            Ok("Audio muted".to_string())
        }
        "unmute" => {
            set_mute(false)?;
            Ok("Audio unmuted".to_string())
        }
        "volume" => {
            let pct = value.unwrap_or(50).clamp(0, 100) as u8;
            set_volume(pct)?;
            Ok(format!("Volume set to {pct}%"))
        }
        "play" | "pause" | "play_pause" => {
            send_media_key(0xB3)?;
            Ok("Toggled media playback".to_string())
        }
        "next_track" => {
            send_media_key(0xB0)?;
            Ok("Skipped to next track".to_string())
        }
        "prev_track" => {
            send_media_key(0xB1)?;
            Ok("Returned to previous track".to_string())
        }
        "snap_left" => {
            snap_active_window(last_hwnd, SnapSide::Left)?;
            Ok("Snapped window left".to_string())
        }
        "snap_right" => {
            snap_active_window(last_hwnd, SnapSide::Right)?;
            Ok("Snapped window right".to_string())
        }
        "maximize" => {
            change_window_state(last_hwnd, WindowStateAction::Maximize)?;
            Ok("Maximized window".to_string())
        }
        "minimize" => {
            change_window_state(last_hwnd, WindowStateAction::Minimize)?;
            Ok("Minimized window".to_string())
        }
        "lock" => {
            lock_workstation()?;
            Ok("Locked workstation".to_string())
        }
        "sleep" => {
            sleep_system()?;
            Ok("Entering sleep".to_string())
        }
        "restart" => {
            restart_system()?;
            Ok("Restarting Windows".to_string())
        }
        "shutdown" => {
            shutdown_system()?;
            Ok("Shutting down Windows".to_string())
        }
        other => Err(format!("Unsupported system command: {other}")),
    }
}

#[derive(Clone, Copy)]
enum SnapSide {
    Left,
    Right,
}

#[derive(Clone, Copy)]
enum WindowStateAction {
    Maximize,
    Minimize,
}

#[cfg(windows)]
fn current_non_manuu_foreground_hwnd() -> Option<isize> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
    };

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len > 0 {
            let mut buf = vec![0u16; (len as usize) + 1];
            let copied = GetWindowTextW(hwnd, &mut buf);
            if copied > 0 {
                let title = String::from_utf16_lossy(&buf[..copied as usize]);
                if title == "Manuu Command Bar" || title == "Manuu Dashboard" {
                    return None;
                }
            }
        }
        Some(hwnd.0 as isize)
    }
}

#[cfg(windows)]
fn resolve_target_hwnd(last_hwnd: Option<isize>) -> Option<windows::Win32::Foundation::HWND> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindow, IsWindowVisible,
    };

    unsafe {
        if let Some(raw) = last_hwnd {
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            if IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() {
                return Some(hwnd);
            }
        }

        struct Search {
            found: Option<HWND>,
        }

        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let state = &mut *(lparam.0 as *mut Search);
            if !IsWindowVisible(hwnd).as_bool() {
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
            if title == "Manuu Command Bar"
                || title == "Manuu Dashboard"
                || title == "Program Manager"
            {
                return BOOL(1);
            }
            state.found = Some(hwnd);
            BOOL(0)
        }

        let mut search = Search { found: None };
        let _ = EnumWindows(
            Some(enum_proc),
            LPARAM(&mut search as *mut Search as isize),
        );
        search.found
    }
}

#[cfg(windows)]
fn get_monitor_work_area(hwnd: windows::Win32::Foundation::HWND) -> windows::Win32::Foundation::RECT {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };

    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut mi).as_bool() {
            return mi.rcWork;
        }

        let mut rect = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rect as *mut RECT as *mut std::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        rect
    }
}

#[cfg(windows)]
fn snap_active_window(last_hwnd: Option<isize>, side: SnapSide) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, IsZoomed, SetForegroundWindow, SetWindowPos, ShowWindow, SWP_NOZORDER,
        SWP_SHOWWINDOW, SW_RESTORE,
    };

    let hwnd = resolve_target_hwnd(last_hwnd)
        .ok_or_else(|| "No active window found to snap".to_string())?;

    let work = get_monitor_work_area(hwnd);
    let total_w = (work.right - work.left).max(200);
    let total_h = (work.bottom - work.top).max(200);
    let half_w = total_w / 2;

    let (x, y, w, h) = match side {
        SnapSide::Left => (work.left, work.top, half_w, total_h),
        SnapSide::Right => (work.left + half_w, work.top, total_w - half_w, total_h),
    };

    unsafe {
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_SHOWWINDOW)
            .map_err(|e| format!("SetWindowPos failed: {e}"))?;
        let _ = SetForegroundWindow(hwnd);
    }

    Ok(())
}

#[cfg(windows)]
fn change_window_state(
    last_hwnd: Option<isize>,
    action: WindowStateAction,
) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetForegroundWindow, ShowWindow, SW_MAXIMIZE, SW_MINIMIZE,
    };

    let hwnd = resolve_target_hwnd(last_hwnd)
        .ok_or_else(|| "No active window found".to_string())?;

    unsafe {
        match action {
            WindowStateAction::Maximize => {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                let _ = SetForegroundWindow(hwnd);
            }
            WindowStateAction::Minimize => {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn with_endpoint_volume<F>(f: F) -> Result<(), String>
where
    F: FnOnce(&windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume) -> Result<(), String>,
{
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("Failed to create MMDeviceEnumerator: {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("No default audio output device: {e}"))?;
        let endpoint: IAudioEndpointVolume = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Failed to activate IAudioEndpointVolume: {e}"))?;
        f(&endpoint)
    }
}

#[cfg(windows)]
fn set_mute(muted: bool) -> Result<(), String> {
    with_endpoint_volume(|endpoint| unsafe {
        endpoint
            .SetMute(muted, std::ptr::null())
            .map_err(|e| format!("SetMute failed: {e}"))
    })
}

#[cfg(windows)]
fn set_volume(pct: u8) -> Result<(), String> {
    let scalar = (pct.min(100) as f32) / 100.0;
    with_endpoint_volume(|endpoint| unsafe {
        if pct > 0 {
            let _ = endpoint.SetMute(false, std::ptr::null());
        }
        endpoint
            .SetMasterVolumeLevelScalar(scalar, std::ptr::null())
            .map_err(|e| format!("SetMasterVolumeLevelScalar failed: {e}"))
    })
}

#[cfg(windows)]
fn send_media_key(vk: u16) -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
        VIRTUAL_KEY,
    };

    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];

    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        Err("Failed to send media key event".to_string())
    } else {
        Ok(())
    }
}

/// Restores focus to the previous active window and sends `Ctrl+V` via Win32 `SendInput`.
#[cfg(windows)]
pub fn restore_focus_and_paste(last_hwnd: Option<isize>) -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
        VIRTUAL_KEY, VK_CONTROL,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    const VK_V: u16 = 0x56;

    let Some(hwnd) = resolve_target_hwnd(last_hwnd) else {
        return Err("No target window available for snippet paste".to_string());
    };

    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }

    // Give the command bar a moment to hide and the target window to accept focus.
    std::thread::sleep(std::time::Duration::from_millis(85));

    let make_key = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    let inputs = [
        make_key(VK_CONTROL, KEYBD_EVENT_FLAGS(0)),
        make_key(VIRTUAL_KEY(VK_V), KEYBD_EVENT_FLAGS(0)),
        make_key(VIRTUAL_KEY(VK_V), KEYEVENTF_KEYUP),
        make_key(VK_CONTROL, KEYEVENTF_KEYUP),
    ];

    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        Err("Failed to send Ctrl+V paste input".to_string())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn lock_workstation() -> Result<(), String> {
    use windows::Win32::System::Shutdown::LockWorkStation;
    unsafe { LockWorkStation().map_err(|e| format!("LockWorkStation failed: {e}")) }
}

#[cfg(windows)]
fn sleep_system() -> Result<(), String> {
    use windows::Win32::System::Power::SetSuspendState;
    let ok = unsafe { SetSuspendState(false, false, false) };
    if ok {
        Ok(())
    } else {
        Err("SetSuspendState failed".to_string())
    }
}

#[cfg(windows)]
fn restart_system() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("shutdown.exe")
        .args(["/r", "/t", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to initiate restart: {e}"))
}

#[cfg(windows)]
fn shutdown_system() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("shutdown.exe")
        .args(["/s", "/t", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to initiate shutdown: {e}"))
}

#[cfg(not(windows))]
fn snap_active_window(_last_hwnd: Option<isize>, _side: SnapSide) -> Result<(), String> {
    Err("Window snapping is only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn change_window_state(
    _last_hwnd: Option<isize>,
    _action: WindowStateAction,
) -> Result<(), String> {
    Err("Window controls are only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn set_mute(_muted: bool) -> Result<(), String> {
    Err("Audio controls are only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn set_volume(_pct: u8) -> Result<(), String> {
    Err("Audio controls are only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn send_media_key(_vk: u16) -> Result<(), String> {
    Err("Media controls are only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn lock_workstation() -> Result<(), String> {
    Err("Lock screen is only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn sleep_system() -> Result<(), String> {
    Err("Sleep is only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn restart_system() -> Result<(), String> {
    Err("Restart is only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn shutdown_system() -> Result<(), String> {
    Err("Shutdown is only supported on Windows".to_string())
}

#[cfg(not(windows))]
pub fn restore_focus_and_paste(_last_hwnd: Option<isize>) -> Result<(), String> {
    Err("Auto-paste is only supported on Windows".to_string())
}
