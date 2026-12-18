use crate::db::{
    self, AppAlias, DbState, IndexStats, MemorySearchHit, SearchScope, WatchedFolderInfo,
};
use crate::embeddings::TextEmbedderCache;
use crate::indexer::IndexerControl;
use crate::launcher::{self, LaunchOutcome};
use crate::models::ModelPaths;
use crate::voice::{self, VoiceControl};
use chrono::{Duration, Local, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, State};

static NEXT_ACTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub enum PendingAction {
    KillProcess { process_name: String },
    RunShell { command: String },
}

#[derive(Default)]
pub struct PendingActionsState(pub Mutex<HashMap<String, PendingAction>>);

#[derive(Debug, Serialize)]
pub struct ExecuteResult {
    pub status: String,
    pub matched: bool,
    pub action: String,
    pub trigger: Option<String>,
    pub target: Option<String>,
    pub message: String,
    pub action_id: Option<String>,
    pub summary: Option<String>,
    pub memory_hits: Vec<MemorySearchHit>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Tier2Preview {
    pub hit: MemorySearchHit,
    pub open_target: String,
    pub display_label: String,
    pub is_source_path: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tier2Intent {
    pub clean_query: String,
    pub since_iso: Option<String>,
    pub until_iso: Option<String>,
}

/// Strips optional leading "open " or "launch " (case-insensitive) for Tier 1 matching.
pub(crate) fn normalize_query(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    if lower.starts_with("open ") {
        trimmed[5..].trim().to_string()
    } else if lower.starts_with("launch ") {
        trimmed[7..].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parses optional `file:` or `screen:` prefix for scoped memory search.
pub(crate) fn parse_search_scope(raw: &str) -> (SearchScope, String) {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    if lower.starts_with("file:") {
        (SearchScope::FileOnly, trimmed[5..].trim().to_string())
    } else if lower.starts_with("screen:") {
        (SearchScope::ScreenOnly, trimmed[7..].trim().to_string())
    } else {
        (SearchScope::Unified, trimmed.to_string())
    }
}

/// Detects Tier 2 action-verb intents ("open", "reopen", "launch", "go to", "show")
/// and extracts optional time hints ("today", "yesterday", "last hour").
pub(crate) fn parse_tier2_intent(raw: &str) -> Option<Tier2Intent> {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();

    let rest = if lower.starts_with("open ") {
        trimmed[5..].trim()
    } else if lower.starts_with("reopen ") {
        trimmed[7..].trim()
    } else if lower.starts_with("launch ") {
        trimmed[7..].trim()
    } else if lower.starts_with("go to ") {
        trimmed[6..].trim()
    } else if lower.starts_with("show ") {
        trimmed[5..].trim()
    } else {
        return None;
    };

    if rest.is_empty() {
        return None;
    }

    let now_local = Local::now();
    let today_start_local = now_local
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| Local.from_local_datetime(&dt).single())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);

    let mut since_iso: Option<String> = None;
    let mut until_iso: Option<String> = None;
    let mut phrase = rest.to_string();

    let lower_phrase = phrase.to_lowercase();
    if lower_phrase.contains("last hour") || lower_phrase.contains("past hour") {
        since_iso = Some((Utc::now() - Duration::hours(1)).to_rfc3339());
        phrase = strip_case_insensitive_phrases(
            &phrase,
            &[
                "from the last hour",
                "from last hour",
                "in the last hour",
                "last hour",
                "past hour",
            ],
        );
    } else if lower_phrase.contains("yesterday") {
        let yesterday_start = today_start_local - Duration::days(1);
        since_iso = Some(yesterday_start.to_rfc3339());
        until_iso = Some(today_start_local.to_rfc3339());
        phrase = strip_case_insensitive_phrases(&phrase, &["from yesterday", "yesterday"]);
    } else if lower_phrase.contains("today") {
        since_iso = Some(today_start_local.to_rfc3339());
        phrase = strip_case_insensitive_phrases(&phrase, &["from today", "today"]);
    }

    let cleaned_tokens: Vec<&str> = phrase
        .split_whitespace()
        .filter(|w| {
            !matches!(
                w.to_lowercase().as_str(),
                "the" | "a" | "an" | "my" | "that" | "from"
            )
        })
        .collect();

    let clean_query = cleaned_tokens.join(" ");
    if clean_query.is_empty() {
        return None;
    }

    Some(Tier2Intent {
        clean_query,
        since_iso,
        until_iso,
    })
}

fn strip_case_insensitive_phrases(input: &str, phrases: &[&str]) -> String {
    let mut current = input.to_string();
    for p in phrases {
        let lower = current.to_lowercase();
        if let Some(idx) = lower.find(p) {
            let mut next = String::with_capacity(current.len());
            next.push_str(&current[..idx]);
            next.push_str(&current[idx + p.len()..]);
            current = next;
        }
    }
    current
}

fn format_source_display_label(target: &str, page_number: Option<i64>) -> String {
    let trimmed = target.trim();
    let lower = trimmed.to_lowercase();
    let base = if lower.starts_with("http://") || lower.starts_with("https://") {
        let without_scheme = trimmed
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(trimmed);
        let short: String = without_scheme.chars().take(42).collect();
        if without_scheme.chars().count() > 42 {
            format!("{short}...")
        } else {
            short
        }
    } else {
        let normalized = if lower.starts_with("file:///") {
            trimmed[8..].replace("%20", " ")
        } else {
            trimmed.to_string()
        };
        Path::new(&normalized)
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToString::to_string)
            .unwrap_or(normalized)
    };

    if let Some(page) = page_number.filter(|&p| p >= 1) {
        format!("{base} (p.{page})")
    } else {
        base
    }
}

fn find_alias_by_trigger(conn: &Connection, trigger: &str) -> Result<Option<AppAlias>, String> {
    conn.query_row(
        "SELECT id, trigger, launch_type, target, window_hint, use_count
         FROM app_aliases
         WHERE LOWER(trigger) = LOWER(?1)
         LIMIT 1",
        params![trigger],
        |row| {
            Ok(AppAlias {
                id: row.get(0)?,
                trigger: row.get(1)?,
                launch_type: row.get(2)?,
                target: row.get(3)?,
                window_hint: row.get(4)?,
                use_count: row.get(5)?,
            })
        },
    )
    .optional()
    .map_err(|e| format!("Failed to query app_aliases: {e}"))
}

fn query_suggestions(conn: &Connection, prefix: &str) -> Result<Vec<AppAlias>, String> {
    let clean = normalize_query(prefix);
    if clean.is_empty() {
        return Ok(Vec::new());
    }

    let prefix_pattern = format!("{clean}%");
    let contains_pattern = format!("%{clean}%");

    let mut stmt = conn
        .prepare(
            "SELECT id, trigger, launch_type, target, window_hint, use_count
             FROM app_aliases
             WHERE LOWER(trigger) LIKE LOWER(?1)
                OR LOWER(window_hint) LIKE LOWER(?2)
             ORDER BY
                CASE WHEN LOWER(trigger) = LOWER(?3) THEN 0
                     WHEN LOWER(trigger) LIKE LOWER(?1) THEN 1
                     ELSE 2 END,
                use_count DESC,
                trigger ASC
             LIMIT 6",
        )
        .map_err(|e| format!("Failed to prepare suggestions query: {e}"))?;

    let rows = stmt
        .query_map(params![prefix_pattern, contains_pattern, clean], |row| {
            Ok(AppAlias {
                id: row.get(0)?,
                trigger: row.get(1)?,
                launch_type: row.get(2)?,
                target: row.get(3)?,
                window_hint: row.get(4)?,
                use_count: row.get(5)?,
            })
        })
        .map_err(|e| format!("Failed to execute suggestions query: {e}"))?;

    let mut aliases = Vec::new();
    for item in rows {
        aliases.push(item.map_err(|e| format!("Failed to read alias row: {e}"))?);
    }

    Ok(aliases)
}

fn insert_alias(
    conn: &Connection,
    trigger: String,
    launch_type: String,
    target: String,
    window_hint: String,
) -> Result<AppAlias, String> {
    let trigger = trigger.trim().to_lowercase();
    let launch_type = launch_type.trim().to_lowercase();
    let target = target.trim().to_string();
    let window_hint = window_hint.trim().to_string();

    if trigger.is_empty() {
        return Err("Trigger cannot be empty".to_string());
    }
    if target.is_empty() {
        return Err("Target cannot be empty".to_string());
    }
    if !matches!(launch_type.as_str(), "web_app" | "exe" | "url" | "shell") {
        return Err("launch_type must be one of: web_app, exe, url, shell".to_string());
    }

    conn.execute(
        "INSERT INTO app_aliases (trigger, launch_type, target, window_hint)
         VALUES (?1, ?2, ?3, ?4)",
        params![trigger, launch_type, target, window_hint],
    )
    .map_err(|e| format!("Failed to add alias '{trigger}': {e}"))?;

    let id = conn.last_insert_rowid();
    Ok(AppAlias {
        id,
        trigger,
        launch_type,
        target,
        window_hint,
        use_count: 0,
    })
}

fn queue_guarded_action(
    pending: &PendingActionsState,
    action: PendingAction,
    summary: String,
) -> Result<ExecuteResult, String> {
    let id_num = NEXT_ACTION_ID.fetch_add(1, Ordering::Relaxed);
    let action_id = format!("act-{id_num}");
    {
        let mut guard = pending
            .0
            .lock()
            .map_err(|_| "Pending action lock poisoned".to_string())?;
        guard.insert(action_id.clone(), action);
    }

    Ok(ExecuteResult {
        status: "confirm_required".to_string(),
        matched: true,
        action: "confirm_required".to_string(),
        trigger: None,
        target: None,
        message: format!("Confirmation required: {summary}"),
        action_id: Some(action_id),
        summary: Some(summary),
        memory_hits: Vec::new(),
    })
}

fn resolve_tier2_hit(
    conn: &Connection,
    text_cache: &TextEmbedderCache,
    intent: &Tier2Intent,
) -> Result<Option<Tier2Preview>, String> {
    let (scope, scoped_query) = parse_search_scope(&intent.clean_query);
    if scoped_query.is_empty() {
        return Ok(None);
    }

    let query_vec = text_cache.try_embed(&scoped_query);
    let hits = db::search_unified_hybrid(
        conn,
        &scoped_query,
        query_vec.as_deref(),
        5,
        scope,
        intent.since_iso.as_deref(),
        intent.until_iso.as_deref(),
        true,
    )?;

    let Some(best) = hits.into_iter().next() else {
        return Ok(None);
    };

    let target_opt = best
        .file_path
        .as_deref()
        .or(best.source_path.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let (open_target, display_label, is_source_path) = if let Some(target) = target_opt {
        let label = format_source_display_label(&target, best.page_number);
        (target, label, true)
    } else {
        (best.app_name.clone(), best.app_name.clone(), false)
    };

    Ok(Some(Tier2Preview {
        hit: best,
        open_target,
        display_label,
        is_source_path,
    }))
}

/// Complete 3-tier waterfall router + safety confirmation guardrail:
/// Guarded commands -> Tier 1 Fast Action -> Tier 2 Action + Memory Bridge -> Tier 3 Unified Search.
#[tauri::command]
pub fn execute_query(
    input: String,
    app: AppHandle,
    db: State<'_, DbState>,
    text_cache: State<'_, TextEmbedderCache>,
    pending: State<'_, PendingActionsState>,
) -> Result<ExecuteResult, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(ExecuteResult {
            status: "noop".to_string(),
            matched: false,
            action: "noop".to_string(),
            trigger: None,
            target: None,
            message: "Empty query".to_string(),
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

    if trimmed.eq_ignore_ascii_case("dashboard") || trimmed.eq_ignore_ascii_case("open dashboard") {
        open_dashboard(app);
        return Ok(ExecuteResult {
            status: "executed".to_string(),
            matched: true,
            action: "open_dashboard".to_string(),
            trigger: Some("dashboard".to_string()),
            target: None,
            message: "Opened Manuu Dashboard".to_string(),
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

    // Direct guarded system commands: `kill <process>` or `shell <cmd>` / `> <cmd>`.
    let lower = trimmed.to_lowercase();
    if let Some(proc_name) = lower
        .strip_prefix("kill ")
        .map(|_| trimmed[5..].trim())
        .filter(|s| !s.is_empty())
    {
        return queue_guarded_action(
            &pending,
            PendingAction::KillProcess {
                process_name: proc_name.to_string(),
            },
            format!("kill {proc_name}"),
        );
    }

    if let Some(shell_cmd) = lower
        .strip_prefix("shell ")
        .map(|_| trimmed[6..].trim())
        .or_else(|| trimmed.strip_prefix('>').map(str::trim))
        .filter(|s| !s.is_empty())
    {
        return queue_guarded_action(
            &pending,
            PendingAction::RunShell {
                command: shell_cmd.to_string(),
            },
            shell_cmd.to_string(),
        );
    }

    // Tier 1: exact alias fast path (<15 ms, zero FTS/vector/ONNX overhead).
    let clean = normalize_query(trimmed);
    let alias_opt = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        find_alias_by_trigger(&conn, &clean)?
    };

    if let Some(alias) = alias_opt {
        if alias.launch_type == "shell" {
            return queue_guarded_action(
                &pending,
                PendingAction::RunShell {
                    command: alias.target.clone(),
                },
                format!("{} ({})", alias.trigger, alias.target),
            );
        }

        let outcome = launcher::launch_or_focus(&alias)?;

        {
            let conn = db
                .0
                .lock()
                .map_err(|_| "Database lock poisoned".to_string())?;
            conn.execute(
                "UPDATE app_aliases SET use_count = use_count + 1 WHERE id = ?1",
                params![alias.id],
            )
            .map_err(|e| format!("Failed to update use_count: {e}"))?;
        }

        let action = match outcome {
            LaunchOutcome::FocusedExisting => "focused",
            LaunchOutcome::LaunchedNew => "launched",
        };

        return Ok(ExecuteResult {
            status: "executed".to_string(),
            matched: true,
            action: action.to_string(),
            trigger: Some(alias.trigger.clone()),
            target: Some(alias.target.clone()),
            message: format!("{action} '{}'", alias.trigger),
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

    // Tier 2: Action + Memory Bridge (`open/reopen/launch/go to/show <descriptive phrase>`).
    if let Some(intent) = parse_tier2_intent(trimmed) {
        let resolved = {
            let conn = db
                .0
                .lock()
                .map_err(|_| "Database lock poisoned".to_string())?;
            resolve_tier2_hit(&conn, &text_cache, &intent)?
        };

        if let Some(preview) = resolved {
            if preview.is_source_path {
                launcher::open_file_or_pdf_page(&preview.open_target, preview.hit.page_number)?;
            } else {
                launcher::focus_or_launch_app(&preview.hit.app_name, &preview.hit.window_title)?;
            }

            return Ok(ExecuteResult {
                status: "executed".to_string(),
                matched: true,
                action: "tier2_open".to_string(),
                trigger: None,
                target: Some(preview.open_target),
                message: format!("Opened {}", preview.display_label),
                action_id: None,
                summary: None,
                memory_hits: Vec::new(),
            });
        }
    }

    // Tier 3: Unified RRF Hybrid Memory Search (Screens + Local Files).
    let (scope, clean_query) = parse_search_scope(trimmed);
    let query_vec = if clean_query.is_empty() {
        None
    } else {
        text_cache.try_embed(&clean_query)
    };
    let hits = if clean_query.is_empty() {
        Vec::new()
    } else {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::search_unified_hybrid(
            &conn,
            &clean_query,
            query_vec.as_deref(),
            10,
            scope,
            None,
            None,
            false,
        )?
    };

    if !hits.is_empty() {
        let count = hits.len();
        return Ok(ExecuteResult {
            status: "memory_results".to_string(),
            matched: true,
            action: "memory_search".to_string(),
            trigger: None,
            target: None,
            message: format!("Found {count} memory matches"),
            action_id: None,
            summary: None,
            memory_hits: hits,
        });
    }

    Ok(ExecuteResult {
        status: "unmatched".to_string(),
        matched: false,
        action: "unmatched".to_string(),
        trigger: None,
        target: None,
        message: format!("No alias or memory match for '{clean}'"),
        action_id: None,
        summary: None,
        memory_hits: Vec::new(),
    })
}

/// Executes a previously queued guarded action after explicit user `Enter` confirmation.
#[tauri::command]
pub fn confirm_action(
    action_id: String,
    pending: State<'_, PendingActionsState>,
) -> Result<ExecuteResult, String> {
    let action = {
        let mut guard = pending
            .0
            .lock()
            .map_err(|_| "Pending action lock poisoned".to_string())?;
        guard.remove(&action_id)
    }
    .ok_or_else(|| format!("Pending action '{action_id}' expired or was cancelled"))?;

    let msg = match action {
        PendingAction::KillProcess { process_name } => launcher::kill_process(&process_name)?,
        PendingAction::RunShell { command } => launcher::run_shell(&command)?,
    };

    Ok(ExecuteResult {
        status: "executed".to_string(),
        matched: true,
        action: "confirmed".to_string(),
        trigger: None,
        target: None,
        message: msg,
        action_id: None,
        summary: None,
        memory_hits: Vec::new(),
    })
}

/// Clears pending guarded actions on Escape or window blur.
#[tauri::command]
pub fn cancel_pending_action(
    action_id: Option<String>,
    pending: State<'_, PendingActionsState>,
) {
    if let Ok(mut guard) = pending.0.lock() {
        if let Some(id) = action_id {
            guard.remove(&id);
        } else {
            guard.clear();
        }
    }
}

/// Live Tier 2 preview for "open <description>" queries so the UI can show the resolved Open Source pill.
#[tauri::command]
pub fn resolve_tier2_preview(
    input: String,
    db: State<'_, DbState>,
    text_cache: State<'_, TextEmbedderCache>,
) -> Result<Option<Tier2Preview>, String> {
    let Some(intent) = parse_tier2_intent(&input) else {
        return Ok(None);
    };

    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    resolve_tier2_hit(&conn, &text_cache, &intent)
}

/// Opens a file hit (or PDF at `#page=N`) directly from the command bar UI.
#[tauri::command]
pub fn open_file_hit(file_path: String, page_number: Option<i64>) -> Result<(), String> {
    launcher::open_file_or_pdf_page(&file_path, page_number).map(|_| ())
}

/// Returns matching aliases ordered by `use_count DESC` for instant autocomplete.
#[tauri::command]
pub fn get_suggestions(prefix: String, db: State<'_, DbState>) -> Result<Vec<AppAlias>, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    query_suggestions(&conn, &prefix)
}

/// Unified Tier 3 RRF hybrid search across screen captures and local indexed files.
/// Supports `file:` and `screen:` prefixes.
#[tauri::command]
pub fn search_memory(
    query: String,
    limit: usize,
    db: State<'_, DbState>,
    text_cache: State<'_, TextEmbedderCache>,
) -> Result<Vec<MemorySearchHit>, String> {
    let (scope, clean_query) = parse_search_scope(&query);
    if clean_query.is_empty() {
        return Ok(Vec::new());
    }

    let query_vec = text_cache.try_embed(&clean_query);
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::search_unified_hybrid(
        &conn,
        &clean_query,
        query_vec.as_deref(),
        limit,
        scope,
        None,
        None,
        false,
    )
}

/// Triggers a one-shot push-to-talk Windows Speech Recognition session from the UI mic button.
#[tauri::command]
pub fn start_voice_input(app: AppHandle, voice: State<'_, VoiceControl>) {
    voice::trigger_push_to_talk(app, voice.inner().clone());
}

/// Releases the cached text ONNX session when the command bar hides to keep idle RAM flat.
#[tauri::command]
pub fn unload_text_embedder(text_cache: State<'_, TextEmbedderCache>) {
    text_cache.unload();
}

/// Adds a new shortcut alias into `app_aliases`.
#[tauri::command]
pub fn add_alias(
    trigger: String,
    launch_type: String,
    target: String,
    window_hint: String,
    db: State<'_, DbState>,
) -> Result<AppAlias, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    insert_alias(&conn, trigger, launch_type, target, window_hint)
}

// =============================================================================
// Dashboard & Watched Folders Commands
// =============================================================================

#[tauri::command]
pub fn open_dashboard(app: AppHandle) {
    if let Some(window) = app.get_webview_window("dashboard") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[tauri::command]
pub fn pick_folder() -> Option<String> {
    launcher::pick_folder_dialog()
}

#[tauri::command]
pub fn list_watched_folders(db: State<'_, DbState>) -> Result<Vec<WatchedFolderInfo>, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::list_watched_folders(&conn)
}

#[tauri::command]
pub fn add_watched_folder(
    folder_path: String,
    db: State<'_, DbState>,
    indexer: State<'_, IndexerControl>,
) -> Result<WatchedFolderInfo, String> {
    let info = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::add_watched_folder(&conn, &folder_path)?
    };
    indexer.reload_watches();
    Ok(info)
}

#[tauri::command]
pub fn remove_watched_folder(
    id: i64,
    db: State<'_, DbState>,
    indexer: State<'_, IndexerControl>,
) -> Result<(), String> {
    {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::remove_watched_folder(&conn, id)?;
    }
    indexer.reload_watches();
    Ok(())
}

#[tauri::command]
pub fn toggle_watched_folder(
    id: i64,
    enabled: bool,
    db: State<'_, DbState>,
    indexer: State<'_, IndexerControl>,
) -> Result<(), String> {
    {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::set_watched_folder_enabled(&conn, id, enabled)?;
    }
    indexer.reload_watches();
    Ok(())
}

#[tauri::command]
pub fn rescan_watched_folder(folder_path: Option<String>, indexer: State<'_, IndexerControl>) {
    match folder_path {
        Some(path) if !path.trim().is_empty() => indexer.rescan_folder(path),
        _ => indexer.rescan_all(),
    }
}

#[tauri::command]
pub fn get_index_stats(db: State<'_, DbState>, app: AppHandle) -> Result<IndexStats, String> {
    let models_ready = app
        .path()
        .app_local_data_dir()
        .map(|d| ModelPaths::from_data_dir(&d).is_ready())
        .unwrap_or(false);
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::get_index_stats(&conn, models_ready)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_db;

    #[test]
    fn normalize_strips_open_and_launch_prefixes() {
        assert_eq!(normalize_query("  open whatsapp  "), "whatsapp");
        assert_eq!(normalize_query("LAUNCH yt"), "yt");
        assert_eq!(normalize_query("gmail"), "gmail");
        assert_eq!(normalize_query("   "), "");
    }

    #[test]
    fn parse_search_scope_handles_file_and_screen_prefixes() {
        assert_eq!(
            parse_search_scope("file: roadmap pdf"),
            (SearchScope::FileOnly, "roadmap pdf".to_string())
        );
        assert_eq!(
            parse_search_scope("SCREEN:invoice"),
            (SearchScope::ScreenOnly, "invoice".to_string())
        );
        assert_eq!(
            parse_search_scope("architecture diagram"),
            (SearchScope::Unified, "architecture diagram".to_string())
        );
    }

    #[test]
    fn parse_tier2_intent_extracts_verb_and_time_hints() {
        let intent = parse_tier2_intent("open the architecture diagram pdf from today")
            .expect("should parse tier 2 intent");
        assert_eq!(intent.clean_query, "architecture diagram pdf");
        assert!(intent.since_iso.is_some());
        assert!(intent.until_iso.is_none());

        let yday = parse_tier2_intent("reopen my budget sheet yesterday")
            .expect("should parse yesterday");
        assert_eq!(yday.clean_query, "budget sheet");
        assert!(yday.since_iso.is_some());
        assert!(yday.until_iso.is_some());

        assert!(parse_tier2_intent("architecture diagram").is_none());
    }

    #[test]
    fn suggestions_and_add_alias_work_with_use_count_ordering() {
        let temp_dir = std::env::temp_dir().join(format!("manuu_router_test_{}", std::process::id()));
        let db_path = temp_dir.join("memory.db");
        let _ = std::fs::remove_dir_all(&temp_dir);

        let conn = init_db(&db_path).expect("init_db");

        let added = insert_alias(
            &conn,
            "notion".to_string(),
            "web_app".to_string(),
            "https://www.notion.so".to_string(),
            "Notion".to_string(),
        )
        .expect("insert notion");
        assert_eq!(added.trigger, "notion");

        conn.execute("UPDATE app_aliases SET use_count = 5 WHERE trigger = 'wa'", [])
            .expect("bump wa count");

        let suggestions = query_suggestions(&conn, "open w").expect("suggestions");
        assert!(!suggestions.is_empty());
        assert_eq!(suggestions[0].trigger, "wa");

        let found = find_alias_by_trigger(&conn, "whatsapp").expect("find whatsapp");
        assert!(found.is_some());

        drop(conn);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
