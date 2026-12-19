use crate::db::{self, BookmarkEntry};
use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[derive(Default)]
pub struct BookmarkCache(pub RwLock<Vec<BookmarkEntry>>);

/// Detects Brave, Edge, and Chrome `Bookmarks` JSON files under `%LOCALAPPDATA%`.
pub fn detect_bookmark_files() -> Vec<(String, PathBuf)> {
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return Vec::new();
    };

    let browser_roots = [
        ("Brave", r"BraveSoftware\Brave-Browser\User Data"),
        ("Edge", r"Microsoft\Edge\User Data"),
        ("Chrome", r"Google\Chrome\User Data"),
    ];

    let mut found = Vec::new();
    for (browser_name, rel_root) in browser_roots {
        let user_data = local_app_data.join(rel_root);
        if !user_data.is_dir() {
            continue;
        }

        let default_bm = user_data.join("Default").join("Bookmarks");
        if default_bm.is_file() {
            found.push((browser_name.to_string(), default_bm));
        }

        if let Ok(entries) = std::fs::read_dir(&user_data) {
            for entry in entries.flatten() {
                let p = entry.path();
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if p.is_dir() && name.starts_with("Profile ") {
                    let bm = p.join("Bookmarks");
                    if bm.is_file() {
                        found.push((browser_name.to_string(), bm));
                    }
                }
            }
        }
    }

    found
}

/// Recursively parses Chromium `Bookmarks` JSON trees into flat `BookmarkEntry` items.
pub fn parse_chromium_bookmarks_json(browser: &str, raw_json: &str) -> Vec<BookmarkEntry> {
    let Ok(root_val) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };
    let Some(roots) = root_val.get("roots").and_then(|v| v.as_object()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for (_root_key, node) in roots {
        collect_bookmark_node(browser, node, &[], &mut out);
    }
    out
}

fn collect_bookmark_node(
    browser: &str,
    node: &Value,
    folder_stack: &[String],
    out: &mut Vec<BookmarkEntry>,
) {
    let node_type = node.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let name = node
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    if node_type == "url" {
        let url = node
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !url.is_empty() && !name.is_empty() {
            out.push(BookmarkEntry {
                id: 0,
                browser: browser.to_string(),
                folder_path: folder_stack.join(" / "),
                title: name,
                url,
            });
        }
        return;
    }

    if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
        let mut next_stack = folder_stack.to_vec();
        if !name.is_empty() {
            next_stack.push(name);
        }
        for child in children {
            collect_bookmark_node(browser, child, &next_stack, out);
        }
    }
}

pub fn load_all_browser_bookmarks() -> Vec<BookmarkEntry> {
    let files = detect_bookmark_files();
    let mut all = Vec::new();
    let mut seen_urls = HashSet::new();

    for (browser, path) in files {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        for item in parse_chromium_bookmarks_json(&browser, &raw) {
            if seen_urls.insert(item.url.clone()) {
                all.push(item);
            }
        }
    }

    all
}

pub fn sync_bookmarks_now(conn: &Connection, cache: &BookmarkCache) -> usize {
    let parsed = load_all_browser_bookmarks();
    let count = parsed.len();
    if let Ok(mut guard) = cache.0.write() {
        *guard = parsed.clone();
    }
    if let Err(err) = db::replace_bookmarks(conn, &parsed) {
        tracing::warn!("Failed to sync browser bookmarks into SQLite: {err}");
    }
    count
}

/// Fast <1 ms in-memory matching for Tier 1 bookmark suggestions and quick launch.
pub fn match_bookmarks_in_memory(
    cache: &BookmarkCache,
    query: &str,
    limit: usize,
) -> Vec<BookmarkEntry> {
    let clean = query.trim().to_lowercase();
    if clean.is_empty() {
        return Vec::new();
    }

    let Ok(guard) = cache.0.read() else {
        return Vec::new();
    };

    let tokens: Vec<&str> = clean.split_whitespace().collect();
    let mut scored: Vec<(i32, &BookmarkEntry)> = Vec::new();

    for item in guard.iter() {
        let title_lower = item.title.to_lowercase();
        let url_lower = item.url.to_lowercase();
        let folder_lower = item.folder_path.to_lowercase();

        let all_tokens_match = tokens.iter().all(|tok| {
            title_lower.contains(tok) || url_lower.contains(tok) || folder_lower.contains(tok)
        });
        if !all_tokens_match {
            continue;
        }

        let rank = if title_lower == clean {
            0
        } else if title_lower.starts_with(&clean) {
            1
        } else if title_lower.contains(&clean) {
            2
        } else {
            3
        };
        scored.push((rank, item));
    }

    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.title.len().cmp(&b.1.title.len())));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, item)| item.clone())
        .collect()
}

/// Watches Chromium `Bookmarks` files via `notify` (zero polling) and reloads on change.
pub fn spawn_bookmark_watcher(db_path: PathBuf, cache: Arc<BookmarkCache>) {
    let _ = std::thread::Builder::new()
        .name("manuu-bookmarks".to_string())
        .spawn(move || {
            #[cfg(windows)]
            unsafe {
                use windows::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                };
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
            }

            let Ok(conn) = db::open_wal_connection(&db_path) else {
                return;
            };

            let count = sync_bookmarks_now(&conn, &cache);
            tracing::info!("Indexed {count} local browser bookmark(s)");

            let bm_files = detect_bookmark_files();
            if bm_files.is_empty() {
                return;
            }

            let (tx, rx) = std::sync::mpsc::channel();
            let Ok(mut debouncer) = new_debouncer(Duration::from_secs(2), tx) else {
                return;
            };

            let mut watched_dirs: HashSet<PathBuf> = HashSet::new();
            for (_browser, bm_path) in &bm_files {
                if let Some(parent) = bm_path.parent() {
                    if watched_dirs.insert(parent.to_path_buf()) {
                        let _ = debouncer
                            .watcher()
                            .watch(parent, RecursiveMode::NonRecursive);
                    }
                }
            }

            while let Ok(res) = rx.recv() {
                if let Ok(events) = res {
                    let touched_bookmarks = events.iter().any(|ev| {
                        ev.path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.eq_ignore_ascii_case("Bookmarks"))
                            .unwrap_or(false)
                    });
                    if touched_bookmarks {
                        let updated = sync_bookmarks_now(&conn, &cache);
                        tracing::info!("Reloaded {updated} browser bookmark(s)");
                    }
                }
            }
        });
}
