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
pub struct IndexStats {
    pub captures_count: i64,
    pub captures_embedded_count: i64,
    pub indexed_files_count: i64,
    pub file_chunks_count: i64,
    pub file_chunks_embedded_count: i64,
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
        ",
    )
    .map_err(|e| format!("Failed to initialize database schema: {e}"))?;

    seed_default_aliases(&conn)?;
    seed_default_privacy_rules(&conn)?;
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

    Ok(IndexStats {
        captures_count,
        captures_embedded_count,
        indexed_files_count,
        file_chunks_count,
        file_chunks_embedded_count,
        models_ready,
    })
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
    const RRF_K: f64 = 60.0;
    let candidate_k = limit.max(1).saturating_mul(6).min(50);

    let include_screens = matches!(scope, SearchScope::Unified | SearchScope::ScreenOnly);
    let include_files = matches!(scope, SearchScope::Unified | SearchScope::FileOnly);

    #[derive(Hash, PartialEq, Eq, Clone, Copy)]
    enum CandidateKey {
        Screen(i64),
        File(i64),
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

        let deleted = prune_old_captures(&conn, 0).expect("prune");
        assert_eq!(deleted, 2);

        drop(conn);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
