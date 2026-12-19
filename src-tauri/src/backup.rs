use crate::db::{self, AppAlias, PrivacyRule, Workflow};
use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::Argon2;
use chrono::Utc;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const BACKUP_MAGIC: &[u8; 8] = b"MANUBAK1";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedFolderConfig {
    pub folder_path: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortableConfig {
    pub version: u32,
    pub exported_at: String,
    pub app_aliases: Vec<AppAlias>,
    pub workflows: Vec<Workflow>,
    pub privacy_rules: Vec<PrivacyRule>,
    pub watched_folders: Vec<WatchedFolderConfig>,
    pub settings: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigSyncSummary {
    pub path: String,
    pub aliases_count: usize,
    pub workflows_count: usize,
    pub privacy_rules_count: usize,
    pub watched_folders_count: usize,
    pub settings_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub version: u32,
    pub created_at: String,
    pub captures_count: i64,
    pub indexed_files_count: i64,
    pub workflows_count: i64,
    pub aliases_count: i64,
    pub clipboard_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupSummary {
    pub path: String,
    pub archive_bytes: u64,
    pub created_at: String,
    pub captures_count: i64,
    pub workflows_count: i64,
}

pub fn export_config_json(conn: &Connection, dest_path: &Path) -> Result<ConfigSyncSummary, String> {
    let app_aliases = db::list_app_aliases(conn)?;
    let workflows = db::list_workflows(conn)?;
    let privacy_rules = db::load_privacy_rules(conn)?;
    let watched_folders: Vec<WatchedFolderConfig> = db::list_watched_folders(conn)?
        .into_iter()
        .map(|f| WatchedFolderConfig {
            folder_path: f.folder_path,
            enabled: f.enabled,
        })
        .collect();

    let mut settings = db::list_settings(conn)?;
    settings.remove("last_worker_run_at");
    settings.remove("last_worker_duration_ms");
    settings.remove("last_worker_items");

    let payload = PortableConfig {
        version: 1,
        exported_at: Utc::now().to_rfc3339(),
        app_aliases,
        workflows,
        privacy_rules,
        watched_folders,
        settings,
    };

    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create destination folder: {e}"))?;
        }
    }

    let json = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("Failed to serialize config JSON: {e}"))?;
    std::fs::write(dest_path, json)
        .map_err(|e| format!("Failed to write config JSON to {:?}: {e}", dest_path))?;

    Ok(ConfigSyncSummary {
        path: dest_path.to_string_lossy().to_string(),
        aliases_count: payload.app_aliases.len(),
        workflows_count: payload.workflows.len(),
        privacy_rules_count: payload.privacy_rules.len(),
        watched_folders_count: payload.watched_folders.len(),
        settings_count: payload.settings.len(),
    })
}

pub fn import_config_json(conn: &Connection, src_path: &Path) -> Result<ConfigSyncSummary, String> {
    let raw = std::fs::read_to_string(src_path)
        .map_err(|e| format!("Failed to read config JSON {:?}: {e}", src_path))?;
    let payload: PortableConfig = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid portable config JSON: {e}"))?;

    for alias in &payload.app_aliases {
        db::upsert_app_alias_full(
            conn,
            &alias.trigger,
            &alias.launch_type,
            &alias.target,
            &alias.window_hint,
            alias.use_count,
        )?;
    }

    for wf in &payload.workflows {
        db::upsert_workflow_by_trigger(
            conn,
            &wf.trigger,
            &wf.description,
            &wf.steps_json,
            wf.use_count,
        )?;
    }

    for rule in &payload.privacy_rules {
        db::upsert_privacy_rule(conn, &rule.rule_type, &rule.pattern)?;
    }

    for folder in &payload.watched_folders {
        db::import_watched_folder_config(conn, &folder.folder_path, folder.enabled)?;
    }

    for (key, val) in &payload.settings {
        db::set_setting(conn, key, val)?;
    }

    Ok(ConfigSyncSummary {
        path: src_path.to_string_lossy().to_string(),
        aliases_count: payload.app_aliases.len(),
        workflows_count: payload.workflows.len(),
        privacy_rules_count: payload.privacy_rules.len(),
        watched_folders_count: payload.watched_folders.len(),
        settings_count: payload.settings.len(),
    })
}

fn derive_key(passphrase: &str, salt: &[u8; SALT_LEN]) -> Result<[u8; 32], String> {
    if passphrase.len() < 4 {
        return Err("Passphrase must be at least 4 characters long.".to_string());
    }
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| format!("Key derivation failed: {e}"))?;
    Ok(key)
}

pub fn create_encrypted_backup(
    conn: &Connection,
    dest_path: &Path,
    passphrase: &str,
) -> Result<BackupSummary, String> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce_bytes);
    let key = derive_key(passphrase, &salt)?;

    let temp_dir = std::env::temp_dir().join(format!(
        "manuu_backup_{}_{}",
        std::process::id(),
        Utc::now().timestamp_millis()
    ));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed to create temporary backup folder: {e}"))?;
    let snapshot_path = temp_dir.join("memory_snapshot.db");

    let vacuum_result = conn.execute("VACUUM INTO ?1", [snapshot_path.to_string_lossy().as_ref()]);
    if let Err(err) = vacuum_result {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!("Failed to snapshot SQLite database: {err}"));
    }

    let manifest = BackupManifest {
        version: 1,
        created_at: Utc::now().to_rfc3339(),
        captures_count: conn
            .query_row("SELECT COUNT(*) FROM captures", [], |r| r.get(0))
            .unwrap_or(0),
        indexed_files_count: conn
            .query_row("SELECT COUNT(*) FROM indexed_files", [], |r| r.get(0))
            .unwrap_or(0),
        workflows_count: conn
            .query_row("SELECT COUNT(*) FROM workflows", [], |r| r.get(0))
            .unwrap_or(0),
        aliases_count: conn
            .query_row("SELECT COUNT(*) FROM app_aliases", [], |r| r.get(0))
            .unwrap_or(0),
        clipboard_count: conn
            .query_row("SELECT COUNT(*) FROM clipboard_history", [], |r| r.get(0))
            .unwrap_or(0),
    };

    let db_bytes = match std::fs::read(&snapshot_path) {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&temp_dir);
            return Err(format!("Failed to read snapshot file: {e}"));
        }
    };
    let _ = std::fs::remove_dir_all(&temp_dir);

    let mut zip_buf = Vec::new();
    {
        let mut zip = ZipWriter::new(Cursor::new(&mut zip_buf));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let manifest_json = serde_json::to_string_pretty(&manifest)
            .map_err(|e| format!("Failed to serialize backup manifest: {e}"))?;

        zip.start_file("manifest.json", options)
            .map_err(|e| format!("Failed to write manifest into zip: {e}"))?;
        zip.write_all(manifest_json.as_bytes())
            .map_err(|e| format!("Failed to write manifest bytes: {e}"))?;

        zip.start_file("memory_snapshot.db", options)
            .map_err(|e| format!("Failed to write DB snapshot into zip: {e}"))?;
        zip.write_all(&db_bytes)
            .map_err(|e| format!("Failed to write DB snapshot bytes: {e}"))?;

        zip.finish()
            .map_err(|e| format!("Failed to finalize backup zip: {e}"))?;
    }

    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| format!("Failed to initialize AES-256-GCM cipher: {e}"))?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, zip_buf.as_ref())
        .map_err(|e| format!("Backup encryption failed: {e}"))?;

    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create backup destination folder: {e}"))?;
        }
    }

    let mut out = Vec::with_capacity(BACKUP_MAGIC.len() + SALT_LEN + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(BACKUP_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);

    std::fs::write(dest_path, &out)
        .map_err(|e| format!("Failed to write encrypted backup to {:?}: {e}", dest_path))?;

    Ok(BackupSummary {
        path: dest_path.to_string_lossy().to_string(),
        archive_bytes: out.len() as u64,
        created_at: manifest.created_at,
        captures_count: manifest.captures_count,
        workflows_count: manifest.workflows_count,
    })
}

pub fn restore_encrypted_backup(
    dst_conn: &mut Connection,
    src_path: &Path,
    passphrase: &str,
) -> Result<BackupSummary, String> {
    let raw = std::fs::read(src_path)
        .map_err(|e| format!("Failed to read backup file {:?}: {e}", src_path))?;

    let header_len = BACKUP_MAGIC.len() + SALT_LEN + NONCE_LEN;
    if raw.len() <= header_len || &raw[..BACKUP_MAGIC.len()] != BACKUP_MAGIC {
        return Err("Selected file is not a valid Manuu .membackup archive.".to_string());
    }

    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&raw[BACKUP_MAGIC.len()..BACKUP_MAGIC.len() + SALT_LEN]);
    let nonce_start = BACKUP_MAGIC.len() + SALT_LEN;
    let nonce_bytes = &raw[nonce_start..nonce_start + NONCE_LEN];
    let ciphertext = &raw[header_len..];

    let key = derive_key(passphrase, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| format!("Failed to initialize AES-256-GCM cipher: {e}"))?;
    let zip_bytes = cipher
        .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
        .map_err(|_| "Invalid passphrase or corrupted backup archive.".to_string())?;

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|e| format!("Corrupted backup ZIP payload: {e}"))?;

    let manifest: BackupManifest = {
        let mut mf = archive
            .by_name("manifest.json")
            .map_err(|e| format!("Backup missing manifest.json: {e}"))?;
        let mut json = String::new();
        mf.read_to_string(&mut json)
            .map_err(|e| format!("Failed to read backup manifest: {e}"))?;
        serde_json::from_str(&json).map_err(|e| format!("Invalid backup manifest JSON: {e}"))?
    };

    let temp_dir = std::env::temp_dir().join(format!(
        "manuu_restore_{}_{}",
        std::process::id(),
        Utc::now().timestamp_millis()
    ));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed to create temporary restore folder: {e}"))?;
    let snapshot_path = temp_dir.join("restore_snapshot.db");

    {
        let mut db_entry = archive
            .by_name("memory_snapshot.db")
            .map_err(|e| format!("Backup missing memory_snapshot.db: {e}"))?;
        let mut buf = Vec::new();
        db_entry
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed to read memory_snapshot.db: {e}"))?;
        std::fs::write(&snapshot_path, buf)
            .map_err(|e| format!("Failed to write temporary snapshot DB: {e}"))?;
    }

    let restore_result = (|| -> Result<(), String> {
        let src_conn = db::open_wal_connection(&snapshot_path)?;
        let integrity: String = src_conn
            .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
            .map_err(|e| format!("Backup integrity check failed: {e}"))?;
        if integrity.to_lowercase() != "ok" {
            return Err(format!("Backup database failed integrity check: {integrity}"));
        }

        let backup = rusqlite::backup::Backup::new(&src_conn, dst_conn)
            .map_err(|e| format!("Failed to initialize SQLite restore backup: {e}"))?;
        backup
            .run_to_completion(64, std::time::Duration::from_millis(5), None)
            .map_err(|e| format!("SQLite restore failed: {e}"))?;
        drop(backup);
        let _ = dst_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&temp_dir);
    restore_result?;

    Ok(BackupSummary {
        path: src_path.to_string_lossy().to_string(),
        archive_bytes: raw.len() as u64,
        created_at: manifest.created_at,
        captures_count: manifest.captures_count,
        workflows_count: manifest.workflows_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_config_export_and_import_roundtrip() {
        let temp_dir = std::env::temp_dir().join(format!("manuu_cfg_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let db_path = temp_dir.join("memory.db");
        let conn = db::init_db(&db_path).expect("init_db");

        db::upsert_app_alias_full(
            &conn,
            "customtest",
            "url",
            "https://example.org",
            "Example",
            3,
        )
        .expect("add custom alias");

        let export_path = temp_dir.join("config_export.json");
        let exp = export_config_json(&conn, &export_path).expect("export json");
        assert!(exp.aliases_count >= 8);

        conn.execute("DELETE FROM app_aliases WHERE trigger = 'customtest'", [])
            .expect("delete test alias");
        let imp = import_config_json(&conn, &export_path).expect("import json");
        assert!(imp.aliases_count >= 8);

        let restored: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM app_aliases WHERE trigger = 'customtest'",
                [],
                |r| r.get(0),
            )
            .expect("check restored alias");
        assert_eq!(restored, 1);

        drop(conn);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn encrypted_backup_validates_passphrase_and_restores() {
        let temp_dir = std::env::temp_dir().join(format!("manuu_bak_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let db_path = temp_dir.join("memory.db");
        let mut conn = db::init_db(&db_path).expect("init_db");

        db::upsert_app_alias_full(
            &conn,
            "vaulttest",
            "url",
            "https://vault.example",
            "Vault",
            1,
        )
        .expect("add alias");

        let bak_path = temp_dir.join("snapshot.membackup");
        let created = create_encrypted_backup(&conn, &bak_path, "secret-pass-42")
            .expect("create encrypted backup");
        assert!(created.archive_bytes > 64);

        conn.execute("DELETE FROM app_aliases WHERE trigger = 'vaulttest'", [])
            .expect("delete alias");

        let bad = restore_encrypted_backup(&mut conn, &bak_path, "wrong-pass");
        assert!(bad.is_err());

        let restored = restore_encrypted_backup(&mut conn, &bak_path, "secret-pass-42")
            .expect("restore encrypted backup");
        assert_eq!(restored.path, bak_path.to_string_lossy().to_string());

        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM app_aliases WHERE trigger = 'vaulttest'",
                [],
                |r| r.get(0),
            )
            .expect("verify alias restored");
        assert_eq!(exists, 1);

        drop(conn);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
