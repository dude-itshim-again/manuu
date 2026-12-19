use crate::capture::CaptureControl;
use crate::db;
use crate::throttle;
use rusqlite::Connection;
use serde::Serialize;
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticsReport {
    pub working_set_mb: f64,
    pub private_mb: f64,
    pub capture_status: String,
    pub auto_throttle_enabled: bool,
    pub simulated_fullscreen: bool,
    pub power_source: String,
    pub cpu_usage_pct: f32,
    pub captures_count: i64,
    pub pending_captures_count: i64,
    pub indexed_files_count: i64,
    pub file_chunks_count: i64,
    pub pending_chunks_count: i64,
    pub clipboard_count: i64,
    pub aliases_count: i64,
    pub workflows_count: i64,
    pub db_size_bytes: u64,
    pub wal_size_bytes: u64,
    pub captures_dir_bytes: u64,
    pub models_dir_bytes: u64,
    pub avg_ocr_latency_ms: f64,
    pub last_worker_run_at: Option<String>,
    pub last_worker_duration_ms: Option<u64>,
    pub last_worker_items: Option<u64>,
    pub data_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OptimizeResult {
    pub wal_checkpoint_result: String,
    pub integrity_check: String,
    pub db_size_bytes: u64,
    pub wal_size_bytes: u64,
    pub duration_ms: u64,
}

#[cfg(windows)]
fn current_process_memory_mb() -> (f64, f64) {
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };

    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            pmc.cb,
        )
    }
    .is_ok();

    if !ok {
        return (0.0, 0.0);
    }

    const MIB: f64 = 1024.0 * 1024.0;
    (
        (pmc.WorkingSetSize as f64 / MIB * 100.0).round() / 100.0,
        (pmc.PrivateUsage as f64 / MIB * 100.0).round() / 100.0,
    )
}

#[cfg(not(windows))]
fn current_process_memory_mb() -> (f64, f64) {
    (0.0, 0.0)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        } else if meta.is_dir() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        }
    }
    total
}

fn file_size_bytes(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn format_power_source() -> String {
    let p = throttle::query_power_signals();
    if !p.on_battery {
        return match p.battery_percent {
            Some(pct) => format!("AC Power ({pct}%)"),
            None => "AC Power".to_string(),
        };
    }
    let pct_str = p
        .battery_percent
        .map(|pct| format!("Battery ({pct}%)"))
        .unwrap_or_else(|| "Battery".to_string());
    if p.battery_saver_on {
        format!("{pct_str} · Battery Saver")
    } else {
        pct_str
    }
}

pub fn collect_diagnostics(
    conn: &Connection,
    data_dir: &Path,
    control: &CaptureControl,
) -> Result<DiagnosticsReport, String> {
    let (working_set_mb, private_mb) = current_process_memory_mb();
    let auto_throttle_enabled = db::is_auto_throttle_enabled(conn);

    let captures_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM captures", [], |r| r.get(0))
        .unwrap_or(0);
    let pending_captures_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM captures WHERE is_embedded = 0",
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
    let pending_chunks_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_chunks WHERE is_embedded = 0",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let clipboard_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM clipboard_history", [], |r| r.get(0))
        .unwrap_or(0);
    let aliases_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM app_aliases", [], |r| r.get(0))
        .unwrap_or(0);
    let workflows_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM workflows", [], |r| r.get(0))
        .unwrap_or(0);

    let db_path = data_dir.join("memory.db");
    let wal_path = data_dir.join("memory.db-wal");
    let captures_dir = data_dir.join("captures");
    let models_dir = data_dir.join("models");

    let last_worker_run_at = db::get_setting(conn, "last_worker_run_at").ok().flatten();
    let last_worker_duration_ms = db::get_setting(conn, "last_worker_duration_ms")
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u64>().ok());
    let last_worker_items = db::get_setting(conn, "last_worker_items")
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u64>().ok());

    Ok(DiagnosticsReport {
        working_set_mb,
        private_mb,
        capture_status: control.status_label(),
        auto_throttle_enabled,
        simulated_fullscreen: throttle::is_simulated_fullscreen_throttle(),
        power_source: format_power_source(),
        cpu_usage_pct: control.last_cpu_pct(),
        captures_count,
        pending_captures_count,
        indexed_files_count,
        file_chunks_count,
        pending_chunks_count,
        clipboard_count,
        aliases_count,
        workflows_count,
        db_size_bytes: file_size_bytes(&db_path),
        wal_size_bytes: file_size_bytes(&wal_path),
        captures_dir_bytes: dir_size_bytes(&captures_dir),
        models_dir_bytes: dir_size_bytes(&models_dir),
        avg_ocr_latency_ms: (control.avg_ocr_latency_ms() * 10.0).round() / 10.0,
        last_worker_run_at,
        last_worker_duration_ms,
        last_worker_items,
        data_dir: data_dir.to_string_lossy().to_string(),
    })
}

pub fn optimize_database(conn: &Connection, db_path: &Path) -> Result<OptimizeResult, String> {
    let started = Instant::now();

    let (busy, log_frames, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| format!("PRAGMA wal_checkpoint(TRUNCATE) failed: {e}"))?;

    conn.execute_batch("PRAGMA optimize;")
        .map_err(|e| format!("PRAGMA optimize failed: {e}"))?;

    let mut stmt = conn
        .prepare("PRAGMA integrity_check;")
        .map_err(|e| format!("Failed to prepare integrity_check: {e}"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("Failed to run integrity_check: {e}"))?;

    let mut checks = Vec::new();
    for item in rows {
        checks.push(item.map_err(|e| format!("Failed to read integrity_check row: {e}"))?);
    }
    drop(stmt);

    let integrity_check = if checks.is_empty() {
        "ok".to_string()
    } else {
        checks.join("; ")
    };

    let wal_path = db_path.with_file_name("memory.db-wal");

    Ok(OptimizeResult {
        wal_checkpoint_result: format!(
            "busy={busy}, log={log_frames}, checkpointed={checkpointed}"
        ),
        integrity_check,
        db_size_bytes: file_size_bytes(db_path),
        wal_size_bytes: file_size_bytes(&wal_path),
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optimize_database_reports_integrity_ok() {
        let temp_dir =
            std::env::temp_dir().join(format!("manuu_diag_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let db_path = temp_dir.join("memory.db");
        let conn = db::init_db(&db_path).expect("init_db");

        let control = CaptureControl::new();
        let report = collect_diagnostics(&conn, &temp_dir, &control).expect("diagnostics");
        assert!(report.db_size_bytes > 0);
        assert_eq!(report.capture_status, "Active");

        let opt = optimize_database(&conn, &db_path).expect("optimize");
        assert_eq!(opt.integrity_check.to_lowercase(), "ok");

        drop(conn);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
