use crate::capture::{self, CaptureControl};
use crate::db;
use crate::ocr::OfflineOcr;
use chrono::{DateTime, Utc};
use notify::RecursiveMode;
use notify_debouncer_mini::{new_debouncer, DebounceEventResult, Debouncer};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc;
use std::time::Duration;
use walkdir::WalkDir;

const MAX_FILE_SIZE_BYTES: u64 = 25 * 1024 * 1024;
const TEXT_CHUNK_CHARS: usize = 1000;
const TEXT_CHUNK_OVERLAP: usize = 150;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    ".next",
    ".cache",
    "$recycle.bin",
    "system volume information",
];

const IGNORED_EXTS: &[&str] = &["tmp", "part", "crdownload", "swp", "lock", "log"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Pdf,
    Text,
    Image,
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::Pdf => "pdf",
            FileKind::Text => "text",
            FileKind::Image => "image",
        }
    }
}

enum WorkerMsg {
    FsEvents(Vec<PathBuf>),
    ReloadWatches,
    RescanAll,
    RescanFolder(String),
}

#[derive(Clone)]
pub struct IndexerControl {
    tx: mpsc::SyncSender<WorkerMsg>,
}

impl IndexerControl {
    pub fn reload_watches(&self) {
        let _ = self.tx.try_send(WorkerMsg::ReloadWatches);
    }

    pub fn rescan_all(&self) {
        let _ = self.tx.try_send(WorkerMsg::RescanAll);
    }

    pub fn rescan_folder(&self, folder_path: String) {
        let _ = self.tx.try_send(WorkerMsg::RescanFolder(folder_path));
    }
}

pub fn spawn_indexer_worker(
    db_path: PathBuf,
    data_dir: PathBuf,
    capture_control: CaptureControl,
) -> IndexerControl {
    let (tx, rx) = mpsc::sync_channel::<WorkerMsg>(32);
    let control = IndexerControl { tx: tx.clone() };

    let _ = std::thread::Builder::new()
        .name("manuu-indexer".to_string())
        .spawn(move || {
            run_indexer_loop(db_path, data_dir, capture_control, tx, rx);
        });

    control
}

fn run_indexer_loop(
    db_path: PathBuf,
    data_dir: PathBuf,
    capture_control: CaptureControl,
    tx: mpsc::SyncSender<WorkerMsg>,
    rx: mpsc::Receiver<WorkerMsg>,
) {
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
            eprintln!("[manuu-indexer] Failed to open memory.db: {e}");
            return;
        }
    };

    let ocr = OfflineOcr::new().ok();
    let mut active_worker: Option<Child> = None;

    let fs_tx = tx.clone();
    let mut debouncer_opt = match new_debouncer(
        Duration::from_secs(2),
        move |res: DebounceEventResult| {
            if let Ok(events) = res {
                let paths: Vec<PathBuf> = events.into_iter().map(|e| e.path).collect();
                if !paths.is_empty() {
                    let _ = fs_tx.try_send(WorkerMsg::FsEvents(paths));
                }
            }
        },
    ) {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("[manuu-indexer] Failed to create file watcher debouncer: {e}");
            None
        }
    };

    let mut watched_set: HashSet<PathBuf> = HashSet::new();
    sync_watches(&conn, debouncer_opt.as_mut(), &mut watched_set);

    // Initial low-priority scan for enabled watched folders.
    if let Ok(folders) = db::list_enabled_watched_folder_paths(&conn) {
        let mut changed = false;
        for folder in folders {
            if scan_folder(&conn, Path::new(&folder), ocr.as_ref()) {
                changed = true;
            }
        }
        if changed && !capture_control.is_paused() {
            trigger_embed_worker(&db_path, &data_dir, &mut active_worker);
        }
    }

    while let Ok(msg) = rx.recv() {
        let mut any_indexed_changes = false;

        match msg {
            WorkerMsg::ReloadWatches => {
                let newly_added = sync_watches(&conn, debouncer_opt.as_mut(), &mut watched_set);
                for folder in newly_added {
                    if scan_folder(&conn, &folder, ocr.as_ref()) {
                        any_indexed_changes = true;
                    }
                }
            }
            WorkerMsg::RescanAll => {
                sync_watches(&conn, debouncer_opt.as_mut(), &mut watched_set);
                if let Ok(folders) = db::list_enabled_watched_folder_paths(&conn) {
                    for folder in folders {
                        if scan_folder(&conn, Path::new(&folder), ocr.as_ref()) {
                            any_indexed_changes = true;
                        }
                    }
                }
            }
            WorkerMsg::RescanFolder(folder_path) => {
                sync_watches(&conn, debouncer_opt.as_mut(), &mut watched_set);
                if scan_folder(&conn, Path::new(&folder_path), ocr.as_ref()) {
                    any_indexed_changes = true;
                }
            }
            WorkerMsg::FsEvents(paths) => {
                let unique: HashSet<PathBuf> = paths.into_iter().collect();
                for path in unique {
                    if should_skip_path(&path) {
                        continue;
                    }
                    if path.is_file() {
                        if process_file(&conn, &path, ocr.as_ref()) {
                            any_indexed_changes = true;
                        }
                    } else if !path.exists() {
                        // Deleted file or directory.
                        let path_str = path.to_string_lossy().to_string();
                        let _ = db::delete_indexed_file_by_path(&conn, &path_str);
                        if let Ok(children) = db::list_indexed_files_under_folder(&conn, &path_str)
                        {
                            for child_path in children {
                                if !Path::new(&child_path).exists() {
                                    let _ = db::delete_indexed_file_by_path(&conn, &child_path);
                                }
                            }
                        }
                    }
                }
            }
        }

        if any_indexed_changes && !capture_control.is_paused() {
            trigger_embed_worker(&db_path, &data_dir, &mut active_worker);
        }
    }
}

fn trigger_embed_worker(db_path: &Path, data_dir: &Path, active_worker: &mut Option<Child>) {
    if let Some(child) = active_worker.as_mut() {
        match child.try_wait() {
            Ok(Some(_)) => *active_worker = None,
            Ok(None) => return,
            Err(_) => *active_worker = None,
        }
    }
    if let Some(child) = capture::spawn_embed_worker_detached(db_path, data_dir) {
        *active_worker = Some(child);
    }
}

fn sync_watches(
    conn: &Connection,
    mut debouncer: Option<&mut Debouncer<notify::RecommendedWatcher>>,
    watched_set: &mut HashSet<PathBuf>,
) -> Vec<PathBuf> {
    let desired: HashSet<PathBuf> = db::list_enabled_watched_folder_paths(conn)
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .collect();

    let to_remove: Vec<PathBuf> = watched_set.difference(&desired).cloned().collect();
    let to_add: Vec<PathBuf> = desired.difference(watched_set).cloned().collect();

    if let Some(deb) = debouncer.as_deref_mut() {
        for p in &to_remove {
            let _ = deb.watcher().unwatch(p);
        }
        for p in &to_add {
            if let Err(err) = deb.watcher().watch(p, RecursiveMode::Recursive) {
                eprintln!("[manuu-indexer] Failed to watch {:?}: {err}", p);
            }
        }
    }

    *watched_set = desired;
    to_add
}

fn scan_folder(conn: &Connection, folder: &Path, ocr: Option<&OfflineOcr>) -> bool {
    if !folder.is_dir() {
        return false;
    }

    let folder_str = db::normalize_folder_path(folder.to_string_lossy().as_ref());
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut any_changed = false;

    for entry in WalkDir::new(folder)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !should_skip_path(e.path()))
    {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if should_skip_path(path) || classify_file(path).is_none() {
            continue;
        }

        let path_str = path.to_string_lossy().to_string();
        seen_paths.insert(path_str);
        if process_file(conn, path, ocr) {
            any_changed = true;
        }
    }

    if let Ok(existing) = db::list_indexed_files_under_folder(conn, &folder_str) {
        for old_path in existing {
            if !seen_paths.contains(&old_path) && !Path::new(&old_path).exists() {
                let _ = db::delete_indexed_file_by_path(conn, &old_path);
            }
        }
    }

    let _ = db::update_folder_last_scanned(conn, &folder_str);
    any_changed
}

fn process_file(conn: &Connection, path: &Path, ocr: Option<&OfflineOcr>) -> bool {
    let Some(kind) = classify_file(path) else {
        return false;
    };

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_FILE_SIZE_BYTES {
        return false;
    }

    let Ok(sha256) = compute_sha256(path) else {
        return false;
    };

    let path_str = path.to_string_lossy().to_string();
    if let Ok(Some(existing_hash)) = db::get_indexed_file_sha256(conn, &path_str) {
        if existing_hash == sha256 {
            return false;
        }
    }

    let modified_at = meta
        .modified()
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| Utc::now())
        .to_rfc3339();

    let chunks = match kind {
        FileKind::Pdf => extract_pdf_chunks(path),
        FileKind::Text => extract_text_chunks(path),
        FileKind::Image => extract_image_chunks(path, ocr),
    };

    if chunks.is_empty() {
        return false;
    }

    match db::upsert_indexed_file_chunks(
        conn,
        &path_str,
        kind.as_str(),
        &sha256,
        &modified_at,
        meta.len() as i64,
        &chunks,
    ) {
        Ok(_) => true,
        Err(err) => {
            eprintln!("[manuu-indexer] Failed to index {:?}: {err}", path);
            false
        }
    }
}

pub(crate) fn should_skip_path(path: &Path) -> bool {
    for component in path.components() {
        if let std::path::Component::Normal(os) = component {
            let name = os.to_string_lossy().to_lowercase();
            if IGNORED_DIRS.contains(&name.as_str()) {
                return true;
            }
            if name.starts_with("~$") {
                return true;
            }
        }
    }

    if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
        if file_name.starts_with('.') || file_name.starts_with("~$") {
            return true;
        }
    }

    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext_lower = ext.to_lowercase();
        if IGNORED_EXTS.contains(&ext_lower.as_str()) {
            return true;
        }
    }

    false
}

pub(crate) fn classify_file(path: &Path) -> Option<FileKind> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    match ext.as_str() {
        "pdf" => Some(FileKind::Pdf),
        "md" | "txt" | "py" | "rs" | "ts" | "tsx" | "js" | "json" | "sql" | "csv" => {
            Some(FileKind::Text)
        }
        "png" | "jpg" | "jpeg" | "webp" => Some(FileKind::Image),
        _ => None,
    }
}

fn compute_sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("Failed to open {:?}: {e}", path))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Failed to read {:?}: {e}", path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn extract_pdf_chunks(path: &Path) -> Vec<(i64, String)> {
    let doc = match lopdf::Document::load(path) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("[manuu-indexer] Failed to parse PDF {:?}: {err}", path);
            return Vec::new();
        }
    };

    let mut chunks = Vec::new();
    for (page_num, _) in doc.get_pages() {
        if let Ok(text) = doc.extract_text(&[page_num]) {
            let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !cleaned.is_empty() {
                chunks.push((page_num as i64, cleaned));
            }
        }
    }

    if chunks.is_empty() {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            chunks.push((1, name.to_string()));
        }
    }

    chunks
}

fn extract_text_chunks(path: &Path) -> Vec<(i64, String)> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    chunk_text_overlapping(&text, TEXT_CHUNK_CHARS, TEXT_CHUNK_OVERLAP)
}

pub(crate) fn chunk_text_overlapping(
    text: &str,
    chunk_chars: usize,
    overlap_chars: usize,
) -> Vec<(i64, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let char_offsets: Vec<usize> = trimmed.char_indices().map(|(i, _)| i).collect();
    let total_chars = char_offsets.len();
    if total_chars <= chunk_chars {
        return vec![(1, trimmed.to_string())];
    }

    let step = chunk_chars.saturating_sub(overlap_chars).max(1);
    let mut chunks = Vec::new();
    let mut start_char = 0usize;
    let mut chunk_idx = 1i64;

    while start_char < total_chars {
        let end_char = (start_char + chunk_chars).min(total_chars);
        let byte_start = char_offsets[start_char];
        let byte_end = if end_char == total_chars {
            trimmed.len()
        } else {
            char_offsets[end_char]
        };

        let slice = trimmed[byte_start..byte_end].trim();
        if !slice.is_empty() {
            chunks.push((chunk_idx, slice.to_string()));
            chunk_idx += 1;
        }

        if end_char == total_chars {
            break;
        }
        start_char += step;
    }

    chunks
}

fn extract_image_chunks(path: &Path, ocr: Option<&OfflineOcr>) -> Vec<(i64, String)> {
    let ocr_text = match (ocr, image::open(path)) {
        (Some(engine), Ok(img)) => {
            let rgba = img.to_rgba8();
            engine
                .recognize_rgba(rgba.width(), rgba.height(), rgba.as_raw())
                .unwrap_or_default()
        }
        _ => String::new(),
    };

    // Always emit a chunk row (even if OCR is empty) so embed-worker indexes the image visually.
    let fallback_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let content = if ocr_text.trim().is_empty() {
        fallback_name
    } else {
        ocr_text
    };
    vec![(1, content)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_noise_directories_and_temp_files() {
        assert!(should_skip_path(Path::new(
            r"D:\manuu\node_modules\react\index.js"
        )));
        assert!(should_skip_path(Path::new(
            r"D:\manuu\src-tauri\target\debug\manuu.exe"
        )));
        assert!(should_skip_path(Path::new(r"D:\docs\~$report.docx")));
        assert!(should_skip_path(Path::new(r"D:\docs\notes.tmp")));
        assert!(!should_skip_path(Path::new(r"D:\docs\architecture.pdf")));
    }

    #[test]
    fn chunks_text_with_overlap() {
        let input = "a".repeat(2200);
        let chunks = chunk_text_overlapping(&input, 1000, 150);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].0, 1);
        assert_eq!(chunks[1].0, 2);
        assert_eq!(chunks[2].0, 3);
    }
}
