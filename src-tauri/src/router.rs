use crate::backup::{self, BackupSummary, ConfigSyncSummary};
use crate::bookmarks::{self, BookmarkCache};
use crate::capture::{self, CaptureControl};
use crate::clipboard;
use crate::db::{
    self, AppAlias, DbState, IndexStats, MemorySearchHit, SearchScope, SnippetRecord,
    WatchedFolderInfo, Workflow, WorkspaceRecord,
};
use crate::diagnostics::{self, DiagnosticsReport, OptimizeResult};
use crate::embeddings::TextEmbedderCache;
use crate::indexer::IndexerControl;
use crate::landrop::{self, DropPayload, LanDropSessionDto, LanDropState};
use crate::launcher::{self, LaunchOutcome};
use crate::models::ModelPaths;
use crate::plugins::{self, DiscoveredPlugin, PluginExecResult, PluginRegistry};
use crate::rag::{self, LlmHealthResult, LlmSettingsDto, RagControl};
use crate::snippets;
use crate::snipper;
use crate::sysctrl::{self, LastActiveWindow};
use crate::throttle;
use crate::utils_cmd::{self, UtilityResult};
use crate::voice::{self, VoiceControl};
use crate::workspaces::{self, RestoreWorkspaceSummary, SavedWindow};
use chrono::{Duration, Local, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Manager, State};

static NEXT_ACTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStep {
    #[serde(rename = "type")]
    pub step_type: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub value: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum PendingAction {
    KillProcess {
        process_name: String,
    },
    RunShell {
        command: String,
    },
    SystemPower {
        action: String,
        value: Option<i64>,
    },
    RunWorkflow {
        workflow_id: i64,
        trigger: String,
        steps: Vec<WorkflowStep>,
    },
    RunPlugin {
        plugin: DiscoveredPlugin,
        query: String,
    },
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
pub struct SuggestionItem {
    pub id: i64,
    pub kind: String, // "action" | "workflow" | "alias"
    pub trigger: String,
    pub launch_type: String,
    pub target: String,
    pub window_hint: String,
    pub use_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Tier2Preview {
    pub hit: MemorySearchHit,
    pub open_target: String,
    pub display_label: String,
    pub is_source_path: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Tier2Intent {
    pub clean_query: String,
    pub since_iso: Option<String>,
    pub until_iso: Option<String>,
}

/// Strips optional leading "open " or "launch " (case-insensitive) for Tier 1 matching.
pub fn normalize_query(raw: &str) -> String {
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

/// Parses optional `file:`, `screen:`, `clip:`, `snip:`, or `bm:` prefix for scoped search.
pub fn parse_search_scope(raw: &str) -> (SearchScope, String) {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    if lower.starts_with("file:") {
        (SearchScope::FileOnly, trimmed[5..].trim().to_string())
    } else if lower.starts_with("screen:") {
        (SearchScope::ScreenOnly, trimmed[7..].trim().to_string())
    } else if lower.starts_with("clip:") {
        (SearchScope::ClipboardOnly, trimmed[5..].trim().to_string())
    } else if lower.starts_with("snip:") {
        (SearchScope::SnippetOnly, trimmed[5..].trim().to_string())
    } else if lower.starts_with("bm:") {
        (SearchScope::BookmarkOnly, trimmed[3..].trim().to_string())
    } else {
        (SearchScope::Unified, trimmed.to_string())
    }
}

/// Parses built-in Tier 1 native system commands.
pub fn parse_system_command(raw: &str) -> Option<(String, Option<i64>, String)> {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();

    match lower.as_str() {
        "mute" => return Some(("mute".into(), None, "Mute Audio".into())),
        "unmute" => return Some(("unmute".into(), None, "Unmute Audio".into())),
        "play" => return Some(("play".into(), None, "Play / Pause Media".into())),
        "pause" => return Some(("pause".into(), None, "Pause / Play Media".into())),
        "next" | "next track" => return Some(("next_track".into(), None, "Next Track".into())),
        "prev" | "prev track" | "previous track" => {
            return Some(("prev_track".into(), None, "Previous Track".into()))
        }
        "snap left" => return Some(("snap_left".into(), None, "Snap Window Left".into())),
        "snap right" => return Some(("snap_right".into(), None, "Snap Window Right".into())),
        "maximize" => return Some(("maximize".into(), None, "Maximize Window".into())),
        "minimize" => return Some(("minimize".into(), None, "Minimize Window".into())),
        "lock" | "lock screen" => return Some(("lock".into(), None, "Lock Workstation".into())),
        "sleep" => return Some(("sleep".into(), None, "Sleep Computer".into())),
        "restart" => return Some(("restart".into(), None, "Restart Windows".into())),
        "shutdown" | "shut down" => {
            return Some(("shutdown".into(), None, "Shut Down Windows".into()))
        }
        _ => {}
    }

    if let Some(rest) = lower
        .strip_prefix("vol ")
        .or_else(|| lower.strip_prefix("volume "))
    {
        if let Ok(pct) = rest.trim().trim_end_matches('%').parse::<i64>() {
            let clamped = pct.clamp(0, 100);
            return Some(("volume".into(), Some(clamped), format!("Set Volume to {clamped}%")));
        }
    }

    None
}

fn suggest_builtin_actions(prefix: &str) -> Vec<SuggestionItem> {
    let trimmed = prefix.trim();
    let lower = trimmed.to_lowercase();
    if lower.is_empty() {
        return Vec::new();
    }

    if let Some((action, value, label)) = parse_system_command(trimmed) {
        let launch_type = if sysctrl::is_guarded_sys_action(&action) {
            "guarded"
        } else {
            "system"
        };
        return vec![SuggestionItem {
            id: -1,
            kind: "action".to_string(),
            trigger: trimmed.to_string(),
            launch_type: launch_type.to_string(),
            target: value.map(|v| v.to_string()).unwrap_or_else(|| action.clone()),
            window_hint: label,
            use_count: 999,
        }];
    }

    let catalog = [
        ("mute", "Mute Audio", "system"),
        ("unmute", "Unmute Audio", "system"),
        ("vol 50", "Set Volume (0-100)", "system"),
        ("play", "Play / Pause Media", "system"),
        ("pause", "Pause / Play Media", "system"),
        ("next track", "Next Media Track", "system"),
        ("prev track", "Previous Media Track", "system"),
        ("snap left", "Snap Active Window Left", "system"),
        ("snap right", "Snap Active Window Right", "system"),
        ("maximize", "Maximize Active Window", "system"),
        ("minimize", "Minimize Active Window", "system"),
        ("lock", "Lock Workstation", "system"),
        ("sleep", "Sleep Computer (Confirm)", "guarded"),
        ("restart", "Restart Windows (Confirm)", "guarded"),
        ("shutdown", "Shut Down Windows (Confirm)", "guarded"),
        ("ocr", "Region Screen OCR Snipper", "system"),
        ("snip screen", "Region Screen OCR Snipper", "system"),
        ("drop", "Zero-App LAN Phone Drop (QR)", "system"),
        ("ws save", "Save Window Workspace", "system"),
        ("dashboard", "Open Manuu Dashboard", "system"),
    ];

    let mut out = Vec::new();
    for (idx, (trig, hint, kind_label)) in catalog.iter().enumerate() {
        if trig.starts_with(&lower) {
            out.push(SuggestionItem {
                id: -100 - idx as i64,
                kind: "action".to_string(),
                trigger: (*trig).to_string(),
                launch_type: (*kind_label).to_string(),
                target: (*trig).to_string(),
                window_hint: (*hint).to_string(),
                use_count: 500,
            });
        }
    }
    out.truncate(4);
    out
}

/// Detects Tier 2 action-verb intents ("open", "reopen", "launch", "go to", "show")
/// and extracts optional time hints ("today", "yesterday", "last hour").
pub fn parse_tier2_intent(raw: &str) -> Option<Tier2Intent> {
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

pub fn find_alias_by_trigger(conn: &Connection, trigger: &str) -> Result<Option<AppAlias>, String> {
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

fn query_alias_suggestions(conn: &Connection, prefix: &str) -> Result<Vec<AppAlias>, String> {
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

pub fn is_workflow_step_guarded(step: &WorkflowStep) -> bool {
    match step.step_type.as_str() {
        "shell" | "kill" => true,
        "sys" => sysctrl::is_guarded_sys_action(step.action.as_deref().unwrap_or("")),
        _ => false,
    }
}

fn execute_workflow_steps(steps: Vec<WorkflowStep>, last_hwnd: Option<isize>) -> Result<String, String> {
    let count = steps.len();
    for step in steps {
        match step.step_type.as_str() {
            "web_app" | "exe" | "url" => {
                let target = step.target.unwrap_or_default();
                if !target.trim().is_empty() {
                    let alias = AppAlias {
                        id: 0,
                        trigger: target.clone(),
                        launch_type: step.step_type.clone(),
                        target,
                        window_hint: step.hint.unwrap_or_default(),
                        use_count: 0,
                    };
                    let _ = launcher::launch_or_focus(&alias);
                }
            }
            "open" => {
                if let Some(target) = step.target {
                    let _ = launcher::open_file_or_pdf_page(&target, None);
                }
            }
            "sys" => {
                if let Some(action) = step.action.as_deref() {
                    let _ = sysctrl::execute_system_command(action, step.value, last_hwnd);
                }
            }
            "kill" => {
                if let Some(target) = step.target.as_deref() {
                    let _ = launcher::kill_process(target);
                }
            }
            "shell" => {
                if let Some(target) = step.target.as_deref() {
                    let _ = launcher::run_shell(target);
                }
            }
            _ => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
    Ok(format!("Executed {count} workflow step(s)"))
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

pub fn resolve_tier2_hit(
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

/// Detects Tier 4 local RAG question triggers (`? <question>` or `ask: <question>`).
pub fn parse_ask_query(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    if let Some(rest) = trimmed.strip_prefix('?') {
        let q = rest.trim();
        if !q.is_empty() {
            return Some(q.to_string());
        }
    } else if lower.starts_with("ask:") {
        let q = trimmed[4..].trim();
        if !q.is_empty() {
            return Some(q.to_string());
        }
    }
    None
}

/// Complete 4-tier waterfall router + safety confirmation guardrail:
/// Tier 0 Utilities -> Tier 4 Ask Memory -> Guarded commands -> Tier 1 Fast Actions -> Tier 2 Action + Memory -> Tier 3 Unified Search.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn execute_query(
    input: String,
    app: AppHandle,
    db: State<'_, DbState>,
    text_cache: State<'_, TextEmbedderCache>,
    pending: State<'_, PendingActionsState>,
    last_active: State<'_, LastActiveWindow>,
    plugin_registry: State<'_, PluginRegistry>,
    landrop_state: State<'_, LanDropState>,
    bookmark_cache: State<'_, Arc<BookmarkCache>>,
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

    if trimmed.eq_ignore_ascii_case("ocr")
        || trimmed.eq_ignore_ascii_case("snip screen")
        || trimmed.eq_ignore_ascii_case("snipper")
    {
        snipper::open_region_snipper(&app)?;
        return Ok(ExecuteResult {
            status: "executed".to_string(),
            matched: true,
            action: "snipper".to_string(),
            trigger: Some("ocr".to_string()),
            target: None,
            message: "Opened Region OCR Snipper".to_string(),
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

    // Exact `!trigger` smart snippet expansion & optional auto-paste.
    if let Some(snip_trig) = trimmed.strip_prefix('!') {
        let trig_clean = snip_trig.trim();
        if !trig_clean.is_empty() {
            let conn = db
                .0
                .lock()
                .map_err(|_| "Database lock poisoned".to_string())?;
            if let Some(snippet) = db::find_snippet_by_trigger(&conn, trig_clean)? {
                let (expanded, auto_pasted) =
                    snippets::execute_snippet(&conn, &snippet, last_active.get())?;
                return Ok(ExecuteResult {
                    status: "executed".to_string(),
                    matched: true,
                    action: "snippet".to_string(),
                    trigger: Some(format!("!{}", snippet.trigger)),
                    target: Some(expanded),
                    message: if auto_pasted {
                        format!("Pasted snippet '!{}'", snippet.trigger)
                    } else {
                        format!("Copied snippet '!{}'", snippet.trigger)
                    },
                    action_id: None,
                    summary: None,
                    memory_hits: Vec::new(),
                });
            }
        }
    }

    // Stage 12: Zero-App LAN Phone Drop (`drop`, `drop <file-query>`, `send`, `send <file-query>`).
    let lower_cmd = trimmed.to_lowercase();
    if lower_cmd == "drop"
        || lower_cmd == "send"
        || lower_cmd.starts_with("drop ")
        || lower_cmd.starts_with("send ")
    {
        let arg = if lower_cmd.starts_with("drop ") || lower_cmd.starts_with("send ") {
            trimmed[5..].trim()
        } else {
            ""
        };
        let payload = resolve_landrop_payload(arg, &db)?;
        let session = landrop::start_landrop(payload, app.clone(), &landrop_state)?;
        let json = serde_json::to_string(&session)
            .map_err(|e| format!("Failed to serialize LAN drop session: {e}"))?;
        return Ok(ExecuteResult {
            status: "executed".to_string(),
            matched: true,
            action: "landrop".to_string(),
            trigger: Some("drop".to_string()),
            target: Some(json),
            message: session.url,
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

    // Stage 12: Window Workspaces (`ws save <name>`, `ws <name>`, `restore <name>`).
    if let Some(ws_name) = lower_cmd
        .strip_prefix("ws save ")
        .map(|_| trimmed[8..].trim())
        .filter(|s| !s.is_empty())
    {
        let windows = workspaces::capture_current_workspace();
        let layout_json = serde_json::to_string(&windows)
            .map_err(|e| format!("Failed to serialize workspace layout: {e}"))?;
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        let saved = db::upsert_workspace(&conn, ws_name, &layout_json)?;
        return Ok(ExecuteResult {
            status: "executed".to_string(),
            matched: true,
            action: "workspace_saved".to_string(),
            trigger: Some(saved.name.clone()),
            target: Some(windows.len().to_string()),
            message: format!("Saved workspace '{}' ({} window(s))", saved.name, windows.len()),
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

    if let Some(ws_name) = lower_cmd
        .strip_prefix("ws ")
        .map(|_| trimmed[3..].trim())
        .or_else(|| lower_cmd.strip_prefix("restore ").map(|_| trimmed[8..].trim()))
        .filter(|s| !s.is_empty())
    {
        let found_ws = {
            let conn = db
                .0
                .lock()
                .map_err(|_| "Database lock poisoned".to_string())?;
            db::find_workspace_by_name(&conn, ws_name)?
        };
        if let Some(ws) = found_ws {
            let windows: Vec<SavedWindow> = serde_json::from_str(&ws.layout_json)
                .map_err(|e| format!("Corrupted workspace layout JSON: {e}"))?;
            let summary = workspaces::restore_workspace(&windows)?;
            return Ok(ExecuteResult {
                status: "executed".to_string(),
                matched: true,
                action: "workspace_restored".to_string(),
                trigger: Some(ws.name.clone()),
                target: None,
                message: format!(
                    "Restored '{}' ({}/{} windows, {} launched)",
                    ws.name, summary.restored, summary.total, summary.launched
                ),
                action_id: None,
                summary: None,
                memory_hits: Vec::new(),
            });
        }
    }

    // Stage 12: Direct `bm: <query>` instant bookmark launch on Enter.
    if lower_cmd.starts_with("bm:") {
        let bm_q = trimmed[3..].trim();
        let top_bm = bookmarks::match_bookmarks_in_memory(&bookmark_cache, bm_q, 1);
        if let Some(bm) = top_bm.into_iter().next() {
            launcher::open_path_or_url(&bm.url)?;
            return Ok(ExecuteResult {
                status: "executed".to_string(),
                matched: true,
                action: "bookmark".to_string(),
                trigger: Some(bm.title),
                target: Some(bm.url.clone()),
                message: format!("Opened bookmark '{}'", bm.url),
                action_id: None,
                summary: None,
                memory_hits: Vec::new(),
            });
        }
    }

    // Tier 0: Instant inline utilities (< 1 ms, zero DB/FTS/ONNX overhead).
    if let Some(util) = utils_cmd::evaluate_inline_utility(trimmed) {
        clipboard::set_clipboard_text(&util.answer)?;
        return Ok(ExecuteResult {
            status: "executed".to_string(),
            matched: true,
            action: "utility".to_string(),
            trigger: Some(util.kind_label),
            target: Some(util.answer.clone()),
            message: format!("Copied '{}'", util.answer),
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

    // Tier 4: `? <question>` or `ask: <question>` local RAG Q&A trigger.
    if let Some(question) = parse_ask_query(trimmed) {
        return Ok(ExecuteResult {
            status: "ask_memory".to_string(),
            matched: true,
            action: "ask_memory".to_string(),
            trigger: Some("ask".to_string()),
            target: Some(question),
            message: "Asking local memory...".to_string(),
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

    // Tier 1 built-in native system controls (<15 ms, zero DB/FTS/ONNX overhead).
    if let Some((sys_action, value, label)) = parse_system_command(trimmed) {
        if sysctrl::is_guarded_sys_action(&sys_action) {
            return queue_guarded_action(
                &pending,
                PendingAction::SystemPower {
                    action: sys_action,
                    value,
                },
                label,
            );
        }

        let msg = sysctrl::execute_system_command(&sys_action, value, last_active.get())?;
        return Ok(ExecuteResult {
            status: "executed".to_string(),
            matched: true,
            action: "system".to_string(),
            trigger: Some(trimmed.to_lowercase()),
            target: None,
            message: msg,
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

    // Tier 1: workflow & alias fast path (<15 ms, zero FTS/vector/ONNX overhead).
    let clean = normalize_query(trimmed);
    let (workflow_opt, alias_opt) = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        let wf = db::find_workflow_by_trigger(&conn, &clean)?;
        let al = if wf.is_none() {
            find_alias_by_trigger(&conn, &clean)?
        } else {
            None
        };
        (wf, al)
    };

    if let Some(workflow) = workflow_opt {
        let steps: Vec<WorkflowStep> = serde_json::from_str(&workflow.steps_json)
            .map_err(|e| format!("Invalid workflow JSON for '{}': {e}", workflow.trigger))?;

        if steps.iter().any(is_workflow_step_guarded) {
            return queue_guarded_action(
                &pending,
                PendingAction::RunWorkflow {
                    workflow_id: workflow.id,
                    trigger: workflow.trigger.clone(),
                    steps,
                },
                format!("workflow '{}' ({})", workflow.trigger, workflow.description),
            );
        }

        {
            let conn = db
                .0
                .lock()
                .map_err(|_| "Database lock poisoned".to_string())?;
            let _ = db::increment_workflow_use_count(&conn, workflow.id);
        }

        let hwnd = last_active.get();
        std::thread::spawn(move || {
            let _ = execute_workflow_steps(steps, hwnd);
        });

        return Ok(ExecuteResult {
            status: "executed".to_string(),
            matched: true,
            action: "workflow".to_string(),
            trigger: Some(workflow.trigger),
            target: None,
            message: "Workflow started".to_string(),
            action_id: None,
            summary: None,
            memory_hits: Vec::new(),
        });
    }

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

    // Plugin trigger dispatch (defaults to Guarded until trusted = true in Dashboard).
    let matched_plugin = {
        let guard = plugin_registry
            .0
            .lock()
            .map_err(|_| "Plugin registry lock poisoned".to_string())?;
        plugins::match_plugin_query(&guard, trimmed)
            .map(|(p, arg)| (p.clone(), arg))
    };
    if let Some((mut plugin, query_arg)) = matched_plugin {
        if let Ok(conn) = db.0.lock() {
            plugin.trusted = db::is_plugin_trusted(&conn, &plugin.id);
        }
        if !plugin.trusted {
            let summary = if query_arg.is_empty() {
                format!("plugin '{}' ({})", plugin.name, plugin.trigger)
            } else {
                format!("plugin '{}' ({} {})", plugin.name, plugin.trigger, query_arg)
            };
            return queue_guarded_action(
                &pending,
                PendingAction::RunPlugin {
                    plugin,
                    query: query_arg,
                },
                summary,
            );
        }
        return run_plugin_to_execute_result(&plugin, &query_arg);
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

    // Tier 3: Unified RRF Hybrid Memory Search (Screens + Local Files + Clipboard).
    let (scope, clean_query) = parse_search_scope(trimmed);
    let hits = if scope == SearchScope::ClipboardOnly || scope == SearchScope::SnippetOnly {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::search_unified_hybrid(&conn, &clean_query, None, 10, scope, None, None, false)?
    } else if clean_query.is_empty() {
        Vec::new()
    } else {
        let query_vec = text_cache.try_embed(&clean_query);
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
    db: State<'_, DbState>,
    pending: State<'_, PendingActionsState>,
    last_active: State<'_, LastActiveWindow>,
) -> Result<ExecuteResult, String> {
    let action = {
        let mut guard = pending
            .0
            .lock()
            .map_err(|_| "Pending action lock poisoned".to_string())?;
        guard.remove(&action_id)
    }
    .ok_or_else(|| format!("Pending action '{action_id}' expired or was cancelled"))?;

    let hwnd = last_active.get();
    let msg = match action {
        PendingAction::KillProcess { process_name } => launcher::kill_process(&process_name)?,
        PendingAction::RunShell { command } => launcher::run_shell(&command)?,
        PendingAction::SystemPower { action, value } => {
            sysctrl::execute_system_command(&action, value, hwnd)?
        }
        PendingAction::RunWorkflow {
            workflow_id,
            trigger,
            steps,
        } => {
            if let Ok(conn) = db.0.lock() {
                let _ = db::increment_workflow_use_count(&conn, workflow_id);
            }
            std::thread::spawn(move || {
                let _ = execute_workflow_steps(steps, hwnd);
            });
            format!("Started workflow '{trigger}'")
        }
        PendingAction::RunPlugin { plugin, query } => {
            return run_plugin_to_execute_result(&plugin, &query);
        }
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

/// Copies a clipboard history item back onto the Windows clipboard.
#[tauri::command]
pub fn copy_clipboard_item(text: String) -> Result<(), String> {
    clipboard::set_clipboard_text(&text)
}

/// Returns matching built-in system actions, workflows, and app aliases for instant autocomplete.
#[tauri::command]
pub fn get_suggestions(
    prefix: String,
    db: State<'_, DbState>,
    plugin_registry: State<'_, PluginRegistry>,
    bookmark_cache: State<'_, Arc<BookmarkCache>>,
) -> Result<Vec<SuggestionItem>, String> {
    let mut results = suggest_builtin_actions(&prefix);

    let trimmed = prefix.trim();
    let lower = trimmed.to_lowercase();

    {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;

        if trimmed.starts_with('!') || !trimmed.is_empty() {
            for sn in db::query_snippet_suggestions(&conn, trimmed)? {
                results.push(SuggestionItem {
                    id: sn.id,
                    kind: "snippet".to_string(),
                    trigger: format!("!{}", sn.trigger),
                    launch_type: "snippet".to_string(),
                    target: sn.body,
                    window_hint: sn.title,
                    use_count: sn.use_count,
                });
            }
        }

        if !trimmed.starts_with('!') {
            for wf in db::query_workflow_suggestions(&conn, &prefix)? {
                results.push(SuggestionItem {
                    id: wf.id,
                    kind: "workflow".to_string(),
                    trigger: wf.trigger,
                    launch_type: "workflow".to_string(),
                    target: wf.steps_json,
                    window_hint: wf.description,
                    use_count: wf.use_count,
                });
            }

            for al in query_alias_suggestions(&conn, &prefix)? {
                results.push(SuggestionItem {
                    id: al.id,
                    kind: "alias".to_string(),
                    trigger: al.trigger,
                    launch_type: al.launch_type,
                    target: al.target,
                    window_hint: al.window_hint,
                    use_count: al.use_count,
                });
            }

            if let Ok(ws_list) = db::list_workspaces(&conn) {
                let ws_filter = lower
                    .strip_prefix("ws ")
                    .or_else(|| lower.strip_prefix("restore "))
                    .unwrap_or(&lower);
                for ws in ws_list {
                    if lower.starts_with("ws") || ws.name.to_lowercase().starts_with(&lower) {
                        if ws_filter.is_empty()
                            || ws.name.to_lowercase().contains(ws_filter)
                            || lower == "ws"
                        {
                            results.push(SuggestionItem {
                                id: -2000 - ws.id,
                                kind: "workspace".to_string(),
                                trigger: format!("ws {}", ws.name),
                                launch_type: "workspace".to_string(),
                                target: ws.name.clone(),
                                window_hint: "Restore window workspace".to_string(),
                                use_count: 50,
                            });
                        }
                    }
                }
            }
        }
    }

    if !trimmed.is_empty() && !trimmed.starts_with('!') {
        if let Ok(plugins) = plugin_registry.0.lock() {
            for (idx, p) in plugins.iter().enumerate() {
                if p.trigger.starts_with(&lower) || lower.starts_with(&format!("{} ", p.trigger)) {
                    results.push(SuggestionItem {
                        id: -1000 - idx as i64,
                        kind: "plugin".to_string(),
                        trigger: p.trigger.clone(),
                        launch_type: if p.trusted { "plugin" } else { "guarded" }.to_string(),
                        target: p.command.clone(),
                        window_hint: p.name.clone(),
                        use_count: 10,
                    });
                }
            }
        }

        // Fast <1 ms bookmark suggestions from in-memory cache.
        for (idx, bm) in bookmarks::match_bookmarks_in_memory(&bookmark_cache, trimmed, 2)
            .into_iter()
            .enumerate()
        {
            if bm.title.to_lowercase() == lower
                || bm.title.to_lowercase().starts_with(&lower)
            {
                results.push(SuggestionItem {
                    id: -3000 - idx as i64,
                    kind: "bookmark".to_string(),
                    trigger: format!("bm: {}", bm.title),
                    launch_type: bm.browser.to_lowercase(),
                    target: bm.url,
                    window_hint: bm.title,
                    use_count: 5,
                });
            }
        }
    }

    results.truncate(7);
    Ok(results)
}

/// Unified Tier 3 RRF hybrid search across screen captures, local indexed files, and clipboard history.
/// Supports `file:`, `screen:`, and `clip:` prefixes.
#[tauri::command]
pub fn search_memory(
    query: String,
    limit: usize,
    db: State<'_, DbState>,
    text_cache: State<'_, TextEmbedderCache>,
    bookmark_cache: State<'_, Arc<BookmarkCache>>,
) -> Result<Vec<MemorySearchHit>, String> {
    let (scope, clean_query) = parse_search_scope(&query);
    if scope == SearchScope::ClipboardOnly || scope == SearchScope::SnippetOnly {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        return db::search_unified_hybrid(&conn, &clean_query, None, limit, scope, None, None, false);
    }

    if scope == SearchScope::BookmarkOnly {
        let fast_hits = bookmarks::match_bookmarks_in_memory(&bookmark_cache, &clean_query, limit);
        if !fast_hits.is_empty() {
            return Ok(fast_hits
                .into_iter()
                .enumerate()
                .map(|(i, bm)| MemorySearchHit {
                    id: i as i64 + 1,
                    result_kind: "bookmark".to_string(),
                    captured_at: String::new(),
                    app_name: bm.browser,
                    window_title: bm.title,
                    source_path: Some(bm.url.clone()),
                    image_path: String::new(),
                    file_path: None,
                    file_type: None,
                    page_number: None,
                    ocr_text: bm.url.clone(),
                    snippet: if bm.folder_path.is_empty() {
                        bm.url
                    } else {
                        format!("{} · {}", bm.folder_path, bm.url)
                    },
                    match_source: "bookmark".to_string(),
                    score: 1.0,
                })
                .collect());
        }
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        return db::search_unified_hybrid(&conn, &clean_query, None, limit, scope, None, None, false);
    }

    if clean_query.is_empty() {
        return Ok(Vec::new());
    }

    let query_vec = text_cache.try_embed(&clean_query);
    let mut hits = {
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
        )?
    };

    if scope == SearchScope::Unified {
        let bm_matches = bookmarks::match_bookmarks_in_memory(&bookmark_cache, &clean_query, 2);
        for (i, bm) in bm_matches.into_iter().enumerate() {
            if !hits.iter().any(|h| h.source_path.as_deref() == Some(bm.url.as_str())) {
                hits.push(MemorySearchHit {
                    id: 900_000 + i as i64,
                    result_kind: "bookmark".to_string(),
                    captured_at: String::new(),
                    app_name: bm.browser,
                    window_title: bm.title,
                    source_path: Some(bm.url.clone()),
                    image_path: String::new(),
                    file_path: None,
                    file_type: None,
                    page_number: None,
                    ocr_text: bm.url.clone(),
                    snippet: if bm.folder_path.is_empty() {
                        bm.url
                    } else {
                        format!("{} · {}", bm.folder_path, bm.url)
                    },
                    match_source: "bookmark".to_string(),
                    score: 0.015,
                });
            }
        }
        hits.truncate(limit.clamp(1, 50));
    }

    Ok(hits)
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
// Dashboard, Watched Folders, Workflows & Privacy Commands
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
pub fn list_workflows(db: State<'_, DbState>) -> Result<Vec<Workflow>, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::list_workflows(&conn)
}

#[tauri::command]
pub fn save_workflow(
    id: Option<i64>,
    trigger: String,
    description: String,
    steps_json: String,
    db: State<'_, DbState>,
) -> Result<Workflow, String> {
    let parsed: Vec<WorkflowStep> = serde_json::from_str(&steps_json)
        .map_err(|e| format!("Invalid workflow steps JSON: {e}"))?;
    if parsed.is_empty() {
        return Err("Workflow must contain at least one step".to_string());
    }
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::upsert_workflow(&conn, id, &trigger, &description, &steps_json)
}

#[tauri::command]
pub fn delete_workflow(id: i64, db: State<'_, DbState>) -> Result<(), String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::delete_workflow(&conn, id)
}

#[tauri::command]
pub fn run_workflow_by_id(
    id: i64,
    db: State<'_, DbState>,
    pending: State<'_, PendingActionsState>,
    last_active: State<'_, LastActiveWindow>,
) -> Result<ExecuteResult, String> {
    let workflow = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::list_workflows(&conn)?
            .into_iter()
            .find(|w| w.id == id)
            .ok_or_else(|| format!("Workflow {id} not found"))?
    };

    let steps: Vec<WorkflowStep> = serde_json::from_str(&workflow.steps_json)
        .map_err(|e| format!("Invalid workflow JSON: {e}"))?;

    if steps.iter().any(is_workflow_step_guarded) {
        return queue_guarded_action(
            &pending,
            PendingAction::RunWorkflow {
                workflow_id: workflow.id,
                trigger: workflow.trigger.clone(),
                steps,
            },
            format!("workflow '{}' ({})", workflow.trigger, workflow.description),
        );
    }

    {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        let _ = db::increment_workflow_use_count(&conn, workflow.id);
    }

    let hwnd = last_active.get();
    std::thread::spawn(move || {
        let _ = execute_workflow_steps(steps, hwnd);
    });

    Ok(ExecuteResult {
        status: "executed".to_string(),
        matched: true,
        action: "workflow".to_string(),
        trigger: Some(workflow.trigger.clone()),
        target: None,
        message: format!("Started workflow '{}'", workflow.trigger),
        action_id: None,
        summary: None,
        memory_hits: Vec::new(),
    })
}

#[tauri::command]
pub fn clear_clipboard_history(include_pinned: bool, db: State<'_, DbState>) -> Result<usize, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::clear_clipboard_history(&conn, include_pinned)
}

#[tauri::command]
pub fn wipe_all_memory(db: State<'_, DbState>) -> Result<(), String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::wipe_all_memory(&conn)
}

#[tauri::command]
pub fn evaluate_utility(input: String) -> Option<UtilityResult> {
    utils_cmd::evaluate_inline_utility(&input)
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

// =============================================================================
// Stage 8: Diagnostics, Auto-Throttle, Maintenance, Config Export/Import & Backup
// =============================================================================

#[tauri::command]
pub fn get_diagnostics(
    db: State<'_, DbState>,
    app: AppHandle,
    capture_control: State<'_, CaptureControl>,
) -> Result<DiagnosticsReport, String> {
    let data_dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Failed to resolve local data directory: {e}"))?;
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    diagnostics::collect_diagnostics(&conn, &data_dir, &capture_control)
}

#[tauri::command]
pub fn set_auto_throttle_enabled(enabled: bool, db: State<'_, DbState>) -> Result<(), String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::set_setting(
        &conn,
        "auto_throttle_enabled",
        if enabled { "true" } else { "false" },
    )
}

#[tauri::command]
pub fn set_simulated_fullscreen_throttle(enabled: bool) -> bool {
    throttle::set_simulated_fullscreen_throttle(enabled);
    enabled
}

#[tauri::command]
pub fn run_worker_now(app: AppHandle) -> Result<String, String> {
    let data_dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Failed to resolve local data directory: {e}"))?;
    let db_path = data_dir.join("memory.db");
    let _child = capture::spawn_embed_worker_force(&db_path, &data_dir, 48)?;
    Ok("Started embed-worker batch on pending items.".to_string())
}

#[tauri::command]
pub fn optimize_database(
    db: State<'_, DbState>,
    app: AppHandle,
) -> Result<OptimizeResult, String> {
    let data_dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Failed to resolve local data directory: {e}"))?;
    let db_path = data_dir.join("memory.db");
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    diagnostics::optimize_database(&conn, &db_path)
}

#[tauri::command]
pub fn export_config_json(
    path: Option<String>,
    db: State<'_, DbState>,
) -> Result<Option<ConfigSyncSummary>, String> {
    let resolved = match path {
        Some(p) if !p.trim().is_empty() => p,
        _ => match launcher::pick_save_file_dialog("manuu-config.json", "JSON Config", "*.json") {
            Some(picked) => picked,
            None => return Ok(None),
        },
    };
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    backup::export_config_json(&conn, Path::new(&resolved)).map(Some)
}

#[tauri::command]
pub fn import_config_json(
    path: Option<String>,
    db: State<'_, DbState>,
    indexer: State<'_, IndexerControl>,
) -> Result<Option<ConfigSyncSummary>, String> {
    let resolved = match path {
        Some(p) if !p.trim().is_empty() => p,
        _ => match launcher::pick_open_file_dialog("JSON Config", "*.json") {
            Some(picked) => picked,
            None => return Ok(None),
        },
    };
    let summary = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        backup::import_config_json(&conn, Path::new(&resolved))?
    };
    indexer.reload_watches();
    Ok(Some(summary))
}

#[tauri::command]
pub fn create_encrypted_backup(
    passphrase: String,
    path: Option<String>,
    db: State<'_, DbState>,
) -> Result<Option<BackupSummary>, String> {
    let resolved = match path {
        Some(p) if !p.trim().is_empty() => p,
        _ => match launcher::pick_save_file_dialog(
            "manuu-memory.membackup",
            "Manuu Encrypted Backup",
            "*.membackup",
        ) {
            Some(picked) => picked,
            None => return Ok(None),
        },
    };
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    backup::create_encrypted_backup(&conn, Path::new(&resolved), &passphrase).map(Some)
}

#[tauri::command]
pub fn restore_encrypted_backup(
    passphrase: String,
    path: Option<String>,
    db: State<'_, DbState>,
    indexer: State<'_, IndexerControl>,
) -> Result<Option<BackupSummary>, String> {
    let resolved = match path {
        Some(p) if !p.trim().is_empty() => p,
        _ => match launcher::pick_open_file_dialog("Manuu Encrypted Backup", "*.membackup") {
            Some(picked) => picked,
            None => return Ok(None),
        },
    };
    let summary = {
        let mut conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        backup::restore_encrypted_backup(&mut conn, Path::new(&resolved), &passphrase)?
    };
    indexer.reload_watches();
    Ok(Some(summary))
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupStatus {
    pub browser_detected: bool,
    pub browser_name: Option<String>,
    pub ocr_available: bool,
    pub models_ready: bool,
    pub has_watched_folder: bool,
    pub hotkeys_ok: bool,
    pub hotkey_launcher: String,
    pub hotkey_voice: String,
    pub hotkey_snipper: String,
    pub hotkey_error: Option<String>,
    pub all_complete: bool,
}

#[tauri::command]
pub fn get_hotkey_settings(
    registry: State<'_, crate::HotkeyRegistry>,
) -> Result<crate::HotkeyStateDto, String> {
    let guard = registry
        .0
        .lock()
        .map_err(|_| "Hotkey registry lock poisoned".to_string())?;
    Ok(crate::HotkeyStateDto::from(&*guard))
}

#[tauri::command]
pub fn update_hotkey(
    kind: String,
    shortcut: String,
    app: AppHandle,
    db: State<'_, DbState>,
    voice: State<'_, VoiceControl>,
    registry: State<'_, crate::HotkeyRegistry>,
) -> Result<crate::HotkeyStateDto, String> {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HkKind {
        Launcher,
        Voice,
        Snipper,
    }

    let target_kind = match kind.trim().to_lowercase().as_str() {
        "launcher" => HkKind::Launcher,
        "voice" => HkKind::Voice,
        "snipper" => HkKind::Snipper,
        other => return Err(format!("Unknown hotkey kind '{other}'")),
    };

    let (new_sc, canonical) = crate::parse_hotkey_string(&shortcut)?;

    let mut guard = registry
        .0
        .lock()
        .map_err(|_| "Hotkey registry lock poisoned".to_string())?;

    let conflict_with_other = match target_kind {
        HkKind::Launcher => {
            guard.voice_shortcut == Some(new_sc) || guard.snipper_shortcut == Some(new_sc)
        }
        HkKind::Voice => {
            guard.launcher_shortcut == Some(new_sc) || guard.snipper_shortcut == Some(new_sc)
        }
        HkKind::Snipper => {
            guard.launcher_shortcut == Some(new_sc) || guard.voice_shortcut == Some(new_sc)
        }
    };
    if conflict_with_other {
        return Err(format!(
            "Shortcut '{canonical}' is already used by another Manuu trigger."
        ));
    }

    let (old_sc, old_str) = match target_kind {
        HkKind::Launcher => (guard.launcher_shortcut, guard.launcher_str.clone()),
        HkKind::Voice => (guard.voice_shortcut, guard.voice_str.clone()),
        HkKind::Snipper => (guard.snipper_shortcut, guard.snipper_str.clone()),
    };

    if old_sc == Some(new_sc) {
        match target_kind {
            HkKind::Launcher => {
                guard.launcher_str = canonical;
                guard.launcher_error = None;
            }
            HkKind::Voice => {
                guard.voice_str = canonical;
                guard.voice_error = None;
            }
            HkKind::Snipper => {
                guard.snipper_str = canonical;
                guard.snipper_error = None;
            }
        }
        return Ok(crate::HotkeyStateDto::from(&*guard));
    }

    if let Some(prev) = old_sc {
        let _ = app.global_shortcut().unregister(prev);
    }

    let reg_result = match target_kind {
        HkKind::Launcher => crate::register_launcher_shortcut(&app, new_sc),
        HkKind::Voice => crate::register_voice_shortcut(&app, new_sc, voice.inner().clone()),
        HkKind::Snipper => crate::register_snipper_shortcut(&app, new_sc),
    };

    match reg_result {
        Ok(()) => {
            let setting_key = match target_kind {
                HkKind::Launcher => "hotkey_launcher",
                HkKind::Voice => "hotkey_voice",
                HkKind::Snipper => "hotkey_snipper",
            };
            if let Ok(conn) = db.0.lock() {
                db::set_setting(&conn, setting_key, &canonical)?;
            }
            match target_kind {
                HkKind::Launcher => {
                    guard.launcher_shortcut = Some(new_sc);
                    guard.launcher_str = canonical.clone();
                    guard.launcher_error = None;
                }
                HkKind::Voice => {
                    guard.voice_shortcut = Some(new_sc);
                    guard.voice_str = canonical.clone();
                    guard.voice_error = None;
                }
                HkKind::Snipper => {
                    guard.snipper_shortcut = Some(new_sc);
                    guard.snipper_str = canonical.clone();
                    guard.snipper_error = None;
                }
            }
            tracing::info!("Updated {setting_key} to '{canonical}'");
            Ok(crate::HotkeyStateDto::from(&*guard))
        }
        Err(err) => {
            if let Some(prev) = old_sc {
                let rollback_ok = match target_kind {
                    HkKind::Launcher => crate::register_launcher_shortcut(&app, prev).is_ok(),
                    HkKind::Voice => {
                        crate::register_voice_shortcut(&app, prev, voice.inner().clone()).is_ok()
                    }
                    HkKind::Snipper => crate::register_snipper_shortcut(&app, prev).is_ok(),
                };
                if !rollback_ok {
                    match target_kind {
                        HkKind::Launcher => guard.launcher_shortcut = None,
                        HkKind::Voice => guard.voice_shortcut = None,
                        HkKind::Snipper => guard.snipper_shortcut = None,
                    }
                }
            }
            Err(format!(
                "Could not register '{canonical}' (may be used by another app): {err}. Kept '{old_str}'."
            ))
        }
    }
}

#[tauri::command]
pub fn get_recent_logs(app: AppHandle, lines: Option<usize>) -> Result<Vec<String>, String> {
    let data_dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Failed to resolve local data directory: {e}"))?;
    crate::logging::get_recent_logs(&data_dir, lines.unwrap_or(100))
}

#[tauri::command]
pub fn get_setup_status(
    app: AppHandle,
    db: State<'_, DbState>,
    registry: State<'_, crate::HotkeyRegistry>,
) -> Result<SetupStatus, String> {
    let browser_path = launcher::detect_chromium_browser();
    let browser_detected = browser_path.is_some();
    let browser_name = browser_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(ToString::to_string);

    let ocr_available = crate::check_ocr_available_cached();

    let models_ready = app
        .path()
        .app_local_data_dir()
        .map(|d| ModelPaths::from_data_dir(&d).is_ready())
        .unwrap_or(false);

    let has_watched_folder = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM watched_folders", [], |r| r.get(0))
            .unwrap_or(0);
        count > 0
    };

    let hk = registry
        .0
        .lock()
        .map_err(|_| "Hotkey registry lock poisoned".to_string())?;
    let hotkeys_ok = hk.launcher_shortcut.is_some()
        && hk.voice_shortcut.is_some()
        && hk.snipper_shortcut.is_some()
        && hk.launcher_error.is_none()
        && hk.voice_error.is_none()
        && hk.snipper_error.is_none();
    let hotkey_error = hk
        .launcher_error
        .clone()
        .or_else(|| hk.voice_error.clone())
        .or_else(|| hk.snipper_error.clone());

    let all_complete =
        browser_detected && ocr_available && models_ready && has_watched_folder && hotkeys_ok;

    Ok(SetupStatus {
        browser_detected,
        browser_name,
        ocr_available,
        models_ready,
        has_watched_folder,
        hotkeys_ok,
        hotkey_launcher: hk.launcher_str.clone(),
        hotkey_voice: hk.voice_str.clone(),
        hotkey_snipper: hk.snipper_str.clone(),
        hotkey_error,
        all_complete,
    })
}

// =============================================================================
// Stage 10: Local-First RAG Q&A & Daily Recaps (Localhost-Only)
// =============================================================================

#[tauri::command]
pub fn get_llm_settings(db: State<'_, DbState>) -> Result<LlmSettingsDto, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    Ok(rag::load_llm_settings(&conn))
}

#[tauri::command]
pub fn save_llm_settings(
    base_url: String,
    model: String,
    max_sources: usize,
    db: State<'_, DbState>,
) -> Result<LlmSettingsDto, String> {
    let validated = rag::validate_localhost_url(&base_url)?;
    let clean_url = validated.as_str().trim_end_matches('/').to_string();
    let clean_model = if model.trim().is_empty() {
        rag::DEFAULT_LLM_MODEL.to_string()
    } else {
        model.trim().to_string()
    };
    let clamped_sources = max_sources.clamp(1, 12);

    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::set_setting(&conn, "llm_base_url", &clean_url)?;
    db::set_setting(&conn, "llm_model", &clean_model)?;
    db::set_setting(&conn, "rag_max_sources", &clamped_sources.to_string())?;

    Ok(LlmSettingsDto {
        base_url: clean_url,
        model: clean_model,
        max_sources: clamped_sources,
    })
}

#[tauri::command]
pub async fn check_local_llm(
    base_url: Option<String>,
    db: State<'_, DbState>,
) -> Result<LlmHealthResult, String> {
    let url = match base_url {
        Some(u) if !u.trim().is_empty() => u,
        _ => {
            let conn = db
                .0
                .lock()
                .map_err(|_| "Database lock poisoned".to_string())?;
            rag::load_llm_settings(&conn).base_url
        }
    };
    rag::check_local_llm(&url).await
}

#[tauri::command]
pub fn ask_memory(
    question: String,
    app: AppHandle,
    db: State<'_, DbState>,
    text_cache: State<'_, TextEmbedderCache>,
    rag_ctrl: State<'_, RagControl>,
) -> Result<u64, String> {
    let trimmed = question.trim();
    if trimmed.is_empty() {
        return Err("Question cannot be empty.".to_string());
    }

    let settings = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        rag::load_llm_settings(&conn)
    };

    rag::validate_localhost_url(&settings.base_url)?;

    let query_vec = text_cache.try_embed(trimmed);
    let hits = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::search_unified_hybrid(
            &conn,
            trimmed,
            query_vec.as_deref(),
            settings.max_sources,
            SearchScope::Unified,
            None,
            None,
            false,
        )?
    };

    rag::spawn_ask_memory(
        trimmed.to_string(),
        hits,
        settings,
        app,
        rag_ctrl.inner().clone(),
    )
}

#[tauri::command]
pub fn cancel_ask(rag_ctrl: State<'_, RagControl>) {
    rag_ctrl.cancel();
}

#[tauri::command]
pub fn generate_recap(
    range: String,
    app: AppHandle,
    db: State<'_, DbState>,
    rag_ctrl: State<'_, RagControl>,
) -> Result<u64, String> {
    let (start_ts, end_ts, range_label) = rag::compute_recap_window(&range);
    let (settings, activity) = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        let s = rag::load_llm_settings(&conn);
        let a = db::get_activity_window(&conn, &start_ts, &end_ts)?;
        (s, a)
    };

    rag::spawn_generate_recap(range_label, activity, settings, app, rag_ctrl.inner().clone())
}

#[tauri::command]
pub fn save_markdown_file(content: String, default_name: Option<String>) -> Result<Option<String>, String> {
    let fname = default_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "manuu-recap.md".to_string());
    let Some(path) = launcher::pick_save_file_dialog(&fname, "Markdown Document", "*.md") else {
        return Ok(None);
    };
    std::fs::write(&path, content)
        .map_err(|e| format!("Failed to write Markdown file '{path}': {e}"))?;
    Ok(Some(path))
}

// =============================================================================
// Stage 11: Smart Snippets & Extensible Local Plugins
// =============================================================================

fn run_plugin_to_execute_result(
    plugin: &DiscoveredPlugin,
    query_arg: &str,
) -> Result<ExecuteResult, String> {
    match plugins::execute_plugin(plugin, query_arg)? {
        PluginExecResult::Text(text) => {
            if !text.is_empty() {
                let _ = clipboard::set_clipboard_text(&text);
            }
            Ok(ExecuteResult {
                status: "executed".to_string(),
                matched: true,
                action: "plugin_text".to_string(),
                trigger: Some(plugin.name.clone()),
                target: Some(text.clone()),
                message: if text.is_empty() {
                    format!("Ran plugin '{}' (empty output)", plugin.name)
                } else {
                    text
                },
                action_id: None,
                summary: None,
                memory_hits: Vec::new(),
            })
        }
        PluginExecResult::Items(items) => {
            let hits: Vec<MemorySearchHit> = items
                .into_iter()
                .enumerate()
                .map(|(i, item)| {
                    let copy_val = item.copy_text.unwrap_or_else(|| item.title.clone());
                    MemorySearchHit {
                        id: i as i64 + 1,
                        result_kind: "plugin".to_string(),
                        captured_at: String::new(),
                        app_name: plugin.name.clone(),
                        window_title: item.title,
                        source_path: item.open_target.clone(),
                        image_path: String::new(),
                        file_path: item.open_target,
                        file_type: None,
                        page_number: None,
                        ocr_text: copy_val,
                        snippet: item.subtitle,
                        match_source: "plugin".to_string(),
                        score: 1.0,
                    }
                })
                .collect();

            let count = hits.len();
            Ok(ExecuteResult {
                status: "memory_results".to_string(),
                matched: true,
                action: "plugin_items".to_string(),
                trigger: Some(plugin.trigger.clone()),
                target: None,
                message: format!("Plugin '{}' returned {count} item(s)", plugin.name),
                action_id: None,
                summary: None,
                memory_hits: hits,
            })
        }
    }
}

#[tauri::command]
pub fn list_snippets(db: State<'_, DbState>) -> Result<Vec<SnippetRecord>, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::list_snippets(&conn)
}

#[tauri::command]
pub fn save_snippet(
    id: Option<i64>,
    trigger: String,
    title: String,
    body: String,
    tags: String,
    db: State<'_, DbState>,
) -> Result<SnippetRecord, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::upsert_snippet(&conn, id, &trigger, &title, &body, &tags)
}

#[tauri::command]
pub fn delete_snippet(id: i64, db: State<'_, DbState>) -> Result<(), String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::delete_snippet(&conn, id)
}

#[tauri::command]
pub fn get_auto_paste_snippets(db: State<'_, DbState>) -> Result<bool, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    Ok(db::is_auto_paste_snippets_enabled(&conn))
}

#[tauri::command]
pub fn set_auto_paste_snippets(enabled: bool, db: State<'_, DbState>) -> Result<(), String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::set_setting(
        &conn,
        "auto_paste_snippets",
        if enabled { "true" } else { "false" },
    )
}

#[tauri::command]
pub fn list_plugins(
    db: State<'_, DbState>,
    registry: State<'_, PluginRegistry>,
) -> Result<Vec<DiscoveredPlugin>, String> {
    let trust_map = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::list_plugin_trust(&conn)?
    };
    let mut guard = registry
        .0
        .lock()
        .map_err(|_| "Plugin registry lock poisoned".to_string())?;
    for p in guard.iter_mut() {
        p.trusted = *trust_map.get(&p.id).unwrap_or(&false);
    }
    Ok(guard.clone())
}

#[tauri::command]
pub fn reload_plugins(
    app: AppHandle,
    db: State<'_, DbState>,
    registry: State<'_, PluginRegistry>,
) -> Result<Vec<DiscoveredPlugin>, String> {
    let data_dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Failed to resolve local data directory: {e}"))?;
    let plugins_dir = data_dir.join("plugins");

    let discovered = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        plugins::discover_plugins(&conn, &plugins_dir)
    };
    let mut guard = registry
        .0
        .lock()
        .map_err(|_| "Plugin registry lock poisoned".to_string())?;
    *guard = discovered.clone();
    Ok(discovered)
}

#[tauri::command]
pub fn set_plugin_trusted(
    plugin_id: String,
    trusted: bool,
    db: State<'_, DbState>,
    registry: State<'_, PluginRegistry>,
) -> Result<(), String> {
    {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::set_plugin_trust(&conn, &plugin_id, trusted)?;
    }
    if let Ok(mut guard) = registry.0.lock() {
        for p in guard.iter_mut() {
            if p.id == plugin_id {
                p.trusted = trusted;
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub fn open_plugins_folder(app: AppHandle) -> Result<(), String> {
    let data_dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Failed to resolve local data directory: {e}"))?;
    let plugins_dir = data_dir.join("plugins");
    plugins::ensure_starter_plugin(&plugins_dir);
    launcher::open_path_or_url(&plugins_dir.to_string_lossy()).map(|_| ())
}

// =============================================================================
// Stage 12: Zero-App LAN Phone Drop, Window Workspaces & Browser Bookmarks
// =============================================================================

fn build_file_drop_payload(path: &Path) -> Result<DropPayload, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("Cannot read file '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("'{}' is not a file.", path.display()));
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("shared_file")
        .to_string();
    Ok(DropPayload::File {
        path: path.to_string_lossy().to_string(),
        file_name,
        size_bytes: meta.len(),
    })
}

fn resolve_landrop_payload(arg: &str, db: &State<'_, DbState>) -> Result<DropPayload, String> {
    let trimmed = arg.trim().trim_matches('"');
    if !trimmed.is_empty() {
        let direct = Path::new(trimmed);
        if direct.is_file() {
            return build_file_drop_payload(direct);
        }

        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        let file_hits = db::search_unified_hybrid(
            &conn,
            trimmed,
            None,
            5,
            SearchScope::FileOnly,
            None,
            None,
            true,
        )?;
        for h in file_hits {
            if let Some(fp) = h.file_path.as_deref() {
                let p = Path::new(fp);
                if p.is_file() {
                    return build_file_drop_payload(p);
                }
            }
        }
        return Err(format!("No local file matched '{trimmed}' for LAN Drop."));
    }

    if let Some(clip) = clipboard::get_clipboard_text() {
        let clean = clip.trim().to_string();
        if !clean.is_empty() {
            let possible_path = Path::new(clean.trim_matches('"'));
            if possible_path.is_file() {
                return build_file_drop_payload(possible_path);
            }
            return Ok(DropPayload::Text { text: clean });
        }
    }

    Ok(DropPayload::InboxOnly)
}

#[tauri::command]
pub fn start_landrop_share(
    kind: String,
    target: Option<String>,
    app: AppHandle,
    db: State<'_, DbState>,
    landrop_state: State<'_, LanDropState>,
) -> Result<LanDropSessionDto, String> {
    let payload = match kind.trim().to_lowercase().as_str() {
        "file" => {
            let path_str = target.ok_or_else(|| "Missing file path".to_string())?;
            build_file_drop_payload(Path::new(&path_str))?
        }
        "text" => {
            let text = target
                .filter(|t| !t.trim().is_empty())
                .or_else(clipboard::get_clipboard_text)
                .ok_or_else(|| "No text available to share".to_string())?;
            DropPayload::Text { text }
        }
        _ => resolve_landrop_payload(target.as_deref().unwrap_or(""), &db)?,
    };
    landrop::start_landrop(payload, app, &landrop_state)
}

#[tauri::command]
pub fn stop_landrop(landrop_state: State<'_, LanDropState>) -> bool {
    landrop_state.stop()
}

#[tauri::command]
pub fn list_workspaces(db: State<'_, DbState>) -> Result<Vec<WorkspaceRecord>, String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::list_workspaces(&conn)
}

#[tauri::command]
pub fn save_workspace_now(name: String, db: State<'_, DbState>) -> Result<WorkspaceRecord, String> {
    let windows = workspaces::capture_current_workspace();
    let layout_json = serde_json::to_string(&windows)
        .map_err(|e| format!("Failed to serialize workspace layout: {e}"))?;
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::upsert_workspace(&conn, &name, &layout_json)
}

#[tauri::command]
pub fn restore_workspace_by_id(
    id: i64,
    db: State<'_, DbState>,
) -> Result<RestoreWorkspaceSummary, String> {
    let ws = {
        let conn = db
            .0
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())?;
        db::list_workspaces(&conn)?
            .into_iter()
            .find(|w| w.id == id)
            .ok_or_else(|| format!("Workspace {id} not found"))?
    };
    let windows: Vec<SavedWindow> = serde_json::from_str(&ws.layout_json)
        .map_err(|e| format!("Invalid workspace JSON: {e}"))?;
    workspaces::restore_workspace(&windows)
}

#[tauri::command]
pub fn rename_workspace(
    id: i64,
    new_name: String,
    db: State<'_, DbState>,
) -> Result<(), String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::rename_workspace(&conn, id, &new_name)
}

#[tauri::command]
pub fn delete_workspace(id: i64, db: State<'_, DbState>) -> Result<(), String> {
    let conn = db
        .0
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    db::delete_workspace(&conn, id)
}

#[tauri::command]
pub fn open_bookmark_url(url: String) -> Result<(), String> {
    launcher::open_path_or_url(&url).map(|_| ())
}

#[tauri::command]
pub fn get_bookmark_count(bookmark_cache: State<'_, Arc<BookmarkCache>>) -> usize {
    bookmark_cache.0.read().map(|g| g.len()).unwrap_or(0)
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
    fn parse_search_scope_handles_file_screen_and_clip_prefixes() {
        assert_eq!(
            parse_search_scope("file: roadmap pdf"),
            (SearchScope::FileOnly, "roadmap pdf".to_string())
        );
        assert_eq!(
            parse_search_scope("SCREEN:invoice"),
            (SearchScope::ScreenOnly, "invoice".to_string())
        );
        assert_eq!(
            parse_search_scope("clip: password"),
            (SearchScope::ClipboardOnly, "password".to_string())
        );
        assert_eq!(
            parse_search_scope("clip:"),
            (SearchScope::ClipboardOnly, "".to_string())
        );
        assert_eq!(
            parse_search_scope("architecture diagram"),
            (SearchScope::Unified, "architecture diagram".to_string())
        );
    }

    #[test]
    fn parse_system_commands_and_guardrails() {
        assert_eq!(
            parse_system_command("vol 40"),
            Some(("volume".into(), Some(40), "Set Volume to 40%".into()))
        );
        assert_eq!(
            parse_system_command("snap left"),
            Some(("snap_left".into(), None, "Snap Window Left".into()))
        );
        let (sleep_act, _, _) = parse_system_command("sleep").expect("sleep");
        assert!(sysctrl::is_guarded_sys_action(&sleep_act));
        let (lock_act, _, _) = parse_system_command("lock").expect("lock");
        assert!(!sysctrl::is_guarded_sys_action(&lock_act));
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

        let suggestions = query_alias_suggestions(&conn, "open w").expect("suggestions");
        assert!(!suggestions.is_empty());
        assert_eq!(suggestions[0].trigger, "wa");

        let found = find_alias_by_trigger(&conn, "whatsapp").expect("find whatsapp");
        assert!(found.is_some());

        drop(conn);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
