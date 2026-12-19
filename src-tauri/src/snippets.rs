use crate::clipboard;
use crate::db::{self, SnippetRecord};
use crate::sysctrl;
use crate::utils_cmd;
use chrono::Local;
use rusqlite::Connection;

/// Expands `{{date}}`, `{{time}}`, `{{clipboard}}`, and `{{uuid}}` inside a snippet body.
pub fn expand_snippet_placeholders(body: &str, clipboard_override: Option<&str>) -> String {
    let mut out = body.to_string();

    if out.contains("{{date}}") || out.contains("{{time}}") {
        let now = Local::now();
        out = out.replace("{{date}}", &now.format("%Y-%m-%d").to_string());
        out = out.replace("{{time}}", &now.format("%H:%M").to_string());
    }

    if out.contains("{{clipboard}}") {
        let clip_val = match clipboard_override {
            Some(v) => v.to_string(),
            None => clipboard::get_clipboard_text().unwrap_or_default(),
        };
        out = out.replace("{{clipboard}}", &clip_val);
    }

    while out.contains("{{uuid}}") {
        out = out.replacen("{{uuid}}", &utils_cmd::generate_uuid_v4(), 1);
    }

    out
}

/// Expands a saved snippet, copies it to clipboard, increments `use_count`, and optionally auto-pastes.
pub fn execute_snippet(
    conn: &Connection,
    snippet: &SnippetRecord,
    last_hwnd: Option<isize>,
) -> Result<(String, bool), String> {
    let expanded = expand_snippet_placeholders(&snippet.body, None);
    clipboard::set_clipboard_text(&expanded)?;
    let _ = db::increment_snippet_use_count(conn, snippet.id);

    let auto_paste = db::is_auto_paste_snippets_enabled(conn);
    if auto_paste {
        std::thread::spawn(move || {
            let _ = sysctrl::restore_focus_and_paste(last_hwnd);
        });
    }

    Ok((expanded, auto_paste))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_date_time_clipboard_and_uuid() {
        let raw = "Date: {{date}} | Time: {{time}} | Clip: {{clipboard}} | ID: {{uuid}}";
        let out = expand_snippet_placeholders(raw, Some("COPIED_VAL"));
        assert!(out.contains("Date: 20"));
        assert!(out.contains("Clip: COPIED_VAL"));
        assert!(!out.contains("{{date}}"));
        assert!(!out.contains("{{time}}"));
        assert!(!out.contains("{{clipboard}}"));
        assert!(!out.contains("{{uuid}}"));
    }
}
