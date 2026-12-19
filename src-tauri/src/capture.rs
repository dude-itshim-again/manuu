use crate::db::{self, PrivacyRule};
use crate::models::ModelPaths;
use crate::ocr::OfflineOcr;
use crate::throttle::{self, ThrottleDecision};
use chrono::Utc;
use image::imageops::FilterType;
use image::{DynamicImage, GrayImage, RgbaImage};
use regex::Regex;
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use sysinfo::{CpuRefreshKind, RefreshKind, System};

const IDLE_THRESHOLD_MS: u32 = 10_000;
const DHASH_THRESHOLD: u32 = 3;
const MAX_CAPTURE_WIDTH: u32 = 1920;
const WEBP_QUALITY: f32 = 75.0;
const MAX_STORED_CAPTURES: usize = 2000;
const MAX_CPU_FOR_EMBEDDING_PCT: f32 = 40.0;
const WORKER_SPAWN_COOLDOWN_SECS: u64 = 10;

#[derive(Clone)]
pub struct CaptureControl {
    paused: Arc<AtomicBool>,
    status_label: Arc<Mutex<String>>,
    ocr_total_ms: Arc<AtomicU64>,
    ocr_samples: Arc<AtomicU64>,
    last_cpu_pct: Arc<AtomicU64>,
}

impl Default for CaptureControl {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureControl {
    pub fn new() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            status_label: Arc::new(Mutex::new("Active".to_string())),
            ocr_total_ms: Arc::new(AtomicU64::new(0)),
            ocr_samples: Arc::new(AtomicU64::new(0)),
            last_cpu_pct: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn toggle(&self) -> bool {
        let prev = self.paused.fetch_xor(true, Ordering::SeqCst);
        let now_paused = !prev;
        if let Ok(mut guard) = self.status_label.lock() {
            *guard = if now_paused {
                "Manual Pause".to_string()
            } else {
                "Active".to_string()
            };
        }
        now_paused
    }

    pub fn status_label(&self) -> String {
        self.status_label
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "Active".to_string())
    }

    pub fn set_status_label(&self, label: String) {
        if let Ok(mut guard) = self.status_label.lock() {
            *guard = label;
        }
    }

    pub fn record_ocr_duration_ms(&self, ms: u64) {
        self.ocr_total_ms.fetch_add(ms, Ordering::Relaxed);
        self.ocr_samples.fetch_add(1, Ordering::Relaxed);
    }

    pub fn avg_ocr_latency_ms(&self) -> f64 {
        let samples = self.ocr_samples.load(Ordering::Relaxed);
        if samples == 0 {
            0.0
        } else {
            self.ocr_total_ms.load(Ordering::Relaxed) as f64 / samples as f64
        }
    }

    pub fn set_last_cpu_pct(&self, cpu_pct: f32) {
        self.last_cpu_pct
            .store(cpu_pct.max(0.0).round() as u64, Ordering::Relaxed);
    }

    pub fn last_cpu_pct(&self) -> f32 {
        self.last_cpu_pct.load(Ordering::Relaxed) as f32
    }
}

struct CompiledRules {
    process_names: Vec<String>,
    title_regexes: Vec<Regex>,
}

impl CompiledRules {
    fn from_db_rules(rules: &[PrivacyRule]) -> Self {
        let mut process_names = Vec::new();
        let mut title_regexes = Vec::new();
        for rule in rules {
            match rule.rule_type.as_str() {
                "process" => process_names.push(rule.pattern.trim().to_lowercase()),
                "regex" => {
                    if let Ok(re) = Regex::new(&rule.pattern) {
                        title_regexes.push(re);
                    }
                }
                _ => {}
            }
        }
        Self {
            process_names,
            title_regexes,
        }
    }

    fn matches(&self, app_name: &str, window_title: &str) -> bool {
        let app_lower = app_name.trim().to_lowercase();
        if self.process_names.iter().any(|p| p == &app_lower) {
            return true;
        }
        self.title_regexes
            .iter()
            .any(|re| re.is_match(window_title) || re.is_match(app_name))
    }
}

#[derive(Debug)]
struct ActiveWindowInfo {
    hwnd_raw: isize,
    app_name: String,
    window_title: String,
    center_x: i32,
    center_y: i32,
}

pub fn spawn_capture_worker<F>(
    db_path: PathBuf,
    captures_dir: PathBuf,
    control: CaptureControl,
    on_status_change: F,
) where
    F: Fn(&str, &str) + Send + 'static,
{
    if let Err(e) = std::fs::create_dir_all(&captures_dir) {
        eprintln!("[manuu] Failed to create captures directory: {e}");
        return;
    }

    let (tx, rx) = mpsc::sync_channel::<()>(1);

    #[cfg(windows)]
    spawn_foreground_hook_thread(tx.clone());

    let _ = std::thread::Builder::new()
        .name("manuu-capture".to_string())
        .spawn(move || {
            run_capture_loop(db_path, captures_dir, control, rx, on_status_change);
        });
}

fn format_status_and_tooltip(paused_manual: bool, decision: &ThrottleDecision) -> (String, String) {
    if paused_manual {
        return (
            "Manual Pause".to_string(),
            "Manuu — Paused (Manual)".to_string(),
        );
    }
    match decision {
        ThrottleDecision::Active => (
            "Active".to_string(),
            "Manuu — Ctrl+Shift+Space | Voice: Ctrl+Shift+V".to_string(),
        ),
        ThrottleDecision::PauseCapture(reason) => (
            format!("Auto-Paused: {reason}"),
            format!("Manuu — Paused ({reason})"),
        ),
        ThrottleDecision::PauseWorkerOnly(reason) => (
            format!("Throttled: {reason}"),
            format!("Manuu — Paused ({reason})"),
        ),
    }
}

fn run_capture_loop<F>(
    db_path: PathBuf,
    captures_dir: PathBuf,
    control: CaptureControl,
    rx: mpsc::Receiver<()>,
    on_status_change: F,
) where
    F: Fn(&str, &str) + Send + 'static,
{
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let conn = match db::open_wal_connection(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[manuu] Capture thread failed to open memory.db: {e}");
            return;
        }
    };

    let data_dir = captures_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let mut sys = System::new_with_specifics(
        RefreshKind::nothing().with_cpu(CpuRefreshKind::everything()),
    )
    .ok();
    if let Some(s) = sys.as_mut() {
        s.refresh_cpu_usage();
    }

    let mut active_worker: Option<Child> = None;
    let mut last_worker_spawn = Instant::now() - Duration::from_secs(WORKER_SPAWN_COOLDOWN_SECS);
    let mut last_reported_status = String::new();

    let ocr = match OfflineOcr::new() {
        Ok(engine) => Some(engine),
        Err(e) => {
            eprintln!("[manuu] Offline OCR initialization failed (continuing without OCR): {e}");
            None
        }
    };

    let mut last_dhash = db::get_latest_capture_dhash(&conn)
        .ok()
        .flatten()
        .and_then(|hex| u64::from_str_radix(&hex, 16).ok());

    let mut last_capture_at = Instant::now() - Duration::from_secs(10);

    loop {
        let auto_throttle_enabled = db::is_auto_throttle_enabled(&conn);
        let interval_secs = throttle::recommended_capture_interval_secs(auto_throttle_enabled);

        let triggered_by_switch = rx
            .recv_timeout(Duration::from_secs(interval_secs))
            .is_ok();

        if triggered_by_switch {
            // Allow the newly focused window to finish painting and coalesce rapid switches.
            std::thread::sleep(Duration::from_millis(350));
            while rx.try_recv().is_ok() {}
        }

        let cpu_pct = if let Some(s) = sys.as_mut() {
            s.refresh_cpu_usage();
            s.global_cpu_usage()
        } else {
            0.0
        };
        control.set_last_cpu_pct(cpu_pct);

        let manual_pause = control.is_paused();
        let decision = if manual_pause {
            ThrottleDecision::PauseCapture("Manual".to_string())
        } else {
            throttle::evaluate_throttle_state(cpu_pct, auto_throttle_enabled)
        };

        let (status_label, tooltip) = format_status_and_tooltip(manual_pause, &decision);
        control.set_status_label(status_label.clone());
        if status_label != last_reported_status {
            last_reported_status = status_label.clone();
            on_status_change(&status_label, &tooltip);
        }

        if manual_pause || decision.should_pause_capture() {
            continue;
        }

        if !decision.should_pause_worker() {
            if let Some(s) = sys.as_ref() {
                maybe_spawn_embed_worker(
                    &conn,
                    &db_path,
                    &data_dir,
                    s,
                    &mut active_worker,
                    &mut last_worker_spawn,
                );
            }
        }

        if user_idle_ms() > IDLE_THRESHOLD_MS {
            continue;
        }

        if last_capture_at.elapsed() < Duration::from_millis(1200) {
            continue;
        }

        let Some(win_info) = active_foreground_window() else {
            continue;
        };

        if win_info.window_title == "Manuu Command Bar" || win_info.window_title.trim().is_empty() {
            continue;
        }

        // Strict privacy gate BEFORE capturing any screen pixels or extracting URLs/paths.
        if is_blocked_by_privacy_rules(&conn, &win_info.app_name, &win_info.window_title) {
            continue;
        }

        last_capture_at = Instant::now();

        let source_path = extract_source_path(
            win_info.hwnd_raw,
            &win_info.app_name,
            &win_info.window_title,
        );

        let Some(raw_rgba) = capture_monitor_at(win_info.center_x, win_info.center_y) else {
            continue;
        };

        let hash = compute_dhash(&raw_rgba);
        if let Some(prev) = last_dhash {
            if (hash ^ prev).count_ones() <= DHASH_THRESHOLD {
                continue;
            }
        }

        let processed = downscale_if_needed(raw_rgba, MAX_CAPTURE_WIDTH);
        let ocr_started = Instant::now();
        let ocr_text = match &ocr {
            Some(engine) => match engine.recognize_rgba(
                processed.width(),
                processed.height(),
                processed.as_raw(),
            ) {
                Ok(text) => {
                    control.record_ocr_duration_ms(ocr_started.elapsed().as_millis() as u64);
                    text
                }
                Err(err) => {
                    eprintln!("[manuu] OCR recognition failed: {err}");
                    String::new()
                }
            },
            None => String::new(),
        };

        let now = Utc::now();
        let filename = format!("{}.webp", now.format("%Y%m%d_%H%M%S_%3f"));
        let output_path = captures_dir.join(filename);

        if let Err(e) = encode_lossy_webp(&processed, &output_path) {
            eprintln!("[manuu] Failed to save WebP capture: {e}");
            continue;
        }

        let dhash_hex = format!("{hash:016x}");
        let captured_at = now.to_rfc3339();
        let image_path_str = output_path.to_string_lossy().to_string();

        if let Err(e) = db::insert_capture(
            &conn,
            &captured_at,
            &win_info.app_name,
            &win_info.window_title,
            source_path.as_deref(),
            &image_path_str,
            &dhash_hex,
            &ocr_text,
        ) {
            eprintln!("[manuu] Failed to insert capture into SQLite: {e}");
            let _ = std::fs::remove_file(&output_path);
            continue;
        }

        last_dhash = Some(hash);
        let _ = db::prune_old_captures(&conn, MAX_STORED_CAPTURES);

        if let Some(s) = sys.as_ref() {
            maybe_spawn_embed_worker(
                &conn,
                &db_path,
                &data_dir,
                s,
                &mut active_worker,
                &mut last_worker_spawn,
            );
        }
    }
}

fn build_embed_worker_command(
    worker_exe: &Path,
    db_path: &Path,
    data_dir: &Path,
    batch_size: usize,
) -> Command {
    let mut cmd = Command::new(worker_exe);
    cmd.arg("--db")
        .arg(db_path)
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--batch")
        .arg(batch_size.to_string());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(IDLE_PRIORITY_CLASS | CREATE_NO_WINDOW);
    }

    cmd
}

fn maybe_spawn_embed_worker(
    conn: &Connection,
    db_path: &Path,
    data_dir: &Path,
    sys: &System,
    active_worker: &mut Option<Child>,
    last_worker_spawn: &mut Instant,
) {
    if let Some(child) = active_worker.as_mut() {
        match child.try_wait() {
            Ok(Some(_)) => *active_worker = None,
            Ok(None) => return, // Still running.
            Err(_) => *active_worker = None,
        }
    }

    if last_worker_spawn.elapsed() < Duration::from_secs(WORKER_SPAWN_COOLDOWN_SECS) {
        return;
    }

    if sys.global_cpu_usage() > MAX_CPU_FOR_EMBEDDING_PCT {
        return;
    }

    if !ModelPaths::from_data_dir(data_dir).is_ready() {
        return;
    }

    let pending_captures = db::count_unembedded_captures(conn).unwrap_or(0);
    let pending_chunks = db::count_unembedded_file_chunks(conn).unwrap_or(0);
    if pending_captures <= 0 && pending_chunks <= 0 {
        return;
    }

    let Some(worker_exe) = find_embed_worker_exe() else {
        return;
    };

    let mut cmd = build_embed_worker_command(&worker_exe, db_path, data_dir, 24);
    if let Ok(child) = cmd.spawn() {
        *active_worker = Some(child);
        *last_worker_spawn = Instant::now();
    }
}

pub fn spawn_embed_worker_detached(db_path: &Path, data_dir: &Path) -> Option<Child> {
    if !ModelPaths::from_data_dir(data_dir).is_ready() {
        return None;
    }

    let mut sys = System::new_with_specifics(
        RefreshKind::nothing().with_cpu(CpuRefreshKind::everything()),
    )
    .ok()?;
    sys.refresh_cpu_usage();
    std::thread::sleep(Duration::from_millis(220));
    sys.refresh_cpu_usage();
    let cpu = sys.global_cpu_usage();
    let auto_enabled = db::open_wal_connection(db_path)
        .map(|c| db::is_auto_throttle_enabled(&c))
        .unwrap_or(true);
    if throttle::evaluate_throttle_state(cpu, auto_enabled).should_pause_worker() {
        return None;
    }

    let worker_exe = find_embed_worker_exe()?;
    build_embed_worker_command(&worker_exe, db_path, data_dir, 24)
        .spawn()
        .ok()
}

/// Immediately spawns `embed-worker` regardless of battery/CPU schedule (used by Dashboard maintenance).
pub fn spawn_embed_worker_force(db_path: &Path, data_dir: &Path, batch_size: usize) -> Result<Child, String> {
    if !ModelPaths::from_data_dir(data_dir).is_ready() {
        return Err("MobileCLIP2-S0 ONNX models are not downloaded yet.".to_string());
    }
    let worker_exe = find_embed_worker_exe()
        .ok_or_else(|| "embed-worker.exe not found next to main executable.".to_string())?;
    build_embed_worker_command(&worker_exe, db_path, data_dir, batch_size)
        .spawn()
        .map_err(|e| format!("Failed to launch embed-worker: {e}"))
}

fn find_embed_worker_exe() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let dir = current.parent()?;
    let exe_name = if cfg!(windows) {
        "embed-worker.exe"
    } else {
        "embed-worker"
    };
    let candidate = dir.join(exe_name);
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

pub fn is_blocked_by_privacy_rules(conn: &Connection, app_name: &str, window_title: &str) -> bool {
    let Ok(rules) = db::load_privacy_rules(conn) else {
        return true; // Fail closed if privacy rules cannot be read.
    };
    let compiled = CompiledRules::from_db_rules(&rules);
    compiled.matches(app_name, window_title)
}

pub fn foreground_app_and_title() -> Option<(String, String)> {
    active_foreground_window().map(|w| (w.app_name, w.window_title))
}

/// Computes a 64-bit difference hash (dHash) over a 9x8 grayscale downscale.
pub(crate) fn compute_dhash(img: &RgbaImage) -> u64 {
    let luma: GrayImage = DynamicImage::ImageRgba8(img.clone()).into_luma8();
    let small = image::imageops::resize(&luma, 9, 8, FilterType::Triangle);

    let mut hash: u64 = 0;
    for y in 0..8 {
        for x in 0..8 {
            let left = small.get_pixel(x, y)[0];
            let right = small.get_pixel(x + 1, y)[0];
            if left > right {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    hash
}

fn downscale_if_needed(img: RgbaImage, max_width: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w <= max_width || w == 0 || h == 0 {
        return img;
    }
    let new_h = ((h as u64 * max_width as u64) / w as u64).max(1) as u32;
    image::imageops::resize(&img, max_width, new_h, FilterType::Triangle)
}

fn encode_lossy_webp(img: &RgbaImage, path: &Path) -> Result<(), String> {
    let encoder = webp::Encoder::from_rgba(img.as_raw(), img.width(), img.height());
    let mem = encoder.encode(WEBP_QUALITY);
    std::fs::write(path, &*mem).map_err(|e| format!("Failed to write WebP file {:?}: {e}", path))
}

fn capture_monitor_at(x: i32, y: i32) -> Option<RgbaImage> {
    let monitor = xcap::Monitor::from_point(x, y).ok().or_else(|| {
        xcap::Monitor::all()
            .ok()
            .and_then(|mut list| if list.is_empty() { None } else { Some(list.remove(0)) })
    })?;

    let captured = monitor.capture_image().ok()?;
    let w = captured.width();
    let h = captured.height();
    let raw = captured.into_raw();
    RgbaImage::from_raw(w, h, raw)
}

#[cfg(windows)]
static HOOK_SENDER: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();

#[cfg(windows)]
fn spawn_foreground_hook_thread(tx: mpsc::SyncSender<()>) {
    let _ = HOOK_SENDER.set(tx);
    let _ = std::thread::Builder::new()
        .name("manuu-winevent".to_string())
        .spawn(|| unsafe {
            use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, GetMessageW, TranslateMessage, EVENT_SYSTEM_FOREGROUND, MSG,
                WINEVENT_OUTOFCONTEXT,
            };

            unsafe extern "system" fn win_event_proc(
                _hook: HWINEVENTHOOK,
                _event: u32,
                _hwnd: windows::Win32::Foundation::HWND,
                _id_object: i32,
                _id_child: i32,
                _id_event_thread: u32,
                _event_time: u32,
            ) {
                if let Some(sender) = HOOK_SENDER.get() {
                    let _ = sender.try_send(());
                }
            }

            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            if !hook.is_invalid() {
                let _ = UnhookWinEvent(hook);
            }
        });
}

#[cfg(windows)]
fn user_idle_ms() -> u32 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    unsafe {
        let mut lii = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut lii).as_bool() {
            GetTickCount().wrapping_sub(lii.dwTime)
        } else {
            0
        }
    }
}

#[cfg(not(windows))]
fn user_idle_ms() -> u32 {
    0
}

#[cfg(windows)]
fn active_foreground_window() -> Option<ActiveWindowInfo> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, RECT};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId,
    };

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }

        let len = GetWindowTextLengthW(hwnd);
        let window_title = if len > 0 {
            let mut buf = vec![0u16; (len as usize) + 1];
            let copied = GetWindowTextW(hwnd, &mut buf);
            if copied > 0 {
                String::from_utf16_lossy(&buf[..copied as usize])
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));

        let mut app_name = String::from("unknown");

        if pid != 0 {
            if let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut path_buf = vec![0u16; 512];
                let mut size = path_buf.len() as u32;
                if QueryFullProcessImageNameW(
                    proc_handle,
                    PROCESS_NAME_FORMAT(0),
                    PWSTR(path_buf.as_mut_ptr()),
                    &mut size,
                )
                .is_ok()
                {
                    let full = String::from_utf16_lossy(&path_buf[..size as usize]);
                    if let Some(name) = Path::new(&full).file_name().and_then(|n| n.to_str()) {
                        app_name = name.to_string();
                    }
                }
                let _ = CloseHandle(proc_handle);
            }
        }

        let mut rect = RECT::default();
        let (center_x, center_y) = if GetWindowRect(hwnd, &mut rect).is_ok() {
            ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2)
        } else {
            (0, 0)
        };

        Some(ActiveWindowInfo {
            hwnd_raw: hwnd.0 as isize,
            app_name,
            window_title,
            center_x,
            center_y,
        })
    }
}

#[cfg(not(windows))]
fn active_foreground_window() -> Option<ActiveWindowInfo> {
    None
}

pub(crate) fn is_browser_process(app_name: &str) -> bool {
    matches!(
        app_name.trim().to_lowercase().as_str(),
        "brave.exe" | "msedge.exe" | "chrome.exe"
    )
}

fn extract_source_path(hwnd_raw: isize, app_name: &str, window_title: &str) -> Option<String> {
    if is_browser_process(app_name) {
        if let Some(url) = extract_browser_url_with_timeout(hwnd_raw, Duration::from_millis(250)) {
            return Some(url);
        }
    }
    extract_local_file_path(window_title)
}

pub(crate) fn extract_local_file_path(window_title: &str) -> Option<String> {
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    let re = PATH_RE.get_or_init(|| {
        Regex::new(r#"(?i)\b([a-z]:\\[^<>:"/|?*\r\n]+)"#).expect("valid path regex")
    });

    for cap in re.captures_iter(window_title) {
        let candidate = cap.get(1)?.as_str().trim();
        // Strip common trailing editor/viewer suffixes like " - Notepad" or " - Visual Studio Code".
        let cleaned = candidate
            .split(" - ")
            .next()
            .unwrap_or(candidate)
            .trim()
            .trim_end_matches(|c: char| c == ']' || c == ')' || c == '*');
        if !cleaned.is_empty() && Path::new(cleaned).exists() {
            return Some(cleaned.to_string());
        }
        // Even if file was transient or remote share, keep a clear full file path with extension.
        if cleaned.contains('.') && cleaned.len() > 4 {
            return Some(cleaned.to_string());
        }
    }
    None
}

fn normalize_extracted_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(' ') {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("file:///")
    {
        return Some(trimmed.to_string());
    }
    // Windows drive path (e.g. "C:/Users/.../doc.pdf" or "D:\docs\a.pdf") shown in browser address bars
    if trimmed.len() >= 3
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && (trimmed.as_bytes()[2] == b'\\' || trimmed.as_bytes()[2] == b'/')
    {
        return Some(trimmed.replace('/', "\\"));
    }
    if trimmed.contains('.') && !lower.starts_with("about:") {
        return Some(format!("https://{trimmed}"));
    }
    None
}

#[cfg(windows)]
pub(crate) fn extract_browser_url_with_timeout(hwnd_raw: isize, timeout: Duration) -> Option<String> {
    let (tx, rx) = mpsc::sync_channel::<Option<String>>(1);
    let _ = std::thread::Builder::new()
        .name("manuu-uia".to_string())
        .spawn(move || {
            let url = extract_browser_url_uia(hwnd_raw);
            let _ = tx.send(url);
        });
    rx.recv_timeout(timeout).ok().flatten()
}

#[cfg(not(windows))]
pub(crate) fn extract_browser_url_with_timeout(_hwnd_raw: isize, _timeout: Duration) -> Option<String> {
    None
}

#[cfg(windows)]
fn extract_browser_url_uia(hwnd_raw: isize) -> Option<String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_I4};
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationValuePattern, TreeScope_Descendants,
        UIA_ControlTypePropertyId, UIA_EditControlTypeId, UIA_ValuePatternId,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
        let root = automation
            .ElementFromHandle(HWND(hwnd_raw as *mut std::ffi::c_void))
            .ok()?;

        let edit_type = VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_I4,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 {
                        lVal: UIA_EditControlTypeId.0,
                    },
                }),
            },
        };
        let cond = automation
            .CreatePropertyCondition(UIA_ControlTypePropertyId, &edit_type)
            .ok()?;
        let edits = root.FindAll(TreeScope_Descendants, &cond).ok()?;
        let count = edits.Length().ok()?;

        for idx in 0..count.min(12) {
            let Ok(elem) = edits.GetElement(idx) else {
                continue;
            };
            let name = elem
                .CurrentName()
                .map(|b| b.to_string().to_lowercase())
                .unwrap_or_default();

            let is_address_bar =
                name.contains("address") || name.contains("url") || name.contains("search bar");

            if let Ok(pattern) = elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            {
                if let Ok(val) = pattern.CurrentValue() {
                    let raw = val.to_string();
                    if is_address_bar || raw.contains("://") {
                        if let Some(normalized) = normalize_extracted_url(&raw) {
                            return Some(normalized);
                        }
                    }
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_rules_block_password_managers_and_incognito_titles() {
        let rules = vec![
            PrivacyRule {
                id: 1,
                rule_type: "process".to_string(),
                pattern: "1password.exe".to_string(),
            },
            PrivacyRule {
                id: 2,
                rule_type: "regex".to_string(),
                pattern: "(?i)(incognito|inprivate|private browsing|password|sign in)".to_string(),
            },
        ];

        let compiled = CompiledRules::from_db_rules(&rules);
        assert!(compiled.matches("1Password.exe", "Vault"));
        assert!(compiled.matches("msedge.exe", "New Tab - InPrivate"));
        assert!(compiled.matches("brave.exe", "Dashboard - Incognito"));
        assert!(compiled.matches("chrome.exe", "Sign in - Google Accounts"));
        assert!(!compiled.matches("brave.exe", "YouTube - Brave"));
    }

    #[test]
    fn dhash_detects_identical_vs_changed_frames() {
        let mut a = RgbaImage::new(64, 64);
        for (x, _, pixel) in a.enumerate_pixels_mut() {
            let v = (x * 3) as u8;
            *pixel = image::Rgba([v, v, v, 255]);
        }
        let mut b = a.clone();
        b.put_pixel(10, 10, image::Rgba([255, 0, 0, 255]));

        let ha = compute_dhash(&a);
        let hb = compute_dhash(&b);
        assert!((ha ^ hb).count_ones() <= DHASH_THRESHOLD);

        let mut c = RgbaImage::new(64, 64);
        for (x, _, pixel) in c.enumerate_pixels_mut() {
            let v = 255u8.saturating_sub((x * 3) as u8);
            *pixel = image::Rgba([v, v, v, 255]);
        }
        let hc = compute_dhash(&c);
        assert!((ha ^ hc).count_ones() > DHASH_THRESHOLD);
    }
}
