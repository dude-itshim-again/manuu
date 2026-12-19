use crate::clipboard;
use crate::ocr::OfflineOcr;
use crate::utils_cmd;
use image::RgbaImage;
use serde::Serialize;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, State, WebviewUrl, WebviewWindowBuilder};

pub struct FrozenMonitorFrame {
    pub image: RgbaImage,
    pub width: u32,
    pub height: u32,
    pub data_url: String,
}

#[derive(Default)]
pub struct SnipperState(pub Mutex<Option<FrozenMonitorFrame>>);

#[derive(Debug, Clone, Serialize)]
pub struct SnipperFrameDto {
    pub data_url: String,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct SnipperOcrResult {
    pub text: String,
    pub char_count: usize,
}

#[cfg(windows)]
fn cursor_point() -> (i32, i32) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut pt = POINT::default();
    unsafe {
        if GetCursorPos(&mut pt).is_ok() {
            return (pt.x, pt.y);
        }
    }
    (0, 0)
}

#[cfg(not(windows))]
fn cursor_point() -> (i32, i32) {
    (0, 0)
}

fn capture_active_monitor() -> Result<(RgbaImage, i32, i32, u32, u32), String> {
    let (cx, cy) = cursor_point();
    let monitor = xcap::Monitor::from_point(cx, cy)
        .ok()
        .or_else(|| {
            xcap::Monitor::all()
                .ok()
                .and_then(|mut list| if list.is_empty() { None } else { Some(list.remove(0)) })
        })
        .ok_or_else(|| "No active monitor found for Region OCR".to_string())?;

    let mon_x = monitor.x().unwrap_or(0);
    let mon_y = monitor.y().unwrap_or(0);

    let captured = monitor
        .capture_image()
        .map_err(|e| format!("Failed to capture monitor frame: {e}"))?;
    let w = captured.width();
    let h = captured.height();
    let img = RgbaImage::from_raw(w, h, captured.into_raw())
        .ok_or_else(|| "Invalid RGBA monitor buffer".to_string())?;

    Ok((img, mon_x, mon_y, w, h))
}

/// Freezes the active monitor in memory and opens the transient borderless `snipper` overlay window.
pub fn open_region_snipper(app: &AppHandle) -> Result<(), String> {
    if let Some(main_win) = app.get_webview_window("main") {
        if main_win.is_visible().unwrap_or(false) {
            let _ = main_win.hide();
            std::thread::sleep(std::time::Duration::from_millis(60));
        }
    }

    if let Some(existing) = app.get_webview_window("snipper") {
        let _ = existing.destroy();
    }

    let (img, mon_x, mon_y, width, height) = capture_active_monitor()?;
    let encoded = webp::Encoder::from_rgba(img.as_raw(), width, height).encode(88.0);
    let b64 = utils_cmd::base64_encode(&encoded);
    let data_url = format!("data:image/webp;base64,{b64}");

    {
        let state = app.state::<SnipperState>();
        let mut guard = state
            .0
            .lock()
            .map_err(|_| "Snipper state lock poisoned".to_string())?;
        *guard = Some(FrozenMonitorFrame {
            image: img,
            width,
            height,
            data_url,
        });
    }

    let win = WebviewWindowBuilder::new(app, "snipper", WebviewUrl::App("index.html".into()))
        .title("Manuu Region Snipper")
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .visible(false)
        .build()
        .map_err(|e| format!("Failed to create snipper overlay window: {e}"))?;

    let _ = win.set_position(PhysicalPosition::new(mon_x, mon_y));
    let _ = win.set_size(PhysicalSize::new(width, height));
    let _ = win.show();
    let _ = win.set_focus();

    Ok(())
}

#[tauri::command]
pub fn start_region_snipper(app: AppHandle) -> Result<(), String> {
    open_region_snipper(&app)
}

#[tauri::command]
pub fn get_snipper_frame(state: State<'_, SnipperState>) -> Result<SnipperFrameDto, String> {
    let guard = state
        .0
        .lock()
        .map_err(|_| "Snipper state lock poisoned".to_string())?;
    let frame = guard
        .as_ref()
        .ok_or_else(|| "No frozen monitor frame available".to_string())?;
    Ok(SnipperFrameDto {
        data_url: frame.data_url.clone(),
        pixel_width: frame.width,
        pixel_height: frame.height,
    })
}

#[tauri::command]
pub fn cancel_snipper(app: AppHandle, state: State<'_, SnipperState>) {
    if let Ok(mut guard) = state.0.lock() {
        *guard = None;
    }
    if let Some(win) = app.get_webview_window("snipper") {
        let _ = win.destroy();
    }
}

#[tauri::command]
pub fn complete_snipper_ocr(
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    app: AppHandle,
    state: State<'_, SnipperState>,
) -> Result<SnipperOcrResult, String> {
    let frame = {
        let mut guard = state
            .0
            .lock()
            .map_err(|_| "Snipper state lock poisoned".to_string())?;
        guard.take()
    };

    if let Some(win) = app.get_webview_window("snipper") {
        let _ = win.destroy();
    }

    let frame = frame.ok_or_else(|| "No frozen monitor frame found".to_string())?;

    let cx = x.min(frame.width.saturating_sub(1));
    let cy = y.min(frame.height.saturating_sub(1));
    let cw = width.min(frame.width.saturating_sub(cx));
    let ch = height.min(frame.height.saturating_sub(cy));

    if cw < 6 || ch < 6 {
        return Err("Selected region is too small for OCR.".to_string());
    }

    let cropped = image::imageops::crop_imm(&frame.image, cx, cy, cw, ch).to_image();

    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let ocr = OfflineOcr::new()?;
    let text = ocr.recognize_rgba(cropped.width(), cropped.height(), cropped.as_raw())?;
    let trimmed = text.trim().to_string();

    if !trimmed.is_empty() {
        clipboard::set_clipboard_text(&trimmed)?;
    }

    let char_count = trimmed.chars().count();
    let _ = app.emit(
        "snipper-ocr-complete",
        SnipperOcrResult {
            text: trimmed.clone(),
            char_count,
        },
    );

    if let Some(tray) = app.tray_by_id("main-tray") {
        let tip = if trimmed.is_empty() {
            "Manuu — Region OCR: no text detected".to_string()
        } else {
            format!("Manuu — Copied {char_count} chars from screen OCR")
        };
        let _ = tray.set_tooltip(Some(&tip));
    }

    Ok(SnipperOcrResult {
        text: trimmed,
        char_count,
    })
}
