use chrono::{Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, Once};
use zerocopy::AsBytes;

pub struct DbState(pub Mutex<Connection>);

static SQLITE_VEC_INIT: Once = Once::new();

/// Registers the `sqlite-vec` extension globally via `sqlite3_auto_extension`.
/// Safe to call multiple times; registration happens once per process.
pub fn register_sqlite_vec() {
    SQLITE_VEC_INIT.call_once(|| unsafe {
        #[allow(clippy::missing_transmute_annotations)]
        let init_fn: extern "C" fn(
            *mut rusqlite::ffi::sqlite3,
            *mut *mut std::os::raw::c_char,
            *const rusqlite::ffi::sqlite3_api_routines,
        ) -> std::os::raw::c_int =
            std::mem::transmute(sqlite_vec::sqlite3_vec_init as *const ());
        rusqlite::ffi::sqlite3_auto_extension(Some(init_fn));
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchScope {
    Unified,
    ScreenOnly,
    FileOnly,
    ClipboardOnly,
    SnippetOnly,
    BookmarkOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppAlias {
    pub id: i64,
    pub trigger: String,
    pub launch_type: String,
    pub target: String,
    pub window_hint: String,
    pub use_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivacyRule {
    pub id: i64,
    pub rule_type: String,
    pub pattern: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedFolderInfo {
    pub id: i64,
    pub folder_path: String,
    pub enabled: bool,
    pub last_scanned_at: Option<String>,
    pub file_count: i64,
}

#[derive(Debug, Clone)]
pub struct UnembeddedFileChunk {
    pub chunk_id: i64,
    pub file_path: String,
    pub file_type: String,
    pub content_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workflow {
    pub id: i64,
    pub trigger: String,
    pub description: String,
    pub steps_json: String,
    pub use_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnippetRecord {
    pub id: i64,
    pub trigger: String,
    pub title: String,
    pub body: String,
    pub tags: String,
    pub use_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    pub id: i64,
    pub name: String,
    pub layout_json: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookmarkEntry {
    pub id: i64,
    pub browser: String,
    pub folder_path: String,
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexStats {
    pub captures_count: i64,
    pub captures_embedded_count: i64,
    pub indexed_files_count: i64,
    pub file_chunks_count: i64,
    pub file_chunks_embedded_count: i64,
    pub clipboard_count: i64,
    pub workflows_count: i64,
    pub models_ready: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySearchHit {
    pub id: i64,
    pub result_kind: String, // "screen" | "file"
    pub captured_at: String,
    pub app_name: String,
    pub window_title: String,
    pub source_path: Option<String>,
    pub image_path: String,
    pub file_path: Option<String>,
    pub file_type: Option<String>,
    pub page_number: Option<i64>,
    pub ocr_text: String,
    pub snippet: String,
    pub match_source: String,
    pub score: f64,
}

/// Opens a WAL-mode SQLite connection with `sqlite-vec` registered and foreign keys enabled.
pub fn open_wal_connection(db_path: &Path) -> Result<Connection, String> {
    register_sqlite_vec();

    let conn = Connection::open(db_path)
        .map_err(|e| format!("Failed to open SQLite database at {:?}: {e}", db_path))?;

    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;",
    )
    .map_err(|e| format!("Failed to configure SQLite PRAGMAs: {e}"))?;

    Ok(conn)
}

/// Initializes `memory.db` with WAL mode, foreign keys, full Stage 1-6 schema,
/// `sqlite-vec` virtual tables, and first-run default alias and privacy rule seeding.
pub fn init_db(db_path: &Path) -> Result<Connection, String> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create app data directory: {e}"))?;
    }

    let conn = open_wal_connection(db_path)?;

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS app_aliases (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            trigger     TEXT NOT NULL UNIQUE,
            launch_type TEXT NOT NULL,
            target      TEXT NOT NULL,
            window_hint TEXT NOT NULL,
            use_count   INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS privacy_rules (
            id        INTEGER PRIMARY KEY AUTOINCREMENT,
            rule_type TEXT NOT NULL,
            pattern   TEXT NOT NULL UNIQUE
        );

        CREATE TABLE IF NOT EXISTS captures (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            captured_at  TEXT NOT NULL,
            app_name     TEXT NOT NULL,
            window_title TEXT NOT NULL,
            source_path  TEXT,
            image_path   TEXT NOT NULL,
            dhash        TEXT,
            ocr_text     TEXT,
            is_embedded  INTEGER NOT NULL DEFAULT 0
        );

        CREATE INDEX IF NOT EXISTS idx_captures_captured_at ON captures(captured_at DESC);
        CREATE INDEX IF NOT EXISTS idx_captures_is_embedded ON captures(is_embedded, id DESC);

        CREATE VIRTUAL TABLE IF NOT EXISTS captures_fts USING fts5(
            window_title,
            ocr_text,
            content='captures',
            content_rowid='id'
        );

        CREATE TRIGGER IF NOT EXISTS captures_ai AFTER INSERT ON captures BEGIN
            INSERT INTO captures_fts(rowid, window_title, ocr_text)
            VALUES (new.id, new.window_title, COALESCE(new.ocr_text, ''));
        END;

        CREATE TRIGGER IF NOT EXISTS captures_ad AFTER DELETE ON captures BEGIN
            INSERT INTO captures_fts(captures_fts, rowid, window_title, ocr_text)
            VALUES ('delete', old.id, old.window_title, COALESCE(old.ocr_text, ''));
        END;

        CREATE TRIGGER IF NOT EXISTS captures_au AFTER UPDATE ON captures BEGIN
            INSERT INTO captures_fts(captures_fts, rowid, window_title, ocr_text)
            VALUES ('delete', old.id, old.window_title, COALESCE(old.ocr_text, ''));
            INSERT INTO captures_fts(rowid, window_title, ocr_text)
            VALUES (new.id, new.window_title, COALESCE(new.ocr_text, ''));
        END;

        CREATE TABLE IF NOT EXISTS capture_embeddings (
            capture_id INTEGER PRIMARY KEY REFERENCES captures(id) ON DELETE CASCADE,
            model_name TEXT NOT NULL,
            embedding  BLOB NOT NULL
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS vec_captures USING vec0(
            capture_id INTEGER PRIMARY KEY,
            embedding float[512] distance_metric=cosine
        );

        CREATE TABLE IF NOT EXISTS watched_folders (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            folder_path     TEXT NOT NULL UNIQUE,
            enabled         INTEGER NOT NULL DEFAULT 1,
            last_scanned_at TEXT
        );

        CREATE TABLE IF NOT EXISTS indexed_files (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            file_path   TEXT NOT NULL UNIQUE,
            file_type   TEXT NOT NULL,
            sha256      TEXT NOT NULL,
            modified_at TEXT NOT NULL,
            size_bytes  INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS file_chunks (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            file_id       INTEGER NOT NULL REFERENCES indexed_files(id) ON DELETE CASCADE,
            page_or_chunk INTEGER NOT NULL,
            content_text  TEXT NOT NULL,
            is_embedded   INTEGER NOT NULL DEFAULT 0
        );

        CREATE INDEX IF NOT EXISTS idx_file_chunks_file_id ON file_chunks(file_id);
        CREATE INDEX IF NOT EXISTS idx_file_chunks_is_embedded ON file_chunks(is_embedded, id DESC);

        CREATE VIRTUAL TABLE IF NOT EXISTS file_chunks_fts USING fts5(
            file_path,
            content_text
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS vec_file_chunks USING vec0(
            chunk_id INTEGER PRIMARY KEY,
            embedding float[512] distance_metric=cosine
        );

        CREATE TABLE IF NOT EXISTS workflows (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            trigger     TEXT NOT NULL UNIQUE,
            description TEXT NOT NULL,
            steps_json  TEXT NOT NULL,
            use_count   INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS clipboard_history (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            copied_at    TEXT NOT NULL,
            app_name     TEXT NOT NULL,
            content_text TEXT NOT NULL,
            pinned       INTEGER NOT NULL DEFAULT 0
        );

        CREATE INDEX IF NOT EXISTS idx_clipboard_copied_at ON clipboard_history(copied_at DESC);

        CREATE VIRTUAL TABLE IF NOT EXISTS clipboard_fts USING fts5(
            app_name,
            content_text,
            content='clipboard_history',
            content_rowid='id'
        );

        CREATE TRIGGER IF NOT EXISTS clipboard_ai AFTER INSERT ON clipboard_history BEGIN
            INSERT INTO clipboard_fts(rowid, app_name, content_text)
            VALUES (new.id, new.app_name, new.content_text);
        END;

        CREATE TRIGGER IF NOT EXISTS clipboard_ad AFTER DELETE ON clipboard_history BEGIN
            INSERT INTO clipboard_fts(clipboard_fts, rowid, app_name, content_text)
            VALUES ('delete', old.id, old.app_name, old.content_text);
        END;

        CREATE TRIGGER IF NOT EXISTS clipboard_au AFTER UPDATE ON clipboard_history BEGIN
            INSERT INTO clipboard_fts(clipboard_fts, rowid, app_name, content_text)
            VALUES ('delete', old.id, old.app_name, old.content_text);
            INSERT INTO clipboard_fts(rowid, app_name, content_text)
            VALUES (new.id, new.app_name, new.content_text);
        END;

        CREATE TABLE IF NOT EXISTS settings (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS snippets (
            id        INTEGER PRIMARY KEY AUTOINCREMENT,
            trigger   TEXT NOT NULL UNIQUE,
            title     TEXT NOT NULL,
            body      TEXT NOT NULL,
            tags      TEXT NOT NULL DEFAULT '',
            use_count INTEGER NOT NULL DEFAULT 0
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS snippets_fts USING fts5(
            trigger,
            title,
            body,
            tags,
            content='snippets',
            content_rowid='id'
        );

        CREATE TRIGGER IF NOT EXISTS snippets_ai AFTER INSERT ON snippets BEGIN
            INSERT INTO snippets_fts(rowid, trigger, title, body, tags)
            VALUES (new.id, new.trigger, new.title, new.body, new.tags);
        END;

        CREATE TRIGGER IF NOT EXISTS snippets_ad AFTER DELETE ON snippets BEGIN
            INSERT INTO snippets_fts(snippets_fts, rowid, trigger, title, body, tags)
            VALUES ('delete', old.id, old.trigger, old.title, old.body, old.tags);
        END;

        CREATE TRIGGER IF NOT EXISTS snippets_au AFTER UPDATE ON snippets BEGIN
            INSERT INTO snippets_fts(snippets_fts, rowid, trigger, title, body, tags)
            VALUES ('delete', old.id, old.trigger, old.title, old.body, old.tags);
            INSERT INTO snippets_fts(rowid, trigger, title, body, tags)
            VALUES (new.id, new.trigger, new.title, new.body, new.tags);
        END;

        CREATE TABLE IF NOT EXISTS plugin_trust (
            plugin_id TEXT PRIMARY KEY,
            trusted   INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS workspaces (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            name        TEXT NOT NULL UNIQUE,
            layout_json TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS bookmarks (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            browser     TEXT NOT NULL,
            folder_path TEXT NOT NULL,
            title       TEXT NOT NULL,
            url         TEXT NOT NULL
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS bookmarks_fts USING fts5(
            browser,
            folder_path,
            title,
            url,
            content='bookmarks',
            content_rowid='id'
        );

        CREATE TRIGGER IF NOT EXISTS bookmarks_ai AFTER INSERT ON bookmarks BEGIN
            INSERT INTO bookmarks_fts(rowid, browser, folder_path, title, url)
            VALUES (new.id, new.browser, new.folder_path, new.title, new.url);
        END;

        CREATE TRIGGER IF NOT EXISTS bookmarks_ad AFTER DELETE ON bookmarks BEGIN
            INSERT INTO bookmarks_fts(bookmarks_fts, rowid, browser, folder_path, title, url)
            VALUES ('delete', old.id, old.browser, old.folder_path, old.title, old.url);
        END;

        CREATE TRIGGER IF NOT EXISTS bookmarks_au AFTER UPDATE ON bookmarks BEGIN
            INSERT INTO bookmarks_fts(bookmarks_fts, rowid, browser, folder_path, title, url)
            VALUES ('delete', old.id, old.browser, old.folder_path, old.title, old.url);
            INSERT INTO bookmarks_fts(rowid, browser, folder_path, title, url)
            VALUES (new.id, new.browser, new.folder_path, new.title, new.url);
        END;
        ",
    )
    .map_err(|e| format!("Failed to initialize database schema: {e}"))?;

    seed_default_aliases(&conn)?;
    seed_default_privacy_rules(&conn)?;
    seed_default_workflows(&conn)?;
    seed_default_settings(&conn)?;
    Ok(conn)
}

fn seed_default_aliases(conn: &Connection) -> Result<(), String> {
    let existing_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM app_aliases", [], |row| row.get(0))
        .map_err(|e| format!("Failed to check app_aliases seed state: {e}"))?;

    if existing_count > 0 {
        return Ok(());
    }

    let defaults = [
        ("whatsapp", "web_app", "https://web.whatsapp.com", "WhatsApp"),
        ("wa", "web_app", "https://web.whatsapp.com", "WhatsApp"),
        ("youtube", "web_app", "https://www.youtube.com", "YouTube"),
        ("yt", "web_app", "https://www.youtube.com", "YouTube"),
        ("gmail", "web_app", "https://mail.google.com", "Gmail"),
        ("mail", "web_app", "https://mail.google.com", "Gmail"),
        ("chatgpt", "web_app", "https://chatgpt.com", "ChatGPT"),
    ];

    for (trigger, launch_type, target, window_hint) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO app_aliases (trigger, launch_type, target, window_hint)
             VALUES (?1, ?2, ?3, ?4)",
            params![trigger, launch_type, target, window_hint],
        )
        .map_err(|e| format!("Failed to seed alias '{trigger}': {e}"))?;
    }

    Ok(())
}

fn seed_default_privacy_rules(conn: &Connection) -> Result<(), String> {
    let existing_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM privacy_rules", [], |row| row.get(0))
        .map_err(|e| format!("Failed to check privacy_rules seed state: {e}"))?;

    if existing_count > 0 {
        return Ok(());
    }

    let defaults = [
        ("process", "1password.exe"),
        ("process", "bitwarden.exe"),
        ("process", "keepass.exe"),
        (
            "regex",
            "(?i)(incognito|inprivate|private browsing|password|sign in)",
        ),
    ];

    for (rule_type, pattern) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO privacy_rules (rule_type, pattern)
             VALUES (?1, ?2)",
            params![rule_type, pattern],
        )
        .map_err(|e| format!("Failed to seed privacy rule '{pattern}': {e}"))?;
    }

    Ok(())
}

fn seed_default_workflows(conn: &Connection) -> Result<(), String> {
    let existing_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM workflows", [], |row| row.get(0))
        .map_err(|e| format!("Failed to check workflows seed state: {e}"))?;

    if existing_count > 0 {
        return Ok(());
    }

    let defaults = [
        (
            "dev mode",
            "Open GitHub, launch VS Code, and set volume to 35%",
            r#"[{"type":"web_app","target":"https://github.com","hint":"GitHub"},{"type":"exe","target":"code","hint":"Visual Studio Code"},{"type":"sys","action":"volume","value":35}]"#,
        ),
        (
            "focus mode",
            "Mute audio, open ChatGPT, and snap window left",
            r#"[{"type":"sys","action":"mute"},{"type":"web_app","target":"https://chatgpt.com","hint":"ChatGPT"},{"type":"sys","action":"snap_left"}]"#,
        ),
    ];

    for (trigger, description, steps_json) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO workflows (trigger, description, steps_json)
             VALUES (?1, ?2, ?3)",
            params![trigger, description, steps_json],
        )
        .map_err(|e| format!("Failed to seed workflow '{trigger}': {e}"))?;
    }

    Ok(())
}

fn seed_default_settings(conn: &Connection) -> Result<(), String> {
    let defaults = [
        ("auto_throttle_enabled", "true"),
        ("hotkey_launcher", "Ctrl+Shift+Space"),
        ("hotkey_voice", "Ctrl+Shift+V"),
        ("hotkey_snipper", "Ctrl+Shift+O"),
        ("auto_paste_snippets", "true"),
        ("llm_base_url", "http://127.0.0.1:11434/v1"),
        ("llm_model", "qwen2.5:3b"),
        ("rag_max_sources", "6"),
    ];
    for (k, v) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES (?1, ?2)",
            params![k, v],
        )
        .map_err(|e| format!("Failed to seed setting '{k}': {e}"))?;
    }
    Ok(())
}

pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| format!("Failed to read setting '{key}': {e}"))
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(|e| format!("Failed to save setting '{key}': {e}"))?;
    Ok(())
}

pub fn list_settings(conn: &Connection) -> Result<HashMap<String, String>, String> {
    let mut stmt = conn
        .prepare("SELECT key, value FROM settings ORDER BY key ASC")
        .map_err(|e| format!("Failed to prepare settings query: {e}"))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(|e| format!("Failed to query settings: {e}"))?;

    let mut map = HashMap::new();
    for item in rows {
        let (k, v) = item.map_err(|e| format!("Failed to read setting row: {e}"))?;
        map.insert(k, v);
    }
    Ok(map)
}

pub fn is_auto_throttle_enabled(conn: &Connection) -> bool {
    get_setting(conn, "auto_throttle_enabled")
        .ok()
        .flatten()
        .map(|v| v != "false" && v != "0")
        .unwrap_or(true)
}

pub fn list_app_aliases(conn: &Connection) -> Result<Vec<AppAlias>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, trigger, launch_type, target, window_hint, use_count
             FROM app_aliases
             ORDER BY trigger ASC",
        )
        .map_err(|e| format!("Failed to prepare app_aliases query: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(AppAlias {
                id: row.get(0)?,
                trigger: row.get(1)?,
                launch_type: row.get(2)?,
                target: row.get(3)?,
                window_hint: row.get(4)?,
                use_count: row.get(5)?,
            })
        })
        .map_err(|e| format!("Failed to query app_aliases: {e}"))?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("Failed to read app_alias row: {e}"))?);
    }
    Ok(out)
}

pub fn upsert_app_alias_full(
    conn: &Connection,
    trigger: &str,
    launch_type: &str,
    target: &str,
    window_hint: &str,
    use_count: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO app_aliases (trigger, launch_type, target, window_hint, use_count)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(trigger) DO UPDATE SET
            launch_type = excluded.launch_type,
            target      = excluded.target,
            window_hint = excluded.window_hint,
            use_count   = MAX(app_aliases.use_count, excluded.use_count)",
        params![trigger.trim().to_lowercase(), launch_type, target, window_hint, use_count],
    )
    .map_err(|e| format!("Failed to upsert app_alias '{trigger}': {e}"))?;
    Ok(())
}

pub fn upsert_privacy_rule(conn: &Connection, rule_type: &str, pattern: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO privacy_rules (rule_type, pattern)
         VALUES (?1, ?2)
         ON CONFLICT(pattern) DO UPDATE SET rule_type = excluded.rule_type",
        params![rule_type, pattern],
    )
    .map_err(|e| format!("Failed to upsert privacy_rule '{pattern}': {e}"))?;
    Ok(())
}

pub fn upsert_workflow_by_trigger(
    conn: &Connection,
    trigger: &str,
    description: &str,
    steps_json: &str,
    use_count: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO workflows (trigger, description, steps_json, use_count)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(trigger) DO UPDATE SET
            description = excluded.description,
            steps_json  = excluded.steps_json,
            use_count   = MAX(workflows.use_count, excluded.use_count)",
        params![trigger.trim().to_lowercase(), description, steps_json, use_count],
    )
    .map_err(|e| format!("Failed to upsert workflow '{trigger}': {e}"))?;
    Ok(())
}

pub fn import_watched_folder_config(
    conn: &Connection,
    folder_path: &str,
    enabled: bool,
) -> Result<(), String> {
    let trimmed = folder_path.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO watched_folders (folder_path, enabled)
         VALUES (?1, ?2)
         ON CONFLICT(folder_path) DO UPDATE SET enabled = excluded.enabled",
        params![trimmed, if enabled { 1 } else { 0 }],
    )
    .map_err(|e| format!("Failed to import watched folder '{trimmed}': {e}"))?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityAppCount {
    pub app_name: String,
    pub capture_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityWindowData {
    pub total_captures: i64,
    pub top_apps: Vec<ActivityAppCount>,
    pub visited_sources: Vec<String>,
    pub indexed_files: Vec<String>,
    pub ocr_highlights: Vec<String>,
    pub clipboard_highlights: Vec<String>,
}

/// Aggregates captures, source URLs/paths, modified files, and clipboard snippets inside `[start_ts, end_ts]`.
pub fn get_activity_window(
    conn: &Connection,
    start_ts: &str,
    end_ts: &str,
) -> Result<ActivityWindowData, String> {
    let total_captures: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM captures WHERE captured_at >= ?1 AND captured_at <= ?2",
            params![start_ts, end_ts],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let mut top_apps = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT app_name, COUNT(*) AS cnt
         FROM captures
         WHERE captured_at >= ?1 AND captured_at <= ?2
         GROUP BY app_name
         ORDER BY cnt DESC
         LIMIT 10",
    ) {
        if let Ok(rows) = stmt.query_map(params![start_ts, end_ts], |r| {
            Ok(ActivityAppCount {
                app_name: r.get(0)?,
                capture_count: r.get(1)?,
            })
        }) {
            for item in rows.flatten() {
                top_apps.push(item);
            }
        }
    }

    let mut visited_sources = Vec::new();
    let mut seen_sources = std::collections::HashSet::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(NULLIF(TRIM(source_path), ''), window_title) AS src
         FROM captures
         WHERE captured_at >= ?1 AND captured_at <= ?2
         ORDER BY captured_at DESC
         LIMIT 120",
    ) {
        if let Ok(rows) = stmt.query_map(params![start_ts, end_ts], |r| r.get::<_, String>(0)) {
            for src in rows.flatten() {
                let clean = src.trim().to_string();
                if !clean.is_empty() && seen_sources.insert(clean.to_lowercase()) {
                    visited_sources.push(clean);
                    if visited_sources.len() >= 25 {
                        break;
                    }
                }
            }
        }
    }

    let mut indexed_files = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT file_path
         FROM indexed_files
         WHERE modified_at >= ?1 AND modified_at <= ?2
         ORDER BY modified_at DESC
         LIMIT 20",
    ) {
        if let Ok(rows) = stmt.query_map(params![start_ts, end_ts], |r| r.get::<_, String>(0)) {
            for path in rows.flatten() {
                indexed_files.push(path);
            }
        }
    }

    let mut ocr_highlights = Vec::new();
    let mut seen_ocr = std::collections::HashSet::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT captured_at, app_name, window_title, COALESCE(ocr_text, '')
         FROM captures
         WHERE captured_at >= ?1 AND captured_at <= ?2
           AND LENGTH(TRIM(COALESCE(ocr_text, ''))) > 12
         ORDER BY captured_at DESC
         LIMIT 60",
    ) {
        if let Ok(rows) = stmt.query_map(params![start_ts, end_ts], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        }) {
            for (ts, app, title, ocr) in rows.flatten() {
                let compact: String = ocr
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(220)
                    .collect();
                let dedup_key: String = compact.chars().take(60).collect();
                if !compact.is_empty() && seen_ocr.insert(dedup_key.to_lowercase()) {
                    let time_short: String = ts.chars().take(19).collect();
                    ocr_highlights.push(format!("[{time_short} | {app} | {title}] {compact}"));
                    if ocr_highlights.len() >= 18 {
                        break;
                    }
                }
            }
        }
    }

    let mut clipboard_highlights = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT app_name, content_text
         FROM clipboard_history
         WHERE copied_at >= ?1 AND copied_at <= ?2
         ORDER BY copied_at DESC
         LIMIT 12",
    ) {
        if let Ok(rows) = stmt.query_map(params![start_ts, end_ts], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for (app, text) in rows.flatten() {
                let compact: String = text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(140)
                    .collect();
                if !compact.is_empty() {
                    clipboard_highlights.push(format!("[{app}] {compact}"));
                }
            }
        }
    }

    Ok(ActivityWindowData {
        total_captures,
        top_apps,
        visited_sources,
        indexed_files,
        ocr_highlights,
        clipboard_highlights,
    })
}

pub fn load_privacy_rules(conn: &Connection) -> Result<Vec<PrivacyRule>, String> {
    let mut stmt = conn
        .prepare("SELECT id, rule_type, pattern FROM privacy_rules ORDER BY id ASC")
        .map_err(|e| format!("Failed to prepare privacy_rules query: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok(PrivacyRule {
                id: row.get(0)?,
                rule_type: row.get(1)?,
                pattern: row.get(2)?,
            })
        })
        .map_err(|e| format!("Failed to query privacy_rules: {e}"))?;

    let mut rules = Vec::new();
    for row in rows {
        rules.push(row.map_err(|e| format!("Failed to read privacy_rule: {e}"))?);
    }
    Ok(rules)
}

pub fn get_latest_capture_dhash(conn: &Connection) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT dhash FROM captures WHERE dhash IS NOT NULL ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| format!("Failed to fetch latest capture dhash: {e}"))
}

#[allow(clippy::too_many_arguments)]
pub fn insert_capture(
    conn: &Connection,
    captured_at: &str,
    app_name: &str,
    window_title: &str,
    source_path: Option<&str>,
    image_path: &str,
    dhash: &str,
    ocr_text: &str,
) -> Result<i64, String> {
    conn.execute(
        "INSERT INTO captures (captured_at, app_name, window_title, source_path, image_path, dhash, ocr_text)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            captured_at,
            app_name,
            window_title,
            source_path,
            image_path,
            dhash,
            ocr_text
        ],
    )
    .map_err(|e| format!("Failed to insert capture row: {e}"))?;

    Ok(conn.last_insert_rowid())
}

pub fn count_unembedded_captures(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM captures WHERE is_embedded = 0",
        [],
        |row| row.get(0),
    )
    .map_err(|e| format!("Failed to count unembedded captures: {e}"))
}

pub fn get_unembedded_captures(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<(i64, String)>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, image_path FROM captures
             WHERE is_embedded = 0
             ORDER BY id DESC
             LIMIT ?1",
        )
        .map_err(|e| format!("Failed to prepare unembedded captures query: {e}"))?;

    let rows = stmt
        .query_map(params![limit.max(1) as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("Failed to query unembedded captures: {e}"))?;

    let mut items = Vec::new();
    for item in rows {
        items.push(item.map_err(|e| format!("Failed to read unembedded capture row: {e}"))?);
    }
    Ok(items)
}

pub fn save_capture_embedding(
    conn: &Connection,
    capture_id: i64,
    model_name: &str,
    embedding: &[f32],
) -> Result<(), String> {
    let emb_bytes: &[u8] = embedding.as_bytes();

    conn.execute(
        "INSERT OR REPLACE INTO capture_embeddings (capture_id, model_name, embedding)
         VALUES (?1, ?2, ?3)",
        params![capture_id, model_name, emb_bytes],
    )
    .map_err(|e| format!("Failed to insert capture_embeddings for {capture_id}: {e}"))?;

    conn.execute(
        "DELETE FROM vec_captures WHERE capture_id = ?1",
        params![capture_id],
    )
    .map_err(|e| format!("Failed to clear old vec_captures row {capture_id}: {e}"))?;

    conn.execute(
        "INSERT INTO vec_captures (capture_id, embedding) VALUES (?1, ?2)",
        params![capture_id, emb_bytes],
    )
    .map_err(|e| format!("Failed to insert vec_captures for {capture_id}: {e}"))?;

    conn.execute(
        "UPDATE captures SET is_embedded = 1 WHERE id = ?1",
        params![capture_id],
    )
    .map_err(|e| format!("Failed to mark capture {capture_id} embedded: {e}"))?;

    Ok(())
}

pub fn mark_capture_embedded_skipped(conn: &Connection, capture_id: i64) -> Result<(), String> {
    conn.execute(
        "UPDATE captures SET is_embedded = -1 WHERE id = ?1",
        params![capture_id],
    )
    .map_err(|e| format!("Failed to mark capture {capture_id} skipped: {e}"))?;
    Ok(())
}

// =============================================================================
// Stage 6: Watched Folders & File Chunk Persistence
// =============================================================================

pub fn normalize_folder_path(raw: &str) -> String {
    let trimmed = raw.trim().replace('/', "\\");
    if trimmed.len() > 3 {
        trimmed.trim_end_matches('\\').to_string()
    } else {
        trimmed
    }
}

pub fn list_watched_folders(conn: &Connection) -> Result<Vec<WatchedFolderInfo>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, folder_path, enabled, last_scanned_at
             FROM watched_folders
             ORDER BY id ASC",
        )
        .map_err(|e| format!("Failed to prepare watched_folders query: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| format!("Failed to query watched_folders: {e}"))?;

    let mut folders = Vec::new();
    for item in rows {
        let (id, folder_path, enabled, last_scanned_at) =
            item.map_err(|e| format!("Failed to read watched_folders row: {e}"))?;
        let file_count = count_indexed_files_under_folder(conn, &folder_path)?;
        folders.push(WatchedFolderInfo {
            id,
            folder_path,
            enabled,
            last_scanned_at,
            file_count,
        });
    }
    Ok(folders)
}

pub fn list_enabled_watched_folder_paths(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT folder_path FROM watched_folders WHERE enabled = 1 ORDER BY id ASC")
        .map_err(|e| format!("Failed to prepare enabled watched_folders query: {e}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| format!("Failed to read enabled watched_folders: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| format!("Failed to collect folder path: {e}"))?);
    }
    Ok(out)
}

fn count_indexed_files_under_folder(conn: &Connection, folder_path: &str) -> Result<i64, String> {
    let prefix = if folder_path.ends_with('\\') {
        folder_path.to_string()
    } else {
        format!("{folder_path}\\")
    };
    let like_pattern = format!("{prefix}%");
    conn.query_row(
        "SELECT COUNT(*) FROM indexed_files
         WHERE LOWER(file_path) LIKE LOWER(?1)
            OR LOWER(file_path) = LOWER(?2)",
        params![like_pattern, folder_path],
        |row| row.get(0),
    )
    .map_err(|e| format!("Failed to count indexed files for '{folder_path}': {e}"))
}

pub fn add_watched_folder(conn: &Connection, folder_path: &str) -> Result<WatchedFolderInfo, String> {
    let normalized = normalize_folder_path(folder_path);
    if normalized.is_empty() {
        return Err("Folder path cannot be empty".to_string());
    }
    if !Path::new(&normalized).is_dir() {
        return Err(format!("Directory does not exist: {normalized}"));
    }

    conn.execute(
        "INSERT OR IGNORE INTO watched_folders (folder_path, enabled) VALUES (?1, 1)",
        params![normalized],
    )
    .map_err(|e| format!("Failed to add watched folder '{normalized}': {e}"))?;

    let (id, enabled, last_scanned_at) = conn
        .query_row(
            "SELECT id, enabled, last_scanned_at FROM watched_folders WHERE folder_path = ?1",
            params![normalized],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)? != 0,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .map_err(|e| format!("Failed to load watched folder '{normalized}': {e}"))?;

    let file_count = count_indexed_files_under_folder(conn, &normalized)?;
    Ok(WatchedFolderInfo {
        id,
        folder_path: normalized,
        enabled,
        last_scanned_at,
        file_count,
    })
}

pub fn set_watched_folder_enabled(
    conn: &Connection,
    id: i64,
    enabled: bool,
) -> Result<(), String> {
    conn.execute(
        "UPDATE watched_folders SET enabled = ?1 WHERE id = ?2",
        params![if enabled { 1 } else { 0 }, id],
    )
    .map_err(|e| format!("Failed to update watched folder {id}: {e}"))?;
    Ok(())
}

pub fn remove_watched_folder(conn: &Connection, id: i64) -> Result<(), String> {
    let folder_opt: Option<String> = conn
        .query_row(
            "SELECT folder_path FROM watched_folders WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("Failed to look up watched folder {id}: {e}"))?;

    conn.execute("DELETE FROM watched_folders WHERE id = ?1", params![id])
        .map_err(|e| format!("Failed to delete watched folder {id}: {e}"))?;

    if let Some(folder_path) = folder_opt {
        let remaining = list_enabled_watched_folder_paths(conn).unwrap_or_default();
        let all_folders: Vec<String> = list_watched_folders(conn)?
            .into_iter()
            .map(|f| f.folder_path)
            .collect();
        let _ = remaining;

        let prefix = if folder_path.ends_with('\\') {
            folder_path.clone()
        } else {
            format!("{folder_path}\\")
        };
        let mut stmt = conn
            .prepare("SELECT file_path FROM indexed_files WHERE LOWER(file_path) LIKE LOWER(?1)")
            .map_err(|e| format!("Failed to query files for removed folder: {e}"))?;
        let paths = stmt
            .query_map(params![format!("{prefix}%")], |row| row.get::<_, String>(0))
            .map_err(|e| format!("Failed to iterate files for removed folder: {e}"))?;

        let mut to_remove = Vec::new();
        for p in paths {
            let fp = p.map_err(|e| format!("Failed to read file_path: {e}"))?;
            let still_covered = all_folders.iter().any(|other| {
                let other_prefix = if other.ends_with('\\') {
                    other.to_lowercase()
                } else {
                    format!("{}\\", other.to_lowercase())
                };
                fp.to_lowercase().starts_with(&other_prefix)
            });
            if !still_covered {
                to_remove.push(fp);
            }
        }
        drop(stmt);

        for fp in to_remove {
            delete_indexed_file_by_path(conn, &fp)?;
        }
    }

    Ok(())
}

pub fn update_folder_last_scanned(conn: &Connection, folder_path: &str) -> Result<(), String> {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE watched_folders SET last_scanned_at = ?1 WHERE LOWER(folder_path) = LOWER(?2)",
        params![now, folder_path],
    )
    .map_err(|e| format!("Failed to update last_scanned_at for '{folder_path}': {e}"))?;
    Ok(())
}

pub fn get_indexed_file_sha256(conn: &Connection, file_path: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT sha256 FROM indexed_files WHERE file_path = ?1",
        params![file_path],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| format!("Failed to look up indexed file hash: {e}"))
}

pub fn list_indexed_files_under_folder(
    conn: &Connection,
    folder_path: &str,
) -> Result<Vec<String>, String> {
    let prefix = if folder_path.ends_with('\\') {
        folder_path.to_string()
    } else {
        format!("{folder_path}\\")
    };
    let mut stmt = conn
        .prepare("SELECT file_path FROM indexed_files WHERE LOWER(file_path) LIKE LOWER(?1)")
        .map_err(|e| format!("Failed to prepare folder file list query: {e}"))?;
    let rows = stmt
        .query_map(params![format!("{prefix}%")], |row| row.get::<_, String>(0))
        .map_err(|e| format!("Failed to list indexed files under '{folder_path}': {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| format!("Failed to read indexed file path: {e}"))?);
    }
    Ok(out)
}

pub fn delete_indexed_file_by_path(conn: &Connection, file_path: &str) -> Result<(), String> {
    let file_id_opt: Option<i64> = conn
        .query_row(
            "SELECT id FROM indexed_files WHERE file_path = ?1",
            params![file_path],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("Failed to find indexed file '{file_path}': {e}"))?;

    let Some(file_id) = file_id_opt else {
        return Ok(());
    };

    delete_chunks_for_file_id(conn, file_id)?;

    conn.execute("DELETE FROM indexed_files WHERE id = ?1", params![file_id])
        .map_err(|e| format!("Failed to delete indexed_files row {file_id}: {e}"))?;

    Ok(())
}

fn delete_chunks_for_file_id(conn: &Connection, file_id: i64) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT id FROM file_chunks WHERE file_id = ?1")
        .map_err(|e| format!("Failed to query file_chunks for file {file_id}: {e}"))?;
    let rows = stmt
        .query_map(params![file_id], |row| row.get::<_, i64>(0))
        .map_err(|e| format!("Failed to read file_chunk ids: {e}"))?;
    let mut chunk_ids = Vec::new();
    for r in rows {
        chunk_ids.push(r.map_err(|e| format!("Failed to collect chunk id: {e}"))?);
    }
    drop(stmt);

    for chunk_id in chunk_ids {
        let _ = conn.execute(
            "DELETE FROM vec_file_chunks WHERE chunk_id = ?1",
            params![chunk_id],
        );
        let _ = conn.execute(
            "DELETE FROM file_chunks_fts WHERE rowid = ?1",
            params![chunk_id],
        );
    }

    conn.execute("DELETE FROM file_chunks WHERE file_id = ?1", params![file_id])
        .map_err(|e| format!("Failed to delete file_chunks for file {file_id}: {e}"))?;

    Ok(())
}

pub fn upsert_indexed_file_chunks(
    conn: &Connection,
    file_path: &str,
    file_type: &str,
    sha256: &str,
    modified_at: &str,
    size_bytes: i64,
    chunks: &[(i64, String)],
) -> Result<i64, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("Failed to start transaction for '{file_path}': {e}"))?;

    if let Some(existing_id) = tx
        .query_row(
            "SELECT id FROM indexed_files WHERE file_path = ?1",
            params![file_path],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| format!("Failed to query existing indexed_file: {e}"))?
    {
        delete_chunks_for_file_id(&tx, existing_id)?;
        tx.execute("DELETE FROM indexed_files WHERE id = ?1", params![existing_id])
            .map_err(|e| format!("Failed to delete stale indexed_file {existing_id}: {e}"))?;
    }

    tx.execute(
        "INSERT INTO indexed_files (file_path, file_type, sha256, modified_at, size_bytes)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![file_path, file_type, sha256, modified_at, size_bytes],
    )
    .map_err(|e| format!("Failed to insert indexed_file '{file_path}': {e}"))?;

    let file_id = tx.last_insert_rowid();

    for (page_or_chunk, content_text) in chunks {
        tx.execute(
            "INSERT INTO file_chunks (file_id, page_or_chunk, content_text, is_embedded)
             VALUES (?1, ?2, ?3, 0)",
            params![file_id, page_or_chunk, content_text],
        )
        .map_err(|e| format!("Failed to insert file_chunk for '{file_path}': {e}"))?;

        let chunk_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO file_chunks_fts (rowid, file_path, content_text)
             VALUES (?1, ?2, ?3)",
            params![chunk_id, file_path, content_text],
        )
        .map_err(|e| format!("Failed to insert file_chunks_fts for '{file_path}': {e}"))?;
    }

    tx.commit()
        .map_err(|e| format!("Failed to commit indexed file '{file_path}': {e}"))?;

    Ok(file_id)
}

pub fn count_unembedded_file_chunks(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM file_chunks WHERE is_embedded = 0",
        [],
        |row| row.get(0),
    )
    .map_err(|e| format!("Failed to count unembedded file chunks: {e}"))
}

pub fn get_unembedded_file_chunks(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<UnembeddedFileChunk>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT fc.id, f.file_path, f.file_type, fc.content_text
             FROM file_chunks fc
             JOIN indexed_files f ON f.id = fc.file_id
             WHERE fc.is_embedded = 0
             ORDER BY fc.id DESC
             LIMIT ?1",
        )
        .map_err(|e| format!("Failed to prepare unembedded file_chunks query: {e}"))?;

    let rows = stmt
        .query_map(params![limit.max(1) as i64], |row| {
            Ok(UnembeddedFileChunk {
                chunk_id: row.get(0)?,
                file_path: row.get(1)?,
                file_type: row.get(2)?,
                content_text: row.get(3)?,
            })
        })
        .map_err(|e| format!("Failed to query unembedded file_chunks: {e}"))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| format!("Failed to read unembedded file_chunk: {e}"))?);
    }
    Ok(out)
}

pub fn save_file_chunk_embedding(
    conn: &Connection,
    chunk_id: i64,
    embedding: &[f32],
) -> Result<(), String> {
    let emb_bytes: &[u8] = embedding.as_bytes();

    conn.execute(
        "DELETE FROM vec_file_chunks WHERE chunk_id = ?1",
        params![chunk_id],
    )
    .map_err(|e| format!("Failed to clear old vec_file_chunks row {chunk_id}: {e}"))?;

    conn.execute(
        "INSERT INTO vec_file_chunks (chunk_id, embedding) VALUES (?1, ?2)",
        params![chunk_id, emb_bytes],
    )
    .map_err(|e| format!("Failed to insert vec_file_chunks for {chunk_id}: {e}"))?;

    conn.execute(
        "UPDATE file_chunks SET is_embedded = 1 WHERE id = ?1",
        params![chunk_id],
    )
    .map_err(|e| format!("Failed to mark file_chunk {chunk_id} embedded: {e}"))?;

    Ok(())
}

pub fn mark_file_chunk_embedded_skipped(conn: &Connection, chunk_id: i64) -> Result<(), String> {
    conn.execute(
        "UPDATE file_chunks SET is_embedded = -1 WHERE id = ?1",
        params![chunk_id],
    )
    .map_err(|e| format!("Failed to mark file_chunk {chunk_id} skipped: {e}"))?;
    Ok(())
}

pub fn get_index_stats(conn: &Connection, models_ready: bool) -> Result<IndexStats, String> {
    let captures_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM captures", [], |r| r.get(0))
        .unwrap_or(0);
    let captures_embedded_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM captures WHERE is_embedded = 1",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let indexed_files_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM indexed_files", [], |r| r.get(0))
        .unwrap_or(0);
    let file_chunks_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM file_chunks", [], |r| r.get(0))
        .unwrap_or(0);
    let file_chunks_embedded_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_chunks WHERE is_embedded = 1",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let clipboard_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM clipboard_history", [], |r| r.get(0))
        .unwrap_or(0);
    let workflows_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM workflows", [], |r| r.get(0))
        .unwrap_or(0);

    Ok(IndexStats {
        captures_count,
        captures_embedded_count,
        indexed_files_count,
        file_chunks_count,
        file_chunks_embedded_count,
        clipboard_count,
        workflows_count,
        models_ready,
    })
}

// =============================================================================
// Stage 7: Workflows & Privacy-Aware Clipboard History
// =============================================================================

pub fn list_workflows(conn: &Connection) -> Result<Vec<Workflow>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, trigger, description, steps_json, use_count
             FROM workflows
             ORDER BY use_count DESC, trigger ASC",
        )
        .map_err(|e| format!("Failed to prepare workflows query: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok(Workflow {
                id: row.get(0)?,
                trigger: row.get(1)?,
                description: row.get(2)?,
                steps_json: row.get(3)?,
                use_count: row.get(4)?,
            })
        })
        .map_err(|e| format!("Failed to query workflows: {e}"))?;

    let mut items = Vec::new();
    for item in rows {
        items.push(item.map_err(|e| format!("Failed to read workflow row: {e}"))?);
    }
    Ok(items)
}

pub fn find_workflow_by_trigger(conn: &Connection, trigger: &str) -> Result<Option<Workflow>, String> {
    conn.query_row(
        "SELECT id, trigger, description, steps_json, use_count
         FROM workflows
         WHERE LOWER(trigger) = LOWER(?1)
         LIMIT 1",
        params![trigger],
        |row| {
            Ok(Workflow {
                id: row.get(0)?,
                trigger: row.get(1)?,
                description: row.get(2)?,
                steps_json: row.get(3)?,
                use_count: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(|e| format!("Failed to query workflow '{trigger}': {e}"))
}

pub fn query_workflow_suggestions(conn: &Connection, prefix: &str) -> Result<Vec<Workflow>, String> {
    let clean = prefix.trim();
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    let prefix_pat = format!("{clean}%");
    let contains_pat = format!("%{clean}%");
    let mut stmt = conn
        .prepare(
            "SELECT id, trigger, description, steps_json, use_count
             FROM workflows
             WHERE LOWER(trigger) LIKE LOWER(?1)
                OR LOWER(description) LIKE LOWER(?2)
             ORDER BY
                CASE WHEN LOWER(trigger) = LOWER(?3) THEN 0
                     WHEN LOWER(trigger) LIKE LOWER(?1) THEN 1
                     ELSE 2 END,
                use_count DESC,
                trigger ASC
             LIMIT 4",
        )
        .map_err(|e| format!("Failed to prepare workflow suggestions query: {e}"))?;

    let rows = stmt
        .query_map(params![prefix_pat, contains_pat, clean], |row| {
            Ok(Workflow {
                id: row.get(0)?,
                trigger: row.get(1)?,
                description: row.get(2)?,
                steps_json: row.get(3)?,
                use_count: row.get(4)?,
            })
        })
        .map_err(|e| format!("Failed to query workflow suggestions: {e}"))?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| format!("Failed to read workflow suggestion: {e}"))?);
    }
    Ok(out)
}

pub fn upsert_workflow(
    conn: &Connection,
    id: Option<i64>,
    trigger: &str,
    description: &str,
    steps_json: &str,
) -> Result<Workflow, String> {
    let trigger = trigger.trim().to_lowercase();
    let description = description.trim().to_string();
    if trigger.is_empty() {
        return Err("Workflow trigger cannot be empty".to_string());
    }

    if let Some(existing_id) = id {
        conn.execute(
            "UPDATE workflows SET trigger = ?1, description = ?2, steps_json = ?3 WHERE id = ?4",
            params![trigger, description, steps_json, existing_id],
        )
        .map_err(|e| format!("Failed to update workflow '{trigger}': {e}"))?;
    } else {
        conn.execute(
            "INSERT INTO workflows (trigger, description, steps_json)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(trigger) DO UPDATE SET
               description = excluded.description,
               steps_json = excluded.steps_json",
            params![trigger, description, steps_json],
        )
        .map_err(|e| format!("Failed to save workflow '{trigger}': {e}"))?;
    }

    find_workflow_by_trigger(conn, &trigger)?
        .ok_or_else(|| "Saved workflow could not be reloaded".to_string())
}

pub fn delete_workflow(conn: &Connection, id: i64) -> Result<(), String> {
    conn.execute("DELETE FROM workflows WHERE id = ?1", params![id])
        .map_err(|e| format!("Failed to delete workflow {id}: {e}"))?;
    Ok(())
}

pub fn increment_workflow_use_count(conn: &Connection, id: i64) -> Result<(), String> {
    conn.execute(
        "UPDATE workflows SET use_count = use_count + 1 WHERE id = ?1",
        params![id],
    )
    .map_err(|e| format!("Failed to update workflow use_count: {e}"))?;
    Ok(())
}

pub fn get_latest_clipboard_text(conn: &Connection) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT content_text FROM clipboard_history ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| format!("Failed to fetch latest clipboard entry: {e}"))
}

pub fn insert_clipboard_entry(
    conn: &Connection,
    copied_at: &str,
    app_name: &str,
    content_text: &str,
) -> Result<i64, String> {
    conn.execute(
        "INSERT INTO clipboard_history (copied_at, app_name, content_text)
         VALUES (?1, ?2, ?3)",
        params![copied_at, app_name, content_text],
    )
    .map_err(|e| format!("Failed to insert clipboard_history row: {e}"))?;
    Ok(conn.last_insert_rowid())
}

pub fn prune_clipboard_history(
    conn: &Connection,
    max_days: i64,
    max_rows: usize,
) -> Result<usize, String> {
    let cutoff = (Utc::now() - Duration::days(max_days.max(1))).to_rfc3339();
    let expired = conn
        .execute(
            "DELETE FROM clipboard_history WHERE pinned = 0 AND copied_at < ?1",
            params![cutoff],
        )
        .map_err(|e| format!("Failed to prune expired clipboard entries: {e}"))?;

    let unpinned_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM clipboard_history WHERE pinned = 0",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let keep = max_rows as i64;
    let overflow = if unpinned_count > keep {
        conn.execute(
            "DELETE FROM clipboard_history
             WHERE id IN (
                 SELECT id FROM clipboard_history
                 WHERE pinned = 0
                 ORDER BY id ASC
                 LIMIT ?1
             )",
            params![unpinned_count - keep],
        )
        .map_err(|e| format!("Failed to prune excess clipboard entries: {e}"))?
    } else {
        0
    };

    Ok(expired + overflow)
}

pub fn clear_clipboard_history(conn: &Connection, include_pinned: bool) -> Result<usize, String> {
    let sql = if include_pinned {
        "DELETE FROM clipboard_history"
    } else {
        "DELETE FROM clipboard_history WHERE pinned = 0"
    };
    conn.execute(sql, [])
        .map_err(|e| format!("Failed to clear clipboard history: {e}"))
}

pub fn wipe_all_memory(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT id, image_path FROM captures")
        .map_err(|e| format!("Failed to query captures for wipe: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("Failed to collect captures for wipe: {e}"))?;
    let mut targets = Vec::new();
    for r in rows {
        targets.push(r.map_err(|e| format!("Failed to read capture target: {e}"))?);
    }
    drop(stmt);

    let _ = delete_capture_targets(conn, targets)?;
    let _ = clear_clipboard_history(conn, false)?;
    Ok(())
}

// =============================================================================
// Stage 11: Smart Snippets & Plugin Trust
// =============================================================================

pub fn is_auto_paste_snippets_enabled(conn: &Connection) -> bool {
    get_setting(conn, "auto_paste_snippets")
        .ok()
        .flatten()
        .map(|v| v != "false" && v != "0")
        .unwrap_or(true)
}

pub fn list_snippets(conn: &Connection) -> Result<Vec<SnippetRecord>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, trigger, title, body, tags, use_count
             FROM snippets
             ORDER BY use_count DESC, trigger ASC",
        )
        .map_err(|e| format!("Failed to prepare snippets query: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(SnippetRecord {
                id: row.get(0)?,
                trigger: row.get(1)?,
                title: row.get(2)?,
                body: row.get(3)?,
                tags: row.get(4)?,
                use_count: row.get(5)?,
            })
        })
        .map_err(|e| format!("Failed to query snippets: {e}"))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| format!("Failed to read snippet row: {e}"))?);
    }
    Ok(out)
}

pub fn find_snippet_by_trigger(
    conn: &Connection,
    trigger: &str,
) -> Result<Option<SnippetRecord>, String> {
    let clean = trigger.trim().trim_start_matches('!').to_lowercase();
    if clean.is_empty() {
        return Ok(None);
    }
    conn.query_row(
        "SELECT id, trigger, title, body, tags, use_count
         FROM snippets
         WHERE LOWER(trigger) = ?1
         LIMIT 1",
        params![clean],
        |row| {
            Ok(SnippetRecord {
                id: row.get(0)?,
                trigger: row.get(1)?,
                title: row.get(2)?,
                body: row.get(3)?,
                tags: row.get(4)?,
                use_count: row.get(5)?,
            })
        },
    )
    .optional()
    .map_err(|e| format!("Failed to lookup snippet '{clean}': {e}"))
}

pub fn query_snippet_suggestions(
    conn: &Connection,
    prefix: &str,
) -> Result<Vec<SnippetRecord>, String> {
    let clean = prefix.trim().trim_start_matches('!').to_lowercase();
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    let pattern = format!("{clean}%");
    let mut stmt = conn
        .prepare(
            "SELECT id, trigger, title, body, tags, use_count
             FROM snippets
             WHERE LOWER(trigger) LIKE ?1
             ORDER BY use_count DESC, LENGTH(trigger) ASC
             LIMIT 5",
        )
        .map_err(|e| format!("Failed to prepare snippet suggestions: {e}"))?;
    let rows = stmt
        .query_map(params![pattern], |row| {
            Ok(SnippetRecord {
                id: row.get(0)?,
                trigger: row.get(1)?,
                title: row.get(2)?,
                body: row.get(3)?,
                tags: row.get(4)?,
                use_count: row.get(5)?,
            })
        })
        .map_err(|e| format!("Failed to query snippet suggestions: {e}"))?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| format!("Failed to read snippet suggestion: {e}"))?);
    }
    Ok(out)
}

pub fn upsert_snippet(
    conn: &Connection,
    id: Option<i64>,
    trigger: &str,
    title: &str,
    body: &str,
    tags: &str,
) -> Result<SnippetRecord, String> {
    let clean_trigger = trigger.trim().trim_start_matches('!').to_lowercase();
    if clean_trigger.is_empty() || clean_trigger.contains(char::is_whitespace) {
        return Err("Snippet trigger must be a single non-empty keyword (no spaces).".to_string());
    }
    if body.is_empty() {
        return Err("Snippet body cannot be empty.".to_string());
    }
    let clean_title = if title.trim().is_empty() {
        clean_trigger.clone()
    } else {
        title.trim().to_string()
    };

    match id {
        Some(existing_id) => {
            conn.execute(
                "UPDATE snippets SET trigger = ?1, title = ?2, body = ?3, tags = ?4 WHERE id = ?5",
                params![clean_trigger, clean_title, body, tags.trim(), existing_id],
            )
            .map_err(|e| format!("Failed to update snippet '{clean_trigger}': {e}"))?;
            conn.query_row(
                "SELECT id, trigger, title, body, tags, use_count FROM snippets WHERE id = ?1",
                params![existing_id],
                |row| {
                    Ok(SnippetRecord {
                        id: row.get(0)?,
                        trigger: row.get(1)?,
                        title: row.get(2)?,
                        body: row.get(3)?,
                        tags: row.get(4)?,
                        use_count: row.get(5)?,
                    })
                },
            )
            .map_err(|e| format!("Failed to reload updated snippet: {e}"))
        }
        None => {
            conn.execute(
                "INSERT INTO snippets (trigger, title, body, tags)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(trigger) DO UPDATE SET
                    title = excluded.title,
                    body  = excluded.body,
                    tags  = excluded.tags",
                params![clean_trigger, clean_title, body, tags.trim()],
            )
            .map_err(|e| format!("Failed to save snippet '{clean_trigger}': {e}"))?;

            find_snippet_by_trigger(conn, &clean_trigger)?
                .ok_or_else(|| "Snippet was saved but could not be reloaded.".to_string())
        }
    }
}

pub fn delete_snippet(conn: &Connection, id: i64) -> Result<(), String> {
    conn.execute("DELETE FROM snippets WHERE id = ?1", params![id])
        .map_err(|e| format!("Failed to delete snippet {id}: {e}"))?;
    Ok(())
}

pub fn increment_snippet_use_count(conn: &Connection, id: i64) -> Result<(), String> {
    conn.execute(
        "UPDATE snippets SET use_count = use_count + 1 WHERE id = ?1",
        params![id],
    )
    .map_err(|e| format!("Failed to increment snippet {id} use_count: {e}"))?;
    Ok(())
}

pub fn search_snippets_fts(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<MemorySearchHit>, String> {
    let clamped = limit.clamp(1, 50) as i64;
    if query.trim().is_empty() {
        let mut stmt = conn
            .prepare(
                "SELECT id, trigger, title, body, tags
                 FROM snippets
                 ORDER BY use_count DESC, id DESC
                 LIMIT ?1",
            )
            .map_err(|e| format!("Failed to prepare recent snippets query: {e}"))?;
        let rows = stmt
            .query_map(params![clamped], |row| {
                let trigger: String = row.get(1)?;
                let title: String = row.get(2)?;
                let body: String = row.get(3)?;
                let preview: String = body.chars().take(160).collect();
                Ok(MemorySearchHit {
                    id: row.get(0)?,
                    result_kind: "snippet".to_string(),
                    captured_at: String::new(),
                    app_name: format!("!{trigger}"),
                    window_title: title,
                    source_path: Some(trigger),
                    image_path: String::new(),
                    file_path: None,
                    file_type: None,
                    page_number: None,
                    ocr_text: body,
                    snippet: preview,
                    match_source: "snippet".to_string(),
                    score: 1.0,
                })
            })
            .map_err(|e| format!("Failed to query snippets: {e}"))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(|e| format!("Failed to read snippet row: {e}"))?);
        }
        return Ok(out);
    }

    let Some(fts_query) = build_fts_query(query) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn
        .prepare(
            "SELECT
                s.id,
                s.trigger,
                s.title,
                s.body,
                snippet(snippets_fts, -1, char(0xE000), char(0xE001), '...', 20)
             FROM snippets_fts
             JOIN snippets s ON s.id = snippets_fts.rowid
             WHERE snippets_fts MATCH ?1
             ORDER BY bm25(snippets_fts) ASC, s.use_count DESC
             LIMIT ?2",
        )
        .map_err(|e| format!("Failed to prepare snippets FTS5 query: {e}"))?;

    let rows = stmt
        .query_map(params![fts_query, clamped], |row| {
            let trigger: String = row.get(1)?;
            let title: String = row.get(2)?;
            let body: String = row.get(3)?;
            let snippet_txt: String = row.get(4)?;
            Ok(MemorySearchHit {
                id: row.get(0)?,
                result_kind: "snippet".to_string(),
                captured_at: String::new(),
                app_name: format!("!{trigger}"),
                window_title: title,
                source_path: Some(trigger),
                image_path: String::new(),
                file_path: None,
                file_type: None,
                page_number: None,
                ocr_text: body,
                snippet: snippet_txt,
                match_source: "snippet".to_string(),
                score: 1.0,
            })
        })
        .map_err(|e| format!("Failed to execute snippets FTS5 query: {e}"))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| format!("Failed to read snippet FTS hit: {e}"))?);
    }
    Ok(out)
}

pub fn list_plugin_trust(conn: &Connection) -> Result<HashMap<String, bool>, String> {
    let mut stmt = conn
        .prepare("SELECT plugin_id, trusted FROM plugin_trust")
        .map_err(|e| format!("Failed to prepare plugin_trust query: {e}"))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0)))
        .map_err(|e| format!("Failed to query plugin_trust: {e}"))?;
    let mut map = HashMap::new();
    for r in rows {
        let (id, trusted) = r.map_err(|e| format!("Failed to read plugin_trust row: {e}"))?;
        map.insert(id, trusted);
    }
    Ok(map)
}

pub fn set_plugin_trust(conn: &Connection, plugin_id: &str, trusted: bool) -> Result<(), String> {
    conn.execute(
        "INSERT INTO plugin_trust (plugin_id, trusted) VALUES (?1, ?2)
         ON CONFLICT(plugin_id) DO UPDATE SET trusted = excluded.trusted",
        params![plugin_id.trim(), if trusted { 1 } else { 0 }],
    )
    .map_err(|e| format!("Failed to set trust for plugin '{plugin_id}': {e}"))?;
    Ok(())
}

pub fn is_plugin_trusted(conn: &Connection, plugin_id: &str) -> bool {
    conn.query_row(
        "SELECT trusted FROM plugin_trust WHERE plugin_id = ?1",
        params![plugin_id.trim()],
        |r| r.get::<_, i64>(0),
    )
    .ok()
    .map(|v| v != 0)
    .unwrap_or(false)
}

// =============================================================================
// Stage 12: Window Workspaces & Local Browser Bookmarks
// =============================================================================

pub fn list_workspaces(conn: &Connection) -> Result<Vec<WorkspaceRecord>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, layout_json, updated_at
             FROM workspaces
             ORDER BY updated_at DESC, name ASC",
        )
        .map_err(|e| format!("Failed to prepare workspaces query: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(WorkspaceRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                layout_json: row.get(2)?,
                updated_at: row.get(3)?,
            })
        })
        .map_err(|e| format!("Failed to query workspaces: {e}"))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| format!("Failed to read workspace row: {e}"))?);
    }
    Ok(out)
}

pub fn find_workspace_by_name(
    conn: &Connection,
    name: &str,
) -> Result<Option<WorkspaceRecord>, String> {
    let clean = name.trim();
    if clean.is_empty() {
        return Ok(None);
    }
    conn.query_row(
        "SELECT id, name, layout_json, updated_at
         FROM workspaces
         WHERE LOWER(name) = LOWER(?1)
         LIMIT 1",
        params![clean],
        |row| {
            Ok(WorkspaceRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                layout_json: row.get(2)?,
                updated_at: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(|e| format!("Failed to find workspace '{clean}': {e}"))
}

pub fn upsert_workspace(
    conn: &Connection,
    name: &str,
    layout_json: &str,
) -> Result<WorkspaceRecord, String> {
    let clean = name.trim();
    if clean.is_empty() {
        return Err("Workspace name cannot be empty.".to_string());
    }
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO workspaces (name, layout_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(name) DO UPDATE SET
            layout_json = excluded.layout_json,
            updated_at  = excluded.updated_at",
        params![clean, layout_json, now],
    )
    .map_err(|e| format!("Failed to save workspace '{clean}': {e}"))?;

    find_workspace_by_name(conn, clean)?
        .ok_or_else(|| "Workspace was saved but could not be reloaded.".to_string())
}

pub fn rename_workspace(conn: &Connection, id: i64, new_name: &str) -> Result<(), String> {
    let clean = new_name.trim();
    if clean.is_empty() {
        return Err("New workspace name cannot be empty.".to_string());
    }
    conn.execute(
        "UPDATE workspaces SET name = ?1 WHERE id = ?2",
        params![clean, id],
    )
    .map_err(|e| format!("Failed to rename workspace {id}: {e}"))?;
    Ok(())
}

pub fn delete_workspace(conn: &Connection, id: i64) -> Result<(), String> {
    conn.execute("DELETE FROM workspaces WHERE id = ?1", params![id])
        .map_err(|e| format!("Failed to delete workspace {id}: {e}"))?;
    Ok(())
}

pub fn replace_bookmarks(conn: &Connection, entries: &[BookmarkEntry]) -> Result<usize, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("Failed to start bookmarks transaction: {e}"))?;
    tx.execute("DELETE FROM bookmarks", [])
        .map_err(|e| format!("Failed to clear bookmarks table: {e}"))?;

    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO bookmarks (browser, folder_path, title, url)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| format!("Failed to prepare bookmark insert: {e}"))?;
        for b in entries {
            stmt.execute(params![b.browser, b.folder_path, b.title, b.url])
                .map_err(|e| format!("Failed to insert bookmark '{}': {e}", b.title))?;
        }
    }

    tx.commit()
        .map_err(|e| format!("Failed to commit bookmarks cache: {e}"))?;
    Ok(entries.len())
}

pub fn search_bookmarks_fts(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<MemorySearchHit>, String> {
    let clamped = limit.clamp(1, 50) as i64;
    if query.trim().is_empty() {
        let mut stmt = conn
            .prepare(
                "SELECT id, browser, folder_path, title, url
                 FROM bookmarks
                 ORDER BY id ASC
                 LIMIT ?1",
            )
            .map_err(|e| format!("Failed to prepare bookmarks list query: {e}"))?;
        let rows = stmt
            .query_map(params![clamped], |row| {
                let browser: String = row.get(1)?;
                let folder_path: String = row.get(2)?;
                let title: String = row.get(3)?;
                let url: String = row.get(4)?;
                let snip = if folder_path.is_empty() {
                    url.clone()
                } else {
                    format!("{folder_path} · {url}")
                };
                Ok(MemorySearchHit {
                    id: row.get(0)?,
                    result_kind: "bookmark".to_string(),
                    captured_at: String::new(),
                    app_name: browser,
                    window_title: title,
                    source_path: Some(url.clone()),
                    image_path: String::new(),
                    file_path: None,
                    file_type: None,
                    page_number: None,
                    ocr_text: url,
                    snippet: snip,
                    match_source: "bookmark".to_string(),
                    score: 1.0,
                })
            })
            .map_err(|e| format!("Failed to query bookmarks: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("Failed to read bookmark row: {e}"))?);
        }
        return Ok(out);
    }

    let Some(fts_query) = build_fts_query(query) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn
        .prepare(
            "SELECT
                b.id,
                b.browser,
                b.folder_path,
                b.title,
                b.url,
                snippet(bookmarks_fts, -1, char(0xE000), char(0xE001), '...', 18)
             FROM bookmarks_fts
             JOIN bookmarks b ON b.id = bookmarks_fts.rowid
             WHERE bookmarks_fts MATCH ?1
             ORDER BY bm25(bookmarks_fts) ASC, b.id ASC
             LIMIT ?2",
        )
        .map_err(|e| format!("Failed to prepare bookmarks FTS5 query: {e}"))?;
    let rows = stmt
        .query_map(params![fts_query, clamped], |row| {
            let url: String = row.get(4)?;
            Ok(MemorySearchHit {
                id: row.get(0)?,
                result_kind: "bookmark".to_string(),
                captured_at: String::new(),
                app_name: row.get(1)?,
                window_title: row.get(3)?,
                source_path: Some(url.clone()),
                image_path: String::new(),
                file_path: None,
                file_type: None,
                page_number: None,
                ocr_text: url,
                snippet: row.get(5)?,
                match_source: "bookmark".to_string(),
                score: 1.0,
            })
        })
        .map_err(|e| format!("Failed to execute bookmarks FTS5 query: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| format!("Failed to read bookmark FTS hit: {e}"))?);
    }
    Ok(out)
}

pub fn list_recent_clipboard(conn: &Connection, limit: usize) -> Result<Vec<MemorySearchHit>, String> {
    let clamped = limit.clamp(1, 50) as i64;
    let mut stmt = conn
        .prepare(
            "SELECT id, copied_at, app_name, content_text
             FROM clipboard_history
             ORDER BY pinned DESC, id DESC
             LIMIT ?1",
        )
        .map_err(|e| format!("Failed to prepare recent clipboard query: {e}"))?;

    let rows = stmt
        .query_map(params![clamped], |row| {
            let content_text: String = row.get(3)?;
            let preview: String = content_text.chars().take(160).collect();
            let title_preview: String = content_text.lines().next().unwrap_or("").chars().take(60).collect();
            Ok(MemorySearchHit {
                id: row.get(0)?,
                result_kind: "clip".to_string(),
                captured_at: row.get(1)?,
                app_name: row.get(2)?,
                window_title: title_preview,
                source_path: None,
                image_path: String::new(),
                file_path: None,
                file_type: None,
                page_number: None,
                ocr_text: content_text,
                snippet: preview,
                match_source: "clip".to_string(),
                score: 1.0,
            })
        })
        .map_err(|e| format!("Failed to query recent clipboard: {e}"))?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| format!("Failed to read clipboard row: {e}"))?);
    }
    Ok(out)
}

pub fn search_clipboard_fts(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<MemorySearchHit>, String> {
    let Some(fts_query) = build_fts_query(query) else {
        return Ok(Vec::new());
    };
    let clamped = limit.clamp(1, 50) as i64;

    let mut stmt = conn
        .prepare(
            "SELECT
                ch.id,
                ch.copied_at,
                ch.app_name,
                ch.content_text,
                snippet(clipboard_fts, -1, char(0xE000), char(0xE001), '...', 20)
             FROM clipboard_fts
             JOIN clipboard_history ch ON ch.id = clipboard_fts.rowid
             WHERE clipboard_fts MATCH ?1
             ORDER BY bm25(clipboard_fts) ASC, ch.id DESC
             LIMIT ?2",
        )
        .map_err(|e| format!("Failed to prepare clipboard FTS5 query: {e}"))?;

    let rows = stmt
        .query_map(params![fts_query, clamped], |row| {
            let content_text: String = row.get(3)?;
            let title_preview: String = content_text.lines().next().unwrap_or("").chars().take(60).collect();
            Ok(MemorySearchHit {
                id: row.get(0)?,
                result_kind: "clip".to_string(),
                captured_at: row.get(1)?,
                app_name: row.get(2)?,
                window_title: title_preview,
                source_path: None,
                image_path: String::new(),
                file_path: None,
                file_type: None,
                page_number: None,
                ocr_text: content_text,
                snippet: row.get(4)?,
                match_source: "clip".to_string(),
                score: 0.0,
            })
        })
        .map_err(|e| format!("Failed to execute clipboard FTS5 query: {e}"))?;

    let mut hits = Vec::new();
    for r in rows {
        hits.push(r.map_err(|e| format!("Failed to read clipboard FTS5 hit: {e}"))?);
    }
    Ok(hits)
}

// =============================================================================
// Unified FTS5 + sqlite-vec RRF Hybrid Search
// =============================================================================

/// Converts raw user input into a safe FTS5 MATCH expression with prefix matching on the final token.
pub(crate) fn build_fts_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|part| {
            part.chars()
                .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                .collect::<String>()
        })
        .filter(|t| !t.is_empty())
        .collect();

    if tokens.is_empty() {
        return None;
    }

    let last_idx = tokens.len() - 1;
    let terms: Vec<String> = tokens
        .into_iter()
        .enumerate()
        .map(|(idx, tok)| {
            let escaped = tok.replace('"', "\"\"");
            if idx == last_idx {
                format!("\"{escaped}\"*")
            } else {
                format!("\"{escaped}\"")
            }
        })
        .collect();

    Some(terms.join(" "))
}

pub fn search_captures_fts(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<MemorySearchHit>, String> {
    let Some(fts_query) = build_fts_query(query) else {
        return Ok(Vec::new());
    };

    let clamped_limit = limit.clamp(1, 50) as i64;

    let mut stmt = conn
        .prepare(
            "SELECT
                c.id,
                c.captured_at,
                c.app_name,
                c.window_title,
                c.source_path,
                c.image_path,
                COALESCE(c.ocr_text, ''),
                snippet(captures_fts, -1, char(0xE000), char(0xE001), '...', 20)
             FROM captures_fts
             JOIN captures c ON c.id = captures_fts.rowid
             WHERE captures_fts MATCH ?1
             ORDER BY bm25(captures_fts) ASC, c.id DESC
             LIMIT ?2",
        )
        .map_err(|e| format!("Failed to prepare FTS5 search query: {e}"))?;

    let rows = stmt
        .query_map(params![fts_query, clamped_limit], |row| {
            Ok(MemorySearchHit {
                id: row.get(0)?,
                result_kind: "screen".to_string(),
                captured_at: row.get(1)?,
                app_name: row.get(2)?,
                window_title: row.get(3)?,
                source_path: row.get(4)?,
                image_path: row.get(5)?,
                file_path: None,
                file_type: None,
                page_number: None,
                ocr_text: row.get(6)?,
                snippet: row.get(7)?,
                match_source: "text".to_string(),
                score: 0.0,
            })
        })
        .map_err(|e| format!("Failed to execute FTS5 search query: {e}"))?;

    let mut hits = Vec::new();
    for item in rows {
        hits.push(item.map_err(|e| format!("Failed to read FTS5 hit: {e}"))?);
    }
    Ok(hits)
}

fn file_hit_from_row(
    chunk_id: i64,
    file_path: String,
    file_type: String,
    modified_at: String,
    page_or_chunk: i64,
    content_text: String,
    snippet: String,
    match_source: &str,
) -> MemorySearchHit {
    let file_name = Path::new(&file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&file_path)
        .to_string();

    let page_number = if file_type == "pdf" {
        Some(page_or_chunk)
    } else {
        None
    };

    MemorySearchHit {
        id: chunk_id,
        result_kind: "file".to_string(),
        captured_at: modified_at,
        app_name: file_type.to_uppercase(),
        window_title: file_name,
        source_path: Some(file_path.clone()),
        image_path: String::new(),
        file_path: Some(file_path),
        file_type: Some(file_type),
        page_number,
        ocr_text: content_text,
        snippet,
        match_source: match_source.to_string(),
        score: 0.0,
    }
}

pub fn search_file_chunks_fts(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<MemorySearchHit>, String> {
    let Some(fts_query) = build_fts_query(query) else {
        return Ok(Vec::new());
    };

    let clamped_limit = limit.clamp(1, 50) as i64;

    let mut stmt = conn
        .prepare(
            "SELECT
                fc.id,
                f.file_path,
                f.file_type,
                f.modified_at,
                fc.page_or_chunk,
                fc.content_text,
                snippet(file_chunks_fts, -1, char(0xE000), char(0xE001), '...', 20)
             FROM file_chunks_fts
             JOIN file_chunks fc ON fc.id = file_chunks_fts.rowid
             JOIN indexed_files f ON f.id = fc.file_id
             WHERE file_chunks_fts MATCH ?1
             ORDER BY bm25(file_chunks_fts) ASC, fc.id DESC
             LIMIT ?2",
        )
        .map_err(|e| format!("Failed to prepare file_chunks FTS5 query: {e}"))?;

    let rows = stmt
        .query_map(params![fts_query, clamped_limit], |row| {
            Ok(file_hit_from_row(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                "text",
            ))
        })
        .map_err(|e| format!("Failed to execute file_chunks FTS5 query: {e}"))?;

    let mut hits = Vec::new();
    for item in rows {
        hits.push(item.map_err(|e| format!("Failed to read file_chunks FTS5 hit: {e}"))?);
    }
    Ok(hits)
}

fn search_captures_vec(
    conn: &Connection,
    query_embedding: &[f32],
    limit: usize,
) -> Result<Vec<(i64, f64)>, String> {
    let clamped_limit = limit.clamp(1, 50) as i64;
    let emb_bytes: &[u8] = query_embedding.as_bytes();

    let mut stmt = conn
        .prepare(
            "SELECT capture_id, distance
             FROM vec_captures
             WHERE embedding MATCH ?1
               AND k = ?2
             ORDER BY distance ASC",
        )
        .map_err(|e| format!("Failed to prepare vec_captures KNN query: {e}"))?;

    let rows = stmt
        .query_map(params![emb_bytes, clamped_limit], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
        })
        .map_err(|e| format!("Failed to execute vec_captures KNN query: {e}"))?;

    let mut hits = Vec::new();
    for item in rows {
        hits.push(item.map_err(|e| format!("Failed to read vec_captures row: {e}"))?);
    }
    Ok(hits)
}

fn search_file_chunks_vec(
    conn: &Connection,
    query_embedding: &[f32],
    limit: usize,
) -> Result<Vec<(i64, f64)>, String> {
    let clamped_limit = limit.clamp(1, 50) as i64;
    let emb_bytes: &[u8] = query_embedding.as_bytes();

    let mut stmt = conn
        .prepare(
            "SELECT chunk_id, distance
             FROM vec_file_chunks
             WHERE embedding MATCH ?1
               AND k = ?2
             ORDER BY distance ASC",
        )
        .map_err(|e| format!("Failed to prepare vec_file_chunks KNN query: {e}"))?;

    let rows = stmt
        .query_map(params![emb_bytes, clamped_limit], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
        })
        .map_err(|e| format!("Failed to execute vec_file_chunks KNN query: {e}"))?;

    let mut hits = Vec::new();
    for item in rows {
        hits.push(item.map_err(|e| format!("Failed to read vec_file_chunks row: {e}"))?);
    }
    Ok(hits)
}

fn fetch_capture_hit_by_id(
    conn: &Connection,
    capture_id: i64,
) -> Result<Option<MemorySearchHit>, String> {
    conn.query_row(
        "SELECT id, captured_at, app_name, window_title, source_path, image_path, COALESCE(ocr_text, '')
         FROM captures
         WHERE id = ?1",
        params![capture_id],
        |row| {
            let ocr_text: String = row.get(6)?;
            let preview: String = ocr_text.chars().take(160).collect();
            Ok(MemorySearchHit {
                id: row.get(0)?,
                result_kind: "screen".to_string(),
                captured_at: row.get(1)?,
                app_name: row.get(2)?,
                window_title: row.get(3)?,
                source_path: row.get(4)?,
                image_path: row.get(5)?,
                file_path: None,
                file_type: None,
                page_number: None,
                ocr_text,
                snippet: preview,
                match_source: "visual".to_string(),
                score: 0.0,
            })
        },
    )
    .optional()
    .map_err(|e| format!("Failed to fetch capture {capture_id}: {e}"))
}

fn fetch_file_hit_by_chunk_id(
    conn: &Connection,
    chunk_id: i64,
) -> Result<Option<MemorySearchHit>, String> {
    conn.query_row(
        "SELECT fc.id, f.file_path, f.file_type, f.modified_at, fc.page_or_chunk, fc.content_text
         FROM file_chunks fc
         JOIN indexed_files f ON f.id = fc.file_id
         WHERE fc.id = ?1",
        params![chunk_id],
        |row| {
            let content_text: String = row.get(5)?;
            let preview: String = content_text.chars().take(160).collect();
            Ok(file_hit_from_row(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                content_text,
                preview,
                "visual",
            ))
        },
    )
    .optional()
    .map_err(|e| format!("Failed to fetch file_chunk {chunk_id}: {e}"))
}

fn matches_time_window(captured_at: &str, since_iso: Option<&str>, until_iso: Option<&str>) -> bool {
    if let Some(since) = since_iso {
        if captured_at < since {
            return false;
        }
    }
    if let Some(until) = until_iso {
        if captured_at >= until {
            return false;
        }
    }
    true
}

/// Hybrid search across screen captures only (Stage 3 compatibility helper).
pub fn search_captures_hybrid(
    conn: &Connection,
    query: &str,
    query_embedding: Option<&[f32]>,
    limit: usize,
) -> Result<Vec<MemorySearchHit>, String> {
    search_unified_hybrid(
        conn,
        query,
        query_embedding,
        limit,
        SearchScope::ScreenOnly,
        None,
        None,
        false,
    )
}

/// Unified hybrid RRF search across both `captures` (screen history) and `file_chunks`
/// (indexed PDFs, text/code, and local images), with scope and time-window filtering.
#[allow(clippy::too_many_arguments)]
pub fn search_unified_hybrid(
    conn: &Connection,
    query: &str,
    query_embedding: Option<&[f32]>,
    limit: usize,
    scope: SearchScope,
    since_iso: Option<&str>,
    until_iso: Option<&str>,
    prefer_actionable: bool,
) -> Result<Vec<MemorySearchHit>, String> {
    if scope == SearchScope::ClipboardOnly {
        if query.trim().is_empty() {
            return list_recent_clipboard(conn, limit);
        }
        return search_clipboard_fts(conn, query, limit);
    }
    if scope == SearchScope::SnippetOnly {
        return search_snippets_fts(conn, query, limit);
    }
    if scope == SearchScope::BookmarkOnly {
        return search_bookmarks_fts(conn, query, limit);
    }

    const RRF_K: f64 = 60.0;
    let candidate_k = limit.max(1).saturating_mul(6).min(50);

    let include_screens = matches!(scope, SearchScope::Unified | SearchScope::ScreenOnly);
    let include_files = matches!(scope, SearchScope::Unified | SearchScope::FileOnly);
    let include_clips = scope == SearchScope::Unified && !prefer_actionable;

    #[derive(Hash, PartialEq, Eq, Clone, Copy)]
    enum CandidateKey {
        Screen(i64),
        File(i64),
        Clip(i64),
    }

    struct RrfEntry {
        hit: MemorySearchHit,
        rrf_score: f64,
        has_fts: bool,
        has_vec: bool,
    }

    let mut combined: HashMap<CandidateKey, RrfEntry> = HashMap::new();

    if include_screens {
        let screen_fts = search_captures_fts(conn, query, candidate_k)?;
        for (idx, hit) in screen_fts.into_iter().enumerate() {
            if !matches_time_window(&hit.captured_at, since_iso, until_iso) {
                continue;
            }
            let rrf_term = 1.0 / (RRF_K + (idx + 1) as f64);
            combined.insert(
                CandidateKey::Screen(hit.id),
                RrfEntry {
                    hit,
                    rrf_score: rrf_term,
                    has_fts: true,
                    has_vec: false,
                },
            );
        }

        if let Some(vec) = query_embedding {
            let screen_vec = search_captures_vec(conn, vec, candidate_k).unwrap_or_default();
            for (idx, (capture_id, _dist)) in screen_vec.into_iter().enumerate() {
                let rrf_term = 1.0 / (RRF_K + (idx + 1) as f64);
                let key = CandidateKey::Screen(capture_id);
                if let Some(entry) = combined.get_mut(&key) {
                    entry.rrf_score += rrf_term;
                    entry.has_vec = true;
                } else if let Some(hit) = fetch_capture_hit_by_id(conn, capture_id)? {
                    if !matches_time_window(&hit.captured_at, since_iso, until_iso) {
                        continue;
                    }
                    combined.insert(
                        key,
                        RrfEntry {
                            hit,
                            rrf_score: rrf_term,
                            has_fts: false,
                            has_vec: true,
                        },
                    );
                }
            }
        }
    }

    if include_clips {
        let clip_fts = search_clipboard_fts(conn, query, candidate_k)?;
        for (idx, hit) in clip_fts.into_iter().enumerate() {
            if !matches_time_window(&hit.captured_at, since_iso, until_iso) {
                continue;
            }
            let rrf_term = 1.0 / (RRF_K + (idx + 1) as f64);
            combined.insert(
                CandidateKey::Clip(hit.id),
                RrfEntry {
                    hit,
                    rrf_score: rrf_term,
                    has_fts: true,
                    has_vec: false,
                },
            );
        }
    }

    if include_files {
        let file_fts = search_file_chunks_fts(conn, query, candidate_k)?;
        for (idx, hit) in file_fts.into_iter().enumerate() {
            if !matches_time_window(&hit.captured_at, since_iso, until_iso) {
                continue;
            }
            let rrf_term = 1.0 / (RRF_K + (idx + 1) as f64);
            combined.insert(
                CandidateKey::File(hit.id),
                RrfEntry {
                    hit,
                    rrf_score: rrf_term,
                    has_fts: true,
                    has_vec: false,
                },
            );
        }

        if let Some(vec) = query_embedding {
            let file_vec = search_file_chunks_vec(conn, vec, candidate_k).unwrap_or_default();
            for (idx, (chunk_id, _dist)) in file_vec.into_iter().enumerate() {
                let rrf_term = 1.0 / (RRF_K + (idx + 1) as f64);
                let key = CandidateKey::File(chunk_id);
                if let Some(entry) = combined.get_mut(&key) {
                    entry.rrf_score += rrf_term;
                    entry.has_vec = true;
                } else if let Some(hit) = fetch_file_hit_by_chunk_id(conn, chunk_id)? {
                    if !matches_time_window(&hit.captured_at, since_iso, until_iso) {
                        continue;
                    }
                    combined.insert(
                        key,
                        RrfEntry {
                            hit,
                            rrf_score: rrf_term,
                            has_fts: false,
                            has_vec: true,
                        },
                    );
                }
            }
        }
    }

    if include_clips {
        let clip_fts = search_clipboard_fts(conn, query, candidate_k)?;
        for (idx, hit) in clip_fts.into_iter().enumerate() {
            if !matches_time_window(&hit.captured_at, since_iso, until_iso) {
                continue;
            }
            let rrf_term = 1.0 / (RRF_K + (idx + 1) as f64);
            combined.insert(
                CandidateKey::Clip(hit.id),
                RrfEntry {
                    hit,
                    rrf_score: rrf_term,
                    has_fts: true,
                    has_vec: false,
                },
            );
        }
    }

    let mut ranked: Vec<MemorySearchHit> = combined
        .into_values()
        .map(|mut entry| {
            entry.hit.score = entry.rrf_score;
            entry.hit.match_source = match (entry.has_fts, entry.has_vec) {
                (true, true) => "hybrid".to_string(),
                (true, false) => "text".to_string(),
                (false, true) => "visual".to_string(),
                (false, false) => "text".to_string(),
            };
            entry.hit
        })
        .collect();

    if prefer_actionable {
        let with_source: Vec<MemorySearchHit> = ranked
            .iter()
            .filter(|h| {
                h.file_path
                    .as_deref()
                    .or(h.source_path.as_deref())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if !with_source.is_empty() {
            ranked = with_source;
        }
    }

    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.captured_at.cmp(&a.captured_at))
            .then_with(|| b.id.cmp(&a.id))
    });
    ranked.truncate(limit.clamp(1, 50));

    Ok(ranked)
}

/// Retains at most `max_captures` most recent rows, deleting older rows, vector entries, and WebP files.
pub fn prune_old_captures(conn: &Connection, max_captures: usize) -> Result<usize, String> {
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM captures", [], |row| row.get(0))
        .map_err(|e| format!("Failed to count captures: {e}"))?;

    let keep = max_captures as i64;
    if total <= keep {
        return Ok(0);
    }

    let to_delete = total - keep;
    let mut stmt = conn
        .prepare("SELECT id, image_path FROM captures ORDER BY id ASC LIMIT ?1")
        .map_err(|e| format!("Failed to query old captures: {e}"))?;

    let rows = stmt
        .query_map(params![to_delete], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("Failed to read old captures: {e}"))?;

    let mut targets = Vec::new();
    for item in rows {
        targets.push(item.map_err(|e| format!("Failed to collect old capture row: {e}"))?);
    }
    drop(stmt);

    delete_capture_targets(conn, targets)
}

/// Deletes captures (plus `vec_captures`, `capture_embeddings`, FTS5 rows, and `.webp` files)
/// older than `days` days.
pub fn prune_captures_older_than_days(conn: &Connection, days: i64) -> Result<usize, String> {
    let cutoff = (Utc::now() - Duration::days(days.max(1))).to_rfc3339();
    let mut stmt = conn
        .prepare("SELECT id, image_path FROM captures WHERE captured_at < ?1")
        .map_err(|e| format!("Failed to query expired captures: {e}"))?;

    let rows = stmt
        .query_map(params![cutoff], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("Failed to read expired captures: {e}"))?;

    let mut targets = Vec::new();
    for item in rows {
        targets.push(item.map_err(|e| format!("Failed to collect expired capture row: {e}"))?);
    }
    drop(stmt);

    delete_capture_targets(conn, targets)
}

fn delete_capture_targets(conn: &Connection, targets: Vec<(i64, String)>) -> Result<usize, String> {
    let mut deleted = 0;
    for (id, image_path) in targets {
        let _ = conn.execute("DELETE FROM vec_captures WHERE capture_id = ?1", params![id]);
        conn.execute("DELETE FROM captures WHERE id = ?1", params![id])
            .map_err(|e| format!("Failed to delete capture {id}: {e}"))?;
        let _ = std::fs::remove_file(&image_path);
        deleted += 1;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_wal_schema_and_seeds_defaults() {
        let temp_dir = std::env::temp_dir().join(format!("manuu_db_test_{}", std::process::id()));
        let db_path = temp_dir.join("memory.db");
        let _ = std::fs::remove_dir_all(&temp_dir);

        let conn = init_db(&db_path).expect("init_db should succeed");

        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .expect("journal_mode query");
        assert_eq!(journal_mode.to_lowercase(), "wal");

        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
            .expect("foreign_keys query");
        assert_eq!(fk, 1);

        let alias_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM app_aliases", [], |r| r.get(0))
            .expect("count aliases");
        assert_eq!(alias_count, 7);

        let privacy_rules = load_privacy_rules(&conn).expect("load privacy rules");
        assert_eq!(privacy_rules.len(), 4);

        let old_id = insert_capture(
            &conn,
            "2020-01-01T00:00:00Z",
            "notepad.exe",
            "old.txt",
            Some("C:\\old.txt"),
            "old.webp",
            "0000000000000000",
            "stale note",
        )
        .expect("insert stale capture");
        assert!(old_id > 0);

        let pruned_old = prune_captures_older_than_days(&conn, 30).expect("30 day retention");
        assert_eq!(pruned_old, 1);

        let c1 = insert_capture(
            &conn,
            &Utc::now().to_rfc3339(),
            "brave.exe",
            "WhatsApp Web",
            Some("https://web.whatsapp.com"),
            "cap1.webp",
            "0123456789abcdef",
            "hello quarterly invoice",
        )
        .expect("insert capture 1");

        let c2 = insert_capture(
            &conn,
            &Utc::now().to_rfc3339(),
            "brave.exe",
            "Architecture Diagram",
            Some("D:\\docs\\architecture.pdf"),
            "cap2.webp",
            "fedcba9876543210",
            "",
        )
        .expect("insert capture 2");

        let mut v1 = vec![0.0f32; 512];
        v1[0] = 1.0;
        let mut v2 = vec![0.0f32; 512];
        v2[1] = 1.0;

        save_capture_embedding(&conn, c1, "mobileclip2-s0", &v1).expect("save emb 1");
        save_capture_embedding(&conn, c2, "mobileclip2-s0", &v2).expect("save emb 2");

        let hybrid_hits = search_captures_hybrid(&conn, "invoice", Some(&v1), 5).expect("hybrid");
        assert!(!hybrid_hits.is_empty());
        assert_eq!(hybrid_hits[0].id, c1);
        assert_eq!(hybrid_hits[0].match_source, "hybrid");

        let visual_hits =
            search_captures_hybrid(&conn, "cat meme", Some(&v2), 5).expect("visual");
        assert!(!visual_hits.is_empty());
        assert_eq!(visual_hits[0].id, c2);
        assert_eq!(visual_hits[0].match_source, "visual");

        // Verify Stage 6 file chunks, FTS5, vec_file_chunks, unified search, and cascade delete.
        let folder_dir = temp_dir.join("docs");
        std::fs::create_dir_all(&folder_dir).expect("create temp docs");
        let wf = add_watched_folder(&conn, folder_dir.to_string_lossy().as_ref())
            .expect("add watched folder");
        let pdf_path = folder_dir.join("roadmap.pdf");
        upsert_indexed_file_chunks(
            &conn,
            pdf_path.to_string_lossy().as_ref(),
            "pdf",
            "abc123",
            &Utc::now().to_rfc3339(),
            1024,
            &[
                (1, "Cover page".to_string()),
                (2, "Page two milestone budget".to_string()),
            ],
        )
        .expect("upsert pdf");

        let unembedded = get_unembedded_file_chunks(&conn, 10).expect("unembedded chunks");
        assert_eq!(unembedded.len(), 2);
        let mut v_pdf = vec![0.0f32; 512];
        v_pdf[2] = 1.0;
        save_file_chunk_embedding(&conn, unembedded[0].chunk_id, &v_pdf)
            .expect("save chunk embedding");

        let file_hits = search_unified_hybrid(
            &conn,
            "milestone",
            Some(&v_pdf),
            5,
            SearchScope::FileOnly,
            None,
            None,
            false,
        )
        .expect("file search");
        assert_eq!(file_hits.len(), 1);
        assert_eq!(file_hits[0].result_kind, "file");
        assert_eq!(file_hits[0].page_number, Some(2));

        delete_indexed_file_by_path(&conn, pdf_path.to_string_lossy().as_ref())
            .expect("cascade delete pdf");
        let remaining_chunks: i64 = conn
            .query_row("SELECT COUNT(*) FROM file_chunks", [], |r| r.get(0))
            .expect("count chunks");
        assert_eq!(remaining_chunks, 0);

        remove_watched_folder(&conn, wf.id).expect("remove folder");

        // Verify Stage 7 workflows & clipboard history + FTS5 + prune.
        let workflows = list_workflows(&conn).expect("list seeded workflows");
        assert_eq!(workflows.len(), 2);

        insert_clipboard_entry(&conn, &Utc::now().to_rfc3339(), "notepad.exe", "alpha snippet secret")
            .expect("insert clipboard");
        let clip_hits = search_unified_hybrid(
            &conn,
            "alpha",
            None,
            5,
            SearchScope::ClipboardOnly,
            None,
            None,
            false,
        )
        .expect("clipboard fts search");
        assert_eq!(clip_hits.len(), 1);
        assert_eq!(clip_hits[0].result_kind, "clip");

        let cleared = clear_clipboard_history(&conn, false).expect("clear clipboard");
        assert_eq!(cleared, 1);

        let deleted = prune_old_captures(&conn, 0).expect("prune");
        assert_eq!(deleted, 2);

        drop(conn);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
