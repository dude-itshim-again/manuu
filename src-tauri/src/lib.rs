pub mod backup;
pub mod bookmarks;
pub mod capture;
pub mod clipboard;
pub mod db;
pub mod diagnostics;
pub mod embeddings;
pub mod indexer;
pub mod landrop;
pub mod launcher;
pub mod logging;
pub mod models;
pub mod ocr;
pub mod plugins;
pub mod rag;
pub mod router;
pub mod snippets;
pub mod snipper;
pub mod sysctrl;
pub mod throttle;
pub mod utils_cmd;
pub mod voice;
pub mod workspaces;

use bookmarks::BookmarkCache;
use capture::CaptureControl;
use db::DbState;
use embeddings::TextEmbedderCache;
use landrop::LanDropState;
use models::ModelPaths;
use plugins::PluginRegistry;
use rag::RagControl;
use router::PendingActionsState;
use serde::Serialize;
use snipper::SnipperState;
use std::sync::{Arc, Mutex, OnceLock};
use sysctrl::LastActiveWindow;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use voice::VoiceControl;

static CACHED_OCR_AVAILABLE: OnceLock<bool> = OnceLock::new();

pub fn check_ocr_available_cached() -> bool {
    *CACHED_OCR_AVAILABLE.get_or_init(|| {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        ocr::OfflineOcr::new().is_ok()
    })
}

#[derive(Debug, Clone, Default)]
pub struct ActiveHotkeys {
    pub launcher_shortcut: Option<Shortcut>,
    pub launcher_str: String,
    pub launcher_error: Option<String>,
    pub voice_shortcut: Option<Shortcut>,
    pub voice_str: String,
    pub voice_error: Option<String>,
    pub snipper_shortcut: Option<Shortcut>,
    pub snipper_str: String,
    pub snipper_error: Option<String>,
}

pub struct HotkeyRegistry(pub Mutex<ActiveHotkeys>);

#[derive(Debug, Clone, Serialize)]
pub struct HotkeyStateDto {
    pub launcher: String,
    pub voice: String,
    pub snipper: String,
    pub launcher_error: Option<String>,
    pub voice_error: Option<String>,
    pub snipper_error: Option<String>,
}

impl From<&ActiveHotkeys> for HotkeyStateDto {
    fn from(v: &ActiveHotkeys) -> Self {
        Self {
            launcher: v.launcher_str.clone(),
            voice: v.voice_str.clone(),
            snipper: v.snipper_str.clone(),
            launcher_error: v.launcher_error.clone(),
            voice_error: v.voice_error.clone(),
            snipper_error: v.snipper_error.clone(),
        }
    }
}

pub fn parse_hotkey_string(raw: &str) -> Result<(Shortcut, String), String> {
    let tokens: Vec<&str> = raw
        .split('+')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.len() < 2 {
        return Err("Shortcut must combine at least one modifier (Ctrl/Alt/Shift) and a key.".to_string());
    }

    let mut modifiers = Modifiers::empty();
    let mut mod_labels: Vec<&'static str> = Vec::new();
    let mut key_code: Option<(Code, String)> = None;

    for token in tokens {
        match token.to_lowercase().as_str() {
            "ctrl" | "control" => {
                if !modifiers.contains(Modifiers::CONTROL) {
                    modifiers |= Modifiers::CONTROL;
                    mod_labels.push("Ctrl");
                }
            }
            "shift" => {
                if !modifiers.contains(Modifiers::SHIFT) {
                    modifiers |= Modifiers::SHIFT;
                    mod_labels.push("Shift");
                }
            }
            "alt" | "option" => {
                if !modifiers.contains(Modifiers::ALT) {
                    modifiers |= Modifiers::ALT;
                    mod_labels.push("Alt");
                }
            }
            "win" | "super" | "meta" | "cmd" => {
                if !modifiers.contains(Modifiers::SUPER) {
                    modifiers |= Modifiers::SUPER;
                    mod_labels.push("Super");
                }
            }
            other => {
                if key_code.is_some() {
                    return Err(format!("Multiple primary keys in shortcut '{raw}'"));
                }
                let parsed = parse_key_code(other)
                    .ok_or_else(|| format!("Unsupported key '{token}' in shortcut '{raw}'"))?;
                key_code = Some(parsed);
            }
        }
    }

    if modifiers.is_empty() {
        return Err("Shortcut must include Ctrl, Alt, or Shift.".to_string());
    }
    let (code, key_label) =
        key_code.ok_or_else(|| format!("Shortcut '{raw}' is missing a primary key."))?;

    let mut ordered_mods = Vec::new();
    if modifiers.contains(Modifiers::CONTROL) {
        ordered_mods.push("Ctrl");
    }
    if modifiers.contains(Modifiers::ALT) {
        ordered_mods.push("Alt");
    }
    if modifiers.contains(Modifiers::SHIFT) {
        ordered_mods.push("Shift");
    }
    if modifiers.contains(Modifiers::SUPER) {
        ordered_mods.push("Super");
    }
    ordered_mods.push(&key_label);

    Ok((Shortcut::new(Some(modifiers), code), ordered_mods.join("+")))
}

fn parse_key_code(lower: &str) -> Option<(Code, String)> {
    match lower {
        "space" => Some((Code::Space, "Space".to_string())),
        "enter" | "return" => Some((Code::Enter, "Enter".to_string())),
        "tab" => Some((Code::Tab, "Tab".to_string())),
        "backspace" => Some((Code::Backspace, "Backspace".to_string())),
        "escape" | "esc" => Some((Code::Escape, "Escape".to_string())),
        "backquote" | "`" => Some((Code::Backquote, "Backquote".to_string())),
        "slash" | "/" => Some((Code::Slash, "Slash".to_string())),
        "period" | "." => Some((Code::Period, "Period".to_string())),
        "comma" | "," => Some((Code::Comma, "Comma".to_string())),
        "minus" | "-" => Some((Code::Minus, "Minus".to_string())),
        "equal" | "=" => Some((Code::Equal, "Equal".to_string())),
        "semicolon" | ";" => Some((Code::Semicolon, "Semicolon".to_string())),
        "a" => Some((Code::KeyA, "A".to_string())),
        "b" => Some((Code::KeyB, "B".to_string())),
        "c" => Some((Code::KeyC, "C".to_string())),
        "d" => Some((Code::KeyD, "D".to_string())),
        "e" => Some((Code::KeyE, "E".to_string())),
        "f" => Some((Code::KeyF, "F".to_string())),
        "g" => Some((Code::KeyG, "G".to_string())),
        "h" => Some((Code::KeyH, "H".to_string())),
        "i" => Some((Code::KeyI, "I".to_string())),
        "j" => Some((Code::KeyJ, "J".to_string())),
        "k" => Some((Code::KeyK, "K".to_string())),
        "l" => Some((Code::KeyL, "L".to_string())),
        "m" => Some((Code::KeyM, "M".to_string())),
        "n" => Some((Code::KeyN, "N".to_string())),
        "o" => Some((Code::KeyO, "O".to_string())),
        "p" => Some((Code::KeyP, "P".to_string())),
        "q" => Some((Code::KeyQ, "Q".to_string())),
        "r" => Some((Code::KeyR, "R".to_string())),
        "s" => Some((Code::KeyS, "S".to_string())),
        "t" => Some((Code::KeyT, "T".to_string())),
        "u" => Some((Code::KeyU, "U".to_string())),
        "v" => Some((Code::KeyV, "V".to_string())),
        "w" => Some((Code::KeyW, "W".to_string())),
        "x" => Some((Code::KeyX, "X".to_string())),
        "y" => Some((Code::KeyY, "Y".to_string())),
        "z" => Some((Code::KeyZ, "Z".to_string())),
        "0" | "digit0" => Some((Code::Digit0, "0".to_string())),
        "1" | "digit1" => Some((Code::Digit1, "1".to_string())),
        "2" | "digit2" => Some((Code::Digit2, "2".to_string())),
        "3" | "digit3" => Some((Code::Digit3, "3".to_string())),
        "4" | "digit4" => Some((Code::Digit4, "4".to_string())),
        "5" | "digit5" => Some((Code::Digit5, "5".to_string())),
        "6" | "digit6" => Some((Code::Digit6, "6".to_string())),
        "7" | "digit7" => Some((Code::Digit7, "7".to_string())),
        "8" | "digit8" => Some((Code::Digit8, "8".to_string())),
        "9" | "digit9" => Some((Code::Digit9, "9".to_string())),
        "f1" => Some((Code::F1, "F1".to_string())),
        "f2" => Some((Code::F2, "F2".to_string())),
        "f3" => Some((Code::F3, "F3".to_string())),
        "f4" => Some((Code::F4, "F4".to_string())),
        "f5" => Some((Code::F5, "F5".to_string())),
        "f6" => Some((Code::F6, "F6".to_string())),
        "f7" => Some((Code::F7, "F7".to_string())),
        "f8" => Some((Code::F8, "F8".to_string())),
        "f9" => Some((Code::F9, "F9".to_string())),
        "f10" => Some((Code::F10, "F10".to_string())),
        "f11" => Some((Code::F11, "F11".to_string())),
        "f12" => Some((Code::F12, "F12".to_string())),
        _ => None,
    }
}

pub fn register_launcher_shortcut(app: &AppHandle, shortcut: Shortcut) -> Result<(), String> {
    app.global_shortcut()
        .on_shortcut(shortcut, |app, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                toggle_command_bar(app);
            }
        })
        .map_err(|e| format!("{e}"))
}

pub fn register_voice_shortcut(
    app: &AppHandle,
    shortcut: Shortcut,
    voice_control: VoiceControl,
) -> Result<(), String> {
    app.global_shortcut()
        .on_shortcut(shortcut, move |app, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                show_command_bar(app);
                voice::trigger_push_to_talk(app.clone(), voice_control.clone());
            }
        })
        .map_err(|e| format!("{e}"))
}

pub fn register_snipper_shortcut(app: &AppHandle, shortcut: Shortcut) -> Result<(), String> {
    app.global_shortcut()
        .on_shortcut(shortcut, |app, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                if let Err(err) = snipper::open_region_snipper(app) {
                    tracing::warn!("Region OCR snipper failed: {err}");
                }
            }
        })
        .map_err(|e| format!("{e}"))
}

fn show_command_bar(app: &AppHandle) {
    app.state::<LastActiveWindow>().capture_current();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_size(tauri::LogicalSize::new(640.0, 72.0));
        let _ = window.center();
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        let _ = window.emit("command-bar-shown", ());
    }
}

fn show_dashboard_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("dashboard") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn toggle_command_bar(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let is_visible = window.is_visible().unwrap_or(false);
        if is_visible {
            let _ = window.hide();
            app.state::<TextEmbedderCache>().unload();
            if let Ok(mut pending) = app.state::<PendingActionsState>().0.lock() {
                pending.clear();
            }
        } else {
            show_command_bar(app);
        }
    }
}

fn setup_tray(app: &AppHandle, capture_control: CaptureControl) -> tauri::Result<TrayIcon> {
    let open_item = MenuItem::with_id(app, "open", "Open Command Bar", true, None::<&str>)?;
    let dashboard_item = MenuItem::with_id(app, "dashboard", "Dashboard", true, None::<&str>)?;
    let toggle_capture_item = MenuItem::with_id(
        app,
        "toggle_capture",
        "Pause Capture",
        true,
        None::<&str>,
    )?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&open_item, &dashboard_item, &toggle_capture_item, &quit_item],
    )?;

    let toggle_item_handle = toggle_capture_item.clone();

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .menu(&menu)
        .tooltip("Manuu — Ctrl+Shift+Space | Voice: Ctrl+Shift+V")
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "open" => show_command_bar(app),
            "dashboard" => show_dashboard_window(app),
            "toggle_capture" => {
                let paused = capture_control.toggle();
                let label = if paused {
                    "Resume Capture"
                } else {
                    "Pause Capture"
                };
                let _ = toggle_item_handle.set_text(label);
                if let Some(tray) = app.tray_by_id("main-tray") {
                    let tooltip = if paused {
                        "Manuu — Paused (Manual)"
                    } else {
                        "Manuu — Ctrl+Shift+Space | Voice: Ctrl+Shift+V"
                    };
                    let _ = tray.set_tooltip(Some(tooltip));
                }
            }
            "quit" => {
                app.state::<LanDropState>().stop();
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_command_bar(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)
}

fn register_initial_hotkeys(
    app: &AppHandle,
    voice_control: VoiceControl,
    launcher_pref: &str,
    voice_pref: &str,
    snipper_pref: &str,
) -> ActiveHotkeys {
    let mut state = ActiveHotkeys {
        launcher_str: launcher_pref.to_string(),
        voice_str: voice_pref.to_string(),
        snipper_str: snipper_pref.to_string(),
        ..Default::default()
    };

    match parse_hotkey_string(launcher_pref) {
        Ok((sc, canon)) => {
            state.launcher_str = canon.clone();
            match register_launcher_shortcut(app, sc) {
                Ok(()) => state.launcher_shortcut = Some(sc),
                Err(err) => {
                    let msg = format!("Hotkey '{canon}' unavailable: {err}");
                    tracing::warn!("{msg}");
                    state.launcher_error = Some(msg);
                }
            }
        }
        Err(err) => {
            tracing::warn!("Invalid launcher hotkey '{launcher_pref}': {err}");
            state.launcher_error = Some(err);
        }
    }

    match parse_hotkey_string(voice_pref) {
        Ok((sc, canon)) => {
            state.voice_str = canon.clone();
            match register_voice_shortcut(app, sc, voice_control) {
                Ok(()) => state.voice_shortcut = Some(sc),
                Err(err) => {
                    let msg = format!("Voice hotkey '{canon}' unavailable: {err}");
                    tracing::warn!("{msg}");
                    state.voice_error = Some(msg);
                }
            }
        }
        Err(err) => {
            tracing::warn!("Invalid voice hotkey '{voice_pref}': {err}");
            state.voice_error = Some(err);
        }
    }

    match parse_hotkey_string(snipper_pref) {
        Ok((sc, canon)) => {
            state.snipper_str = canon.clone();
            match register_snipper_shortcut(app, sc) {
                Ok(()) => state.snipper_shortcut = Some(sc),
                Err(err) => {
                    let msg = format!("Snipper hotkey '{canon}' unavailable: {err}");
                    tracing::warn!("{msg}");
                    state.snipper_error = Some(msg);
                }
            }
        }
        Err(err) => {
            tracing::warn!("Invalid snipper hotkey '{snipper_pref}': {err}");
            state.snipper_error = Some(err);
        }
    }

    state
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .on_window_event(|window, event| {
            if window.label() == "dashboard" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .setup(|app| {
            let data_dir = app
                .path()
                .app_local_data_dir()
                .map_err(|e| format!("Failed to resolve local data directory: {e}"))?;
            logging::init_logging(&data_dir);
            tracing::info!("Manuu starting up (data_dir={:?})", data_dir);

            let db_path = data_dir.join("memory.db");
            let captures_dir = data_dir.join("captures");

            let conn = db::init_db(&db_path)?;
            if let Ok(pruned) = db::prune_captures_older_than_days(&conn, 30) {
                if pruned > 0 {
                    tracing::info!("Pruned {pruned} captures older than 30 days");
                }
            }
            let _ = db::prune_clipboard_history(&conn, 7, 500);

            let launcher_pref = db::get_setting(&conn, "hotkey_launcher")
                .ok()
                .flatten()
                .unwrap_or_else(|| "Ctrl+Shift+Space".to_string());
            let voice_pref = db::get_setting(&conn, "hotkey_voice")
                .ok()
                .flatten()
                .unwrap_or_else(|| "Ctrl+Shift+V".to_string());
            let snipper_pref = db::get_setting(&conn, "hotkey_snipper")
                .ok()
                .flatten()
                .unwrap_or_else(|| "Ctrl+Shift+O".to_string());

            let initial_plugins = plugins::discover_plugins(&conn, &data_dir.join("plugins"));

            let bookmark_cache = Arc::new(BookmarkCache::default());

            app.manage(DbState(Mutex::new(conn)));
            app.manage(PendingActionsState::default());
            app.manage(LastActiveWindow::default());
            app.manage(RagControl::new());
            app.manage(PluginRegistry(Mutex::new(initial_plugins)));
            app.manage(SnipperState::default());
            app.manage(LanDropState::default());
            app.manage(bookmark_cache.clone());

            // Low-priority startup self-healing: clean orphaned captures & stale temp files + warm OCR availability check.
            let reconcile_db_path = db_path.clone();
            let reconcile_data_dir = data_dir.clone();
            let _ = std::thread::Builder::new()
                .name("manuu-reconcile".to_string())
                .spawn(move || {
                    #[cfg(windows)]
                    unsafe {
                        use windows::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                        };
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    }
                    let _ = check_ocr_available_cached();
                    if let Ok(c) = db::open_wal_connection(&reconcile_db_path) {
                        logging::reconcile_storage(&c, &reconcile_data_dir);
                    }
                });

            let model_paths = ModelPaths::from_data_dir(&data_dir);
            app.manage(TextEmbedderCache::new(
                model_paths.text_model.clone(),
                model_paths.tokenizer.clone(),
            ));

            if !model_paths.is_ready() {
                let dl_dir = data_dir.clone();
                let _ = std::thread::Builder::new()
                    .name("manuu-model-dl".to_string())
                    .spawn(move || {
                        if let Err(err) = models::ensure_models_downloaded(&dl_dir) {
                            eprintln!("[manuu] Model download failed: {err}");
                        } else {
                            eprintln!("[manuu] MobileCLIP2-S0 ONNX models ready.");
                        }
                    });
            }

            let capture_control = CaptureControl::new();
            app.manage(capture_control.clone());

            let voice_control = VoiceControl::new();
            app.manage(voice_control.clone());

            let tray_handle = setup_tray(app.handle(), capture_control.clone())?;

            capture::spawn_capture_worker(
                db_path.clone(),
                captures_dir,
                capture_control.clone(),
                move |_status, tooltip| {
                    let _ = tray_handle.set_tooltip(Some(tooltip));
                },
            );

            let indexer_control = indexer::spawn_indexer_worker(
                db_path.clone(),
                data_dir,
                capture_control.clone(),
            );
            app.manage(indexer_control);

            clipboard::spawn_clipboard_listener(db_path.clone());
            bookmarks::spawn_bookmark_watcher(db_path, bookmark_cache);

            let hotkeys = register_initial_hotkeys(
                app.handle(),
                voice_control,
                &launcher_pref,
                &voice_pref,
                &snipper_pref,
            );
            app.manage(HotkeyRegistry(Mutex::new(hotkeys)));

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            router::execute_query,
            router::confirm_action,
            router::cancel_pending_action,
            router::resolve_tier2_preview,
            router::open_file_hit,
            router::copy_clipboard_item,
            router::get_suggestions,
            router::search_memory,
            router::start_voice_input,
            router::unload_text_embedder,
            router::add_alias,
            router::open_dashboard,
            router::pick_folder,
            router::list_watched_folders,
            router::add_watched_folder,
            router::remove_watched_folder,
            router::toggle_watched_folder,
            router::rescan_watched_folder,
            router::list_workflows,
            router::save_workflow,
            router::delete_workflow,
            router::run_workflow_by_id,
            router::clear_clipboard_history,
            router::wipe_all_memory,
            router::get_index_stats,
            router::get_diagnostics,
            router::set_auto_throttle_enabled,
            router::set_simulated_fullscreen_throttle,
            router::run_worker_now,
            router::optimize_database,
            router::export_config_json,
            router::import_config_json,
            router::create_encrypted_backup,
            router::restore_encrypted_backup,
            router::evaluate_utility,
            router::get_hotkey_settings,
            router::update_hotkey,
            router::get_recent_logs,
            router::get_setup_status,
            router::get_llm_settings,
            router::save_llm_settings,
            router::check_local_llm,
            router::ask_memory,
            router::cancel_ask,
            router::generate_recap,
            router::save_markdown_file,
            router::list_snippets,
            router::save_snippet,
            router::delete_snippet,
            router::get_auto_paste_snippets,
            router::set_auto_paste_snippets,
            router::list_plugins,
            router::reload_plugins,
            router::set_plugin_trusted,
            router::open_plugins_folder,
            snipper::start_region_snipper,
            snipper::get_snipper_frame,
            snipper::cancel_snipper,
            snipper::complete_snipper_ocr,
            router::start_landrop_share,
            router::stop_landrop,
            router::list_workspaces,
            router::save_workspace_now,
            router::restore_workspace_by_id,
            router::rename_workspace,
            router::delete_workspace,
            router::open_bookmark_url,
            router::get_bookmark_count,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let RunEvent::Exit = event {
                app.state::<LanDropState>().stop();
            }
        });
}
