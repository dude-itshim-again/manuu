use crate::db::AppAlias;
use std::path::{Path, PathBuf};
use std::process::Command;
use sysinfo::{ProcessesToUpdate, System};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchOutcome {
    FocusedExisting,
    LaunchedNew,
}

/// Attempts to focus an existing visible top-level window matching `alias.window_hint`.
/// If no matching window is found, launches `alias.target` according to `alias.launch_type`.
pub fn launch_or_focus(alias: &AppAlias) -> Result<LaunchOutcome, String> {
    let hint = alias.window_hint.trim();
    if !hint.is_empty() && try_focus_window_by_hint(hint) {
        return Ok(LaunchOutcome::FocusedExisting);
    }

    match alias.launch_type.as_str() {
        "web_app" => {
            launch_web_app(&alias.target)?;
            Ok(LaunchOutcome::LaunchedNew)
        }
        "exe" => {
            launch_exe(&alias.target)?;
            Ok(LaunchOutcome::LaunchedNew)
        }
        "url" => {
            launch_url(&alias.target)?;
            Ok(LaunchOutcome::LaunchedNew)
        }
        "shell" => {
            run_shell(&alias.target)?;
            Ok(LaunchOutcome::LaunchedNew)
        }
        other => Err(format!("Unsupported launch_type: {other}")),
    }
}

/// Opens an extracted `source_path` (HTTP/HTTPS URL in browser `--app` mode, or local
/// file/folder via Win32 `ShellExecuteW`).
pub fn open_path_or_url(target: &str) -> Result<LaunchOutcome, String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("Target path or URL cannot be empty".to_string());
    }

    let lower = trimmed.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        launch_web_app(trimmed)?;
        return Ok(LaunchOutcome::LaunchedNew);
    }

    let local_path = if lower.starts_with("file:///") {
        decode_file_url(trimmed)
    } else {
        trimmed.to_string()
    };

    shell_execute_open(&local_path)?;
    Ok(LaunchOutcome::LaunchedNew)
}

/// Opens a local file or PDF directly at `#page=N` using Brave/Edge `--app` mode when
/// `page_number` is present, falling back to `ShellExecuteW` for other files or default viewers.
pub fn open_file_or_pdf_page(path: &str, page_number: Option<i64>) -> Result<LaunchOutcome, String> {
    let trimmed = path.trim();
    let is_pdf = trimmed.to_lowercase().ends_with(".pdf");

    if is_pdf {
        if let Some(page) = page_number.filter(|&p| p >= 1) {
            if let Some(browser) = detect_chromium_browser() {
                let normalized = trimmed.replace('\\', "/").replace(' ', "%20");
                let file_url = if normalized.starts_with("file:///") {
                    format!("{normalized}#page={page}")
                } else {
                    format!("file:///{normalized}#page={page}")
                };
                spawn_detached(Command::new(browser).arg(format!("--app={file_url}")))
                    .map_err(|e| format!("Failed to open PDF page {page} in browser: {e}"))?;
                return Ok(LaunchOutcome::LaunchedNew);
            }
        }
    }

    open_path_or_url(trimmed)
}

#[cfg(windows)]
pub fn pick_folder_dialog() -> Option<String> {
    std::thread::spawn(|| unsafe {
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Shell::{
            FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
        };

        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> Option<String> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut opts = dialog.GetOptions().ok()?;
            opts |= FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM;
            dialog.SetOptions(opts).ok()?;
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const std::ffi::c_void));
            path
        })();
        CoUninitialize();
        result
    })
    .join()
    .ok()
    .flatten()
}

#[cfg(not(windows))]
pub fn pick_folder_dialog() -> Option<String> {
    None
}

#[cfg(windows)]
pub fn pick_save_file_dialog(default_name: &str, filter_label: &str, filter_pattern: &str) -> Option<String> {
    let default_name = default_name.to_string();
    let filter_label = filter_label.to_string();
    let filter_pattern = filter_pattern.to_string();
    std::thread::spawn(move || unsafe {
        use windows::core::{HSTRING, PCWSTR};
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
        use windows::Win32::UI::Shell::{
            FileSaveDialog, IFileSaveDialog, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT,
            SIGDN_FILESYSPATH,
        };

        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> Option<String> {
            let dialog: IFileSaveDialog =
                CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut opts = dialog.GetOptions().ok()?;
            opts |= FOS_FORCEFILESYSTEM | FOS_OVERWRITEPROMPT;
            dialog.SetOptions(opts).ok()?;

            let label_w = HSTRING::from(&filter_label);
            let pattern_w = HSTRING::from(&filter_pattern);
            let spec = [COMDLG_FILTERSPEC {
                pszName: PCWSTR(label_w.as_ptr()),
                pszSpec: PCWSTR(pattern_w.as_ptr()),
            }];
            let _ = dialog.SetFileTypes(&spec);
            let _ = dialog.SetFileName(&HSTRING::from(&default_name));
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const std::ffi::c_void));
            path
        })();
        CoUninitialize();
        result
    })
    .join()
    .ok()
    .flatten()
}

#[cfg(not(windows))]
pub fn pick_save_file_dialog(_default_name: &str, _filter_label: &str, _filter_pattern: &str) -> Option<String> {
    None
}

#[cfg(windows)]
pub fn pick_open_file_dialog(filter_label: &str, filter_pattern: &str) -> Option<String> {
    let filter_label = filter_label.to_string();
    let filter_pattern = filter_pattern.to_string();
    std::thread::spawn(move || unsafe {
        use windows::core::{HSTRING, PCWSTR};
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
        use windows::Win32::UI::Shell::{
            FileOpenDialog, IFileOpenDialog, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
            SIGDN_FILESYSPATH,
        };

        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> Option<String> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut opts = dialog.GetOptions().ok()?;
            opts |= FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST;
            dialog.SetOptions(opts).ok()?;

            let label_w = HSTRING::from(&filter_label);
            let pattern_w = HSTRING::from(&filter_pattern);
            let spec = [COMDLG_FILTERSPEC {
                pszName: PCWSTR(label_w.as_ptr()),
                pszSpec: PCWSTR(pattern_w.as_ptr()),
            }];
            let _ = dialog.SetFileTypes(&spec);
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const std::ffi::c_void));
            path
        })();
        CoUninitialize();
        result
    })
    .join()
    .ok()
    .flatten()
}

#[cfg(not(windows))]
pub fn pick_open_file_dialog(_filter_label: &str, _filter_pattern: &str) -> Option<String> {
    None
}

/// Focuses an existing window matching `window_title` / `app_name`, or spawns `app_name` if needed.
pub fn focus_or_launch_app(app_name: &str, window_title: &str) -> Result<LaunchOutcome, String> {
    let title_hint = window_title.trim();
    if !title_hint.is_empty() && try_focus_window_by_hint(title_hint) {
        return Ok(LaunchOutcome::FocusedExisting);
    }

    let stem = app_name
        .trim()
        .strip_suffix(".exe")
        .or_else(|| app_name.trim().strip_suffix(".EXE"))
        .unwrap_or(app_name.trim());
    if !stem.is_empty() && try_focus_window_by_hint(stem) {
        return Ok(LaunchOutcome::FocusedExisting);
    }

    if !app_name.trim().is_empty() && !app_name.eq_ignore_ascii_case("unknown") {
        launch_exe(app_name)?;
        return Ok(LaunchOutcome::LaunchedNew);
    }

    Err("No matching window or executable found to open".to_string())
}

/// Terminates running processes matching `name` (with or without `.exe`).
pub fn kill_process(name: &str) -> Result<String, String> {
    let raw = name.trim().to_lowercase();
    if raw.is_empty() {
        return Err("Process name cannot be empty".to_string());
    }

    let target_with_exe = if raw.ends_with(".exe") {
        raw.clone()
    } else {
        format!("{raw}.exe")
    };

    const PROTECTED: &[&str] = &[
        "csrss.exe",
        "wininit.exe",
        "lsass.exe",
        "services.exe",
        "smss.exe",
        "winlogon.exe",
        "manuu.exe",
    ];
    if PROTECTED.contains(&target_with_exe.as_str()) {
        return Err(format!("Refusing to terminate protected process '{target_with_exe}'"));
    }

    let mut sys = System::new().map_err(|e| format!("Failed to initialize process list: {e}"))?;
    sys.refresh_processes(ProcessesToUpdate::All, true);

    let mut killed = 0usize;
    for process in sys.processes().values() {
        let pname = process.name().to_string_lossy().to_lowercase();
        if pname == raw || pname == target_with_exe {
            if process.kill() {
                killed += 1;
            }
        }
    }

    if killed == 0 {
        Err(format!("No running process matched '{name}'"))
    } else {
        Ok(format!("Terminated {killed} '{target_with_exe}' process(es)"))
    }
}

/// Runs a shell command via `cmd.exe /C` without flashing a console window.
pub fn run_shell(cmd: &str) -> Result<String, String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err("Shell command cannot be empty".to_string());
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let output = Command::new("cmd.exe")
            .args(["/C", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("Failed to execute shell command: {e}"))?;

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if stdout.is_empty() {
                Ok(format!("Executed '{trimmed}'"))
            } else {
                Ok(stdout)
            }
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if stderr.is_empty() {
                format!("Shell command exited with status {}", output.status)
            } else {
                stderr
            })
        }
    }

    #[cfg(not(windows))]
    {
        Err(format!("Shell execution is only supported on Windows: {trimmed}"))
    }
}

fn decode_file_url(url: &str) -> String {
    let stripped = url
        .strip_prefix("file:///")
        .or_else(|| url.strip_prefix("FILE:///"))
        .unwrap_or(url);
    stripped.replace("%20", " ").replace('/', "\\")
}

#[cfg(windows)]
fn shell_execute_open(target: &str) -> Result<(), String> {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb = HSTRING::from("open");
    let file = HSTRING::from(target);

    let instance = unsafe { ShellExecuteW(None, &verb, &file, None, None, SW_SHOWNORMAL) };
    if (instance.0 as isize) <= 32 {
        Err(format!(
            "ShellExecuteW failed to open '{target}' (code {})",
            instance.0 as isize
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn shell_execute_open(target: &str) -> Result<(), String> {
    Err(format!("ShellExecuteW is only supported on Windows: {target}"))
}

#[cfg(windows)]
fn try_focus_window_by_hint(hint: &str) -> bool {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsIconic, IsWindowVisible,
        SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    struct SearchState {
        hint_lower: String,
        found: Option<HWND>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut SearchState);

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
        // Skip our own command bar window if its title ever contains the query.
        if title == "Manuu Command Bar" {
            return BOOL(1);
        }

        if title.to_lowercase().contains(&state.hint_lower) {
            state.found = Some(hwnd);
            return BOOL(0); // Stop enumerating
        }

        BOOL(1)
    }

    let mut state = SearchState {
        hint_lower: hint.to_lowercase(),
        found: None,
    };

    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            LPARAM(&mut state as *mut SearchState as isize),
        );

        if let Some(hwnd) = state.found {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
            return true;
        }
    }

    false
}

#[cfg(not(windows))]
fn try_focus_window_by_hint(_hint: &str) -> bool {
    false
}

fn launch_web_app(target_url: &str) -> Result<(), String> {
    let browser = detect_chromium_browser().ok_or_else(|| {
        "No supported Chromium browser (Brave, Edge, or Chrome) found on this system.".to_string()
    })?;

    spawn_detached(Command::new(browser).arg(format!("--app={target_url}")))
        .map_err(|e| format!("Failed to launch web app '{target_url}': {e}"))
}

fn launch_exe(target_path: &str) -> Result<(), String> {
    spawn_detached(&mut Command::new(target_path))
        .map_err(|e| format!("Failed to launch executable '{target_path}': {e}"))
}

fn launch_url(target_url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("cmd")
            .args(["/C", "start", "", target_url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Failed to open URL '{target_url}': {e}"))
    }
    #[cfg(not(windows))]
    {
        Err(format!("URL launching is only implemented for Windows: {target_url}"))
    }
}

fn spawn_detached(cmd: &mut Command) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(DETACHED_PROCESS);
    }
    cmd.spawn().map(|_| ())
}

/// Detects Brave (`brave.exe`), falling back to Edge (`msedge.exe`), then Chrome (`chrome.exe`).
pub fn detect_chromium_browser() -> Option<PathBuf> {
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let program_files_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let local_app_data = std::env::var_os("LocalAppData").map(PathBuf::from);

    let relative_candidates = [
        r"BraveSoftware\Brave-Browser\Application\brave.exe",
        r"Microsoft\Edge\Application\msedge.exe",
        r"Google\Chrome\Application\chrome.exe",
    ];

    for rel in relative_candidates {
        for root in [&program_files, &program_files_x86, &local_app_data]
            .into_iter()
            .flatten()
        {
            let candidate = root.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // Fallback: search PATH in preference order.
    let exe_names = ["brave.exe", "msedge.exe", "chrome.exe"];
    for exe in exe_names {
        if let Some(found) = find_on_path(exe) {
            return Some(found);
        }
    }

    None
}

fn find_on_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = Path::new(&dir).join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
