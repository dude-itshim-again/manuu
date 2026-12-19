use rusqlite::Connection;
use serde::Serialize;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, SystemTime};
use tracing_subscriber::fmt::MakeWriter;

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
static LOG_INIT: Once = Once::new();
static PANIC_HOOK_INIT: Once = Once::new();

struct RotatingFileInner {
    log_path: PathBuf,
    old_path: PathBuf,
    writer: BufWriter<File>,
    current_bytes: u64,
}

impl RotatingFileInner {
    fn open(log_path: PathBuf, old_path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let current_bytes = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        Ok(Self {
            log_path,
            old_path,
            writer: BufWriter::new(file),
            current_bytes,
        })
    }

    fn rotate_if_needed(&mut self, incoming: usize) -> io::Result<()> {
        if self.current_bytes + incoming as u64 <= MAX_LOG_BYTES {
            return Ok(());
        }
        self.writer.flush()?;
        // Replace writer with a placeholder while renaming on Windows.
        let _ = fs::remove_file(&self.old_path);
        // Close handle first by opening temp or renaming after drop:
        let tmp_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.old_path)?;
        let old_writer = std::mem::replace(&mut self.writer, BufWriter::new(tmp_file));
        drop(old_writer);
        let _ = fs::remove_file(&self.old_path);
        let _ = fs::rename(&self.log_path, &self.old_path);
        let fresh = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.log_path)?;
        self.writer = BufWriter::new(fresh);
        self.current_bytes = 0;
        Ok(())
    }
}

#[derive(Clone)]
struct RotatingMakeWriter {
    inner: Arc<Mutex<RotatingFileInner>>,
}

struct RotatingGuard<'a> {
    inner: &'a Mutex<RotatingFileInner>,
}

impl Write for RotatingGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("log mutex poisoned"))?;
        guard.rotate_if_needed(buf.len())?;
        let n = guard.writer.write(buf)?;
        guard.current_bytes = guard.current_bytes.saturating_add(n as u64);
        let _ = guard.writer.flush();
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("log mutex poisoned"))?;
        guard.writer.flush()
    }
}

impl<'a> MakeWriter<'a> for RotatingMakeWriter {
    type Writer = RotatingGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        RotatingGuard { inner: &self.inner }
    }
}

pub fn init_logging(data_dir: &Path) {
    let logs_dir = data_dir.join("logs");
    let log_path = logs_dir.join("app.log");
    let old_path = logs_dir.join("app.log.old");

    LOG_INIT.call_once(|| {
        if let Ok(inner) = RotatingFileInner::open(log_path, old_path) {
            let make_writer = RotatingMakeWriter {
                inner: Arc::new(Mutex::new(inner)),
            };
            let _ = tracing_subscriber::fmt()
                .with_writer(make_writer)
                .with_ansi(false)
                .with_target(false)
                .try_init();
        }
    });

    install_panic_hook();
}

pub fn install_panic_hook() {
    PANIC_HOOK_INIT.call_once(|| {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let thread_name = thread.name().unwrap_or("unnamed");
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "unknown location".to_string());
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_string()
            };
            tracing::error!(
                "PANIC on thread '{thread_name}' at {location}: {payload}"
            );
            default_hook(info);
        }));
    });
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ReconcileStats {
    pub orphaned_files_removed: usize,
    pub temp_items_removed: usize,
}

/// Removes unreferenced `.webp` / `.webp.enc` capture files and stale temporary backup artifacts.
pub fn reconcile_storage(conn: &Connection, data_dir: &Path) -> ReconcileStats {
    let mut stats = ReconcileStats::default();

    let captures_dir = data_dir.join("captures");
    if captures_dir.is_dir() {
        let mut referenced: HashSet<String> = HashSet::new();
        if let Ok(mut stmt) = conn.prepare("SELECT image_path FROM captures") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for path_str in rows.flatten() {
                    referenced.insert(normalize_path_key(&path_str));
                }
            }
        }

        if let Ok(entries) = fs::read_dir(&captures_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let name_lower = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if !(name_lower.ends_with(".webp") || name_lower.ends_with(".webp.enc")) {
                    continue;
                }
                let key = normalize_path_key(&path.to_string_lossy());
                if !referenced.contains(&key) && fs::remove_file(&path).is_ok() {
                    stats.orphaned_files_removed += 1;
                }
            }
        }
    }

    if let Ok(entries) = fs::read_dir(data_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name_lower = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_lowercase();
            if path.is_file()
                && (name_lower.ends_with(".tmp") || name_lower.ends_with(".bak.tmp"))
                && fs::remove_file(&path).is_ok()
            {
                stats.temp_items_removed += 1;
            }
        }
    }

    let temp_root = std::env::temp_dir();
    if let Ok(entries) = fs::read_dir(&temp_root) {
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !(name.starts_with("manuu_backup_") || name.starts_with("manuu_restore_")) {
                continue;
            }
            let is_stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|mtime| now.duration_since(mtime).ok())
                .map(|age| age > Duration::from_secs(3600))
                .unwrap_or(false);
            if is_stale {
                let removed = if path.is_dir() {
                    fs::remove_dir_all(&path).is_ok()
                } else {
                    fs::remove_file(&path).is_ok()
                };
                if removed {
                    stats.temp_items_removed += 1;
                }
            }
        }
    }

    if stats.orphaned_files_removed > 0 || stats.temp_items_removed > 0 {
        tracing::info!(
            "Storage reconcile removed {} orphan capture(s) and {} stale temp item(s)",
            stats.orphaned_files_removed,
            stats.temp_items_removed
        );
    }

    stats
}

pub fn get_recent_logs(data_dir: &Path, lines: usize) -> Result<Vec<String>, String> {
    let log_path = data_dir.join("logs").join("app.log");
    if !log_path.is_file() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(&log_path)
        .map_err(|e| format!("Failed to read log file {:?}: {e}", log_path))?;
    let limit = lines.clamp(1, 500);
    let mut collected: Vec<String> = content.lines().rev().take(limit).map(ToString::to_string).collect();
    collected.reverse();
    Ok(collected)
}

fn normalize_path_key(p: &str) -> String {
    p.trim().replace('/', "\\").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn reconcile_removes_only_unreferenced_capture_files() {
        let temp_dir =
            std::env::temp_dir().join(format!("manuu_reconcile_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        let db_path = temp_dir.join("memory.db");
        let captures_dir = temp_dir.join("captures");
        fs::create_dir_all(&captures_dir).expect("create captures");

        let conn = db::init_db(&db_path).expect("init_db");
        let kept = captures_dir.join("kept.webp");
        let orphan = captures_dir.join("orphan.webp.enc");
        fs::write(&kept, b"keep").expect("write kept");
        fs::write(&orphan, b"orphan").expect("write orphan");

        db::insert_capture(
            &conn,
            "2026-12-19T00:00:00Z",
            "notepad.exe",
            "Notes",
            None,
            &kept.to_string_lossy(),
            "0000",
            "kept note",
        )
        .expect("insert kept capture");

        let stats = reconcile_storage(&conn, &temp_dir);
        assert_eq!(stats.orphaned_files_removed, 1);
        assert!(kept.is_file());
        assert!(!orphan.exists());

        drop(conn);
        let _ = fs::remove_dir_all(&temp_dir);
    }
}
