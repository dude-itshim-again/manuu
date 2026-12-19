pub mod backup;
pub mod capture;
pub mod clipboard;
pub mod db;
pub mod diagnostics;
pub mod embeddings;
pub mod indexer;
pub mod launcher;
pub mod models;
pub mod ocr;
pub mod router;
pub mod sysctrl;
pub mod throttle;
pub mod voice;

use capture::CaptureControl;
use db::DbState;
use embeddings::TextEmbedderCache;
use models::ModelPaths;
use router::PendingActionsState;
use std::sync::Mutex;
use sysctrl::LastActiveWindow;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use voice::VoiceControl;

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
            "quit" => app.exit(0),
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

fn register_global_hotkeys(app: &AppHandle, voice_control: VoiceControl) {
    let command_shortcut = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space);

    if let Err(err) =
        app.global_shortcut()
            .on_shortcut(command_shortcut, |app, _shortcut, event| {
                if event.state == ShortcutState::Pressed {
                    toggle_command_bar(app);
                }
            })
    {
        eprintln!(
            "[manuu] Warning: Failed to register global hotkey Ctrl+Shift+Space (it may already be in use): {err}"
        );
    }

    let voice_shortcut = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyV);
    if let Err(err) =
        app.global_shortcut()
            .on_shortcut(voice_shortcut, move |app, _shortcut, event| {
                if event.state == ShortcutState::Pressed {
                    show_command_bar(app);
                    voice::trigger_push_to_talk(app.clone(), voice_control.clone());
                }
            })
    {
        eprintln!(
            "[manuu] Warning: Failed to register voice hotkey Ctrl+Shift+V (it may already be in use): {err}"
        );
    }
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
            let db_path = data_dir.join("memory.db");
            let captures_dir = data_dir.join("captures");

            let conn = db::init_db(&db_path)?;
            if let Ok(pruned) = db::prune_captures_older_than_days(&conn, 30) {
                if pruned > 0 {
                    eprintln!("[manuu] Pruned {pruned} captures older than 30 days.");
                }
            }
            let _ = db::prune_clipboard_history(&conn, 7, 500);

            app.manage(DbState(Mutex::new(conn)));
            app.manage(PendingActionsState::default());
            app.manage(LastActiveWindow::default());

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

            clipboard::spawn_clipboard_listener(db_path);

            register_global_hotkeys(app.handle(), voice_control);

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
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
