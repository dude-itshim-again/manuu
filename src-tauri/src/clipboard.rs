use crate::capture;
use crate::db;
use chrono::Utc;
use rusqlite::Connection;
use std::cell::RefCell;
use std::path::PathBuf;

const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;
const CLIPBOARD_MAX_DAYS: i64 = 7;
const CLIPBOARD_MAX_ROWS: usize = 500;

pub fn spawn_clipboard_listener(db_path: PathBuf) {
    #[cfg(windows)]
    let _ = std::thread::Builder::new()
        .name("manuu-clipboard".to_string())
        .spawn(move || {
            run_clipboard_loop(db_path);
        });

    #[cfg(not(windows))]
    let _ = db_path;
}

#[cfg(windows)]
struct ListenerCtx {
    conn: Connection,
    fmt_exclude_monitor: u32,
    fmt_viewer_ignore: u32,
    fmt_can_include_history: u32,
}

#[cfg(windows)]
thread_local! {
    static CLIP_CTX: RefCell<Option<ListenerCtx>> = const { RefCell::new(None) };
}

#[cfg(windows)]
fn run_clipboard_loop(db_path: PathBuf) {
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, RegisterClipboardFormatW, RemoveClipboardFormatListener,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        TranslateMessage, HWND_MESSAGE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
    };

    const WM_CLIPBOARDUPDATE: u32 = 0x031D;

    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);

        let conn = match db::open_wal_connection(&db_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[manuu-clipboard] Failed to open memory.db: {e}");
                return;
            }
        };

        let fmt_exclude_monitor =
            RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        let fmt_viewer_ignore = RegisterClipboardFormatW(w!("Clipboard Viewer Ignore"));
        let fmt_can_include_history = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));

        CLIP_CTX.with(|cell| {
            *cell.borrow_mut() = Some(ListenerCtx {
                conn,
                fmt_exclude_monitor,
                fmt_viewer_ignore,
                fmt_can_include_history,
            });
        });

        unsafe extern "system" fn wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            if msg == WM_CLIPBOARDUPDATE {
                CLIP_CTX.with(|cell| {
                    if let Some(ctx) = cell.borrow_mut().as_mut() {
                        handle_clipboard_update(hwnd, ctx);
                    }
                });
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("ManuuClipboardListener");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("ManuuClipboardHidden"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[manuu-clipboard] CreateWindowExW failed: {e}");
                return;
            }
        };

        if let Err(e) = AddClipboardFormatListener(hwnd) {
            eprintln!("[manuu-clipboard] AddClipboardFormatListener failed: {e}");
            return;
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = RemoveClipboardFormatListener(hwnd);
    }
}

#[cfg(windows)]
fn handle_clipboard_update(hwnd: windows::Win32::Foundation::HWND, ctx: &mut ListenerCtx) {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    // 1. Check foreground window against privacy_rules BEFORE reading clipboard data.
    let (app_name, window_title) =
        capture::foreground_app_and_title().unwrap_or_else(|| ("unknown".into(), String::new()));

    if window_title == "Manuu Command Bar" || window_title == "Manuu Dashboard" {
        return;
    }

    if capture::is_blocked_by_privacy_rules(&ctx.conn, &app_name, &window_title) {
        return;
    }

    unsafe {
        // 2. Check Windows standard privacy clipboard formats.
        if (ctx.fmt_exclude_monitor != 0
            && IsClipboardFormatAvailable(ctx.fmt_exclude_monitor).is_ok())
            || (ctx.fmt_viewer_ignore != 0
                && IsClipboardFormatAvailable(ctx.fmt_viewer_ignore).is_ok())
        {
            return;
        }

        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return;
        }

        // OpenClipboard can briefly fail if another app holds the lock; retry lightly.
        let mut opened = false;
        for _ in 0..3 {
            if OpenClipboard(Some(hwnd)).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if !opened {
            return;
        }

        let text_opt = (|| -> Option<String> {
            if ctx.fmt_can_include_history != 0
                && IsClipboardFormatAvailable(ctx.fmt_can_include_history).is_ok()
            {
                if let Ok(h_flag) = GetClipboardData(ctx.fmt_can_include_history) {
                    let hg = HGLOBAL(h_flag.0);
                    let ptr = GlobalLock(hg);
                    if !ptr.is_null() {
                        let size = GlobalSize(hg);
                        let allow = if size >= 4 {
                            *(ptr as *const u32) != 0
                        } else {
                            true
                        };
                        let _ = GlobalUnlock(hg);
                        if !allow {
                            return None;
                        }
                    }
                }
            }

            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let hglobal = HGLOBAL(handle.0);
            let byte_len = GlobalSize(hglobal);
            if byte_len == 0 || byte_len > MAX_CLIPBOARD_BYTES * 2 {
                return None;
            }

            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }

            let max_u16 = byte_len / 2;
            let slice = std::slice::from_raw_parts(ptr, max_u16);
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
            let text = String::from_utf16_lossy(&slice[..nul_pos]);
            let _ = GlobalUnlock(hglobal);
            Some(text)
        })();

        let _ = CloseClipboard();

        let Some(text) = text_opt else {
            return;
        };

        if text.trim().is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return;
        }

        if let Ok(Some(latest)) = db::get_latest_clipboard_text(&ctx.conn) {
            if latest == text {
                return;
            }
        }

        let now = Utc::now().to_rfc3339();
        if db::insert_clipboard_entry(&ctx.conn, &now, &app_name, &text).is_ok() {
            let _ = db::prune_clipboard_history(&ctx.conn, CLIPBOARD_MAX_DAYS, CLIPBOARD_MAX_ROWS);
        }
    }
}

#[cfg(windows)]
pub fn set_clipboard_text(text: &str) -> Result<(), String> {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_UNICODETEXT: u32 = 13;

    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        let hglobal: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, byte_len)
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let dst = GlobalLock(hglobal) as *mut u16;
        if dst.is_null() {
            return Err("GlobalLock failed".to_string());
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
        let _ = GlobalUnlock(hglobal);

        let mut opened = false;
        for _ in 0..4 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if !opened {
            return Err("Failed to open Windows clipboard".to_string());
        }

        let res = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| format!("EmptyClipboard failed: {e}"))?;
            SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hglobal.0)))
                .map_err(|e| format!("SetClipboardData failed: {e}"))?;
            Ok(())
        })();

        let _ = CloseClipboard();
        res
    }
}

#[cfg(not(windows))]
pub fn set_clipboard_text(_text: &str) -> Result<(), String> {
    Err("Clipboard control is only supported on Windows".to_string())
}

#[cfg(windows)]
pub fn get_clipboard_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return None;
        }
        let mut opened = false;
        for _ in 0..4 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if !opened {
            return None;
        }

        let result = (|| -> Option<String> {
            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let hglobal = HGLOBAL(handle.0);
            let byte_len = GlobalSize(hglobal);
            if byte_len == 0 || byte_len > MAX_CLIPBOARD_BYTES * 2 {
                return None;
            }
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let max_u16 = byte_len / 2;
            let slice = std::slice::from_raw_parts(ptr, max_u16);
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
            let text = String::from_utf16_lossy(&slice[..nul_pos]);
            let _ = GlobalUnlock(hglobal);
            Some(text)
        })();

        let _ = CloseClipboard();
        result
    }
}

#[cfg(not(windows))]
pub fn get_clipboard_text() -> Option<String> {
    None
}
