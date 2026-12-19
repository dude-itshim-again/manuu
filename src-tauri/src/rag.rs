use crate::db::{self, ActivityWindowData, MemorySearchHit};
use chrono::{Duration as ChronoDuration, Local, TimeZone, Utc};
use futures_util::StreamExt;
use reqwest::Client;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use url::{Host, Url};

pub const DEFAULT_LLM_BASE_URL: &str = "http://127.0.0.1:11434/v1";
pub const DEFAULT_LLM_MODEL: &str = "qwen2.5:3b";
pub const DEFAULT_MAX_SOURCES: usize = 6;
pub const MAX_CONTEXT_CHARS: usize = 6000;

#[derive(Clone, Default)]
pub struct RagControl {
    pub cancel_flag: Arc<AtomicBool>,
    pub active_request_id: Arc<AtomicU64>,
}

impl RagControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start_new_request(&self) -> u64 {
        self.cancel_flag.store(false, Ordering::SeqCst);
        self.active_request_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmSettingsDto {
    pub base_url: String,
    pub model: String,
    pub max_sources: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmHealthResult {
    pub online: bool,
    pub base_url: String,
    pub available_models: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RagSourceItem {
    pub index: usize,
    pub kind: String,
    pub title: String,
    pub capture_id: Option<i64>,
    pub image_path: Option<String>,
    pub source_path: Option<String>,
    pub file_path: Option<String>,
    pub page_number: Option<i64>,
    pub timestamp: String,
    pub app_name: String,
    pub excerpt: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RagSourcesPayload {
    pub request_id: u64,
    pub sources: Vec<RagSourceItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RagTokenPayload {
    pub request_id: u64,
    pub token: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RagDonePayload {
    pub request_id: u64,
    pub cancelled: bool,
    pub offline: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecapDonePayload {
    pub request_id: u64,
    pub range_label: String,
    pub cancelled: bool,
    pub offline: bool,
    pub error: Option<String>,
}

/// Hard localhost-only privacy boundary: allows ONLY `http` on loopback (`127.0.0.1`, `localhost`, `::1`).
pub fn validate_localhost_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Local LLM URL cannot be empty.".to_string());
    }

    let parsed = Url::parse(trimmed).map_err(|e| format!("Invalid LLM URL '{trimmed}': {e}"))?;

    if parsed.scheme() != "http" {
        return Err(format!(
            "Blocked non-local LLM scheme '{}': only plain http:// on localhost/127.0.0.1/::1 is allowed.",
            parsed.scheme()
        ));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Blocked LLM URL containing embedded credentials.".to_string());
    }

    let host_allowed = match parsed.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => false,
    };

    if !host_allowed {
        return Err(format!(
            "Blocked external LLM host '{}': private memory data may only be sent to 127.0.0.1, localhost, or ::1.",
            parsed.host_str().unwrap_or("<none>")
        ));
    }

    Ok(parsed)
}

fn endpoint_join(base: &Url, segment: &str) -> String {
    let trimmed = base.as_str().trim_end_matches('/');
    let seg = segment.trim_start_matches('/');
    format!("{trimmed}/{seg}")
}

pub fn load_llm_settings(conn: &Connection) -> LlmSettingsDto {
    let base_url = db::get_setting(conn, "llm_base_url")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_LLM_BASE_URL.to_string());
    let model = db::get_setting(conn, "llm_model")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_LLM_MODEL.to_string());
    let max_sources = db::get_setting(conn, "rag_max_sources")
        .ok()
        .flatten()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_SOURCES)
        .clamp(1, 12);

    LlmSettingsDto {
        base_url,
        model,
        max_sources,
    }
}

/// Checks `<llm_base_url>/models` with a 1.5-second timeout after enforcing localhost validation.
pub async fn check_local_llm(base_url: &str) -> Result<LlmHealthResult, String> {
    let validated = validate_localhost_url(base_url)?;
    let models_url = endpoint_join(&validated, "models");

    let client = Client::builder()
        .timeout(Duration::from_millis(1500))
        .build()
        .map_err(|e| format!("Failed to construct HTTP client: {e}"))?;

    let resp = match client.get(&models_url).send().await {
        Ok(r) => r,
        Err(err) => {
            return Ok(LlmHealthResult {
                online: false,
                base_url: validated.to_string(),
                available_models: Vec::new(),
                error: Some(format!("Local LLM offline at {models_url}: {err}")),
            });
        }
    };

    if !resp.status().is_success() {
        return Ok(LlmHealthResult {
            online: false,
            base_url: validated.to_string(),
            available_models: Vec::new(),
            error: Some(format!("Local LLM returned HTTP {}", resp.status())),
        });
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid /models JSON from local LLM: {e}"))?;

    let mut available_models = Vec::new();
    if let Some(arr) = body.get("data").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                available_models.push(id.to_string());
            }
        }
    } else if let Some(arr) = body.get("models").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                available_models.push(name.to_string());
            }
        }
    }

    Ok(LlmHealthResult {
        online: true,
        base_url: validated.to_string(),
        available_models,
        error: None,
    })
}

/// Formats retrieved RRF hits into a strict character-budgeted context block with `[1]..[N]` labels.
pub fn build_cited_context(
    hits: &[MemorySearchHit],
    max_chars: usize,
) -> (Vec<RagSourceItem>, String) {
    if hits.is_empty() || max_chars < 64 {
        return (Vec::new(), String::new());
    }

    let mut sources = Vec::new();
    let mut context = String::new();
    let per_item_target = (max_chars / hits.len().max(1)).max(220);

    for hit in hits {
        let next_idx = sources.len() + 1;
        let kind = match hit.result_kind.as_str() {
            "file" => {
                if hit.file_type.as_deref() == Some("pdf") {
                    if let Some(p) = hit.page_number {
                        format!("PDF p.{p}")
                    } else {
                        "PDF".to_string()
                    }
                } else {
                    "File".to_string()
                }
            }
            "clip" => "Clip".to_string(),
            _ => "Screen".to_string(),
        };

        let ts_short: String = hit.captured_at.chars().take(19).collect();
        let header = format!(
            "[{next_idx}] ({kind} | {ts_short} | {} | {})\n",
            hit.app_name, hit.window_title
        );

        let remaining = max_chars.saturating_sub(context.len());
        let sep_len = if context.is_empty() { 0 } else { 2 };
        if remaining <= sep_len + header.len() + 16 {
            break;
        }

        let excerpt_budget = (remaining - sep_len - header.len()).min(per_item_target);
        let raw_text = if hit.ocr_text.trim().is_empty() {
            hit.snippet.as_str()
        } else {
            hit.ocr_text.as_str()
        };
        let compact = raw_text.split_whitespace().collect::<Vec<_>>().join(" ");
        let body: String = compact.chars().take(excerpt_budget).collect();

        if !context.is_empty() {
            context.push_str("\n\n");
        }
        context.push_str(&header);
        context.push_str(&body);

        let source_kind = match hit.result_kind.as_str() {
            "file" => {
                if hit.file_type.as_deref() == Some("pdf") {
                    "PDF".to_string()
                } else {
                    "File".to_string()
                }
            }
            "clip" => "Clip".to_string(),
            _ => "Screen".to_string(),
        };

        sources.push(RagSourceItem {
            index: next_idx,
            kind: source_kind,
            title: hit.window_title.clone(),
            capture_id: if hit.result_kind == "screen" {
                Some(hit.id)
            } else {
                None
            },
            image_path: if hit.image_path.trim().is_empty() {
                None
            } else {
                Some(hit.image_path.clone())
            },
            source_path: hit.source_path.clone(),
            file_path: hit.file_path.clone(),
            page_number: hit.page_number,
            timestamp: hit.captured_at.clone(),
            app_name: hit.app_name.clone(),
            excerpt: body,
        });
    }

    // Defensive cap in case multi-byte char lengths differed slightly, though char count <= max_chars.
    if context.len() > max_chars {
        context = context.chars().take(max_chars).collect();
    }

    (sources, context)
}

pub fn spawn_ask_memory(
    question: String,
    hits: Vec<MemorySearchHit>,
    settings: LlmSettingsDto,
    app: AppHandle,
    rag_ctrl: RagControl,
) -> Result<u64, String> {
    let validated = validate_localhost_url(&settings.base_url)?;
    let req_id = rag_ctrl.start_new_request();
    let (sources, context_block) = build_cited_context(&hits, MAX_CONTEXT_CHARS);

    let _ = app.emit(
        "rag_sources",
        RagSourcesPayload {
            request_id: req_id,
            sources: sources.clone(),
        },
    );

    if sources.is_empty() {
        let _ = app.emit(
            "rag_token",
            RagTokenPayload {
                request_id: req_id,
                token: "Your memory index does not have matching screen captures, local files, or clipboard snippets for that question.".to_string(),
            },
        );
        let _ = app.emit(
            "rag_done",
            RagDonePayload {
                request_id: req_id,
                cancelled: false,
                offline: false,
                error: None,
            },
        );
        return Ok(req_id);
    }

    let chat_url = endpoint_join(&validated, "chat/completions");
    let model = settings.model;
    let cancel_flag = rag_ctrl.cancel_flag.clone();
    let active_id = rag_ctrl.active_request_id.clone();

    let system_prompt = "You are a strict local-first memory assistant. Answer concisely using ONLY the numbered memory context below. Cite supporting sources inline like [1], [2]. If the context does not contain the answer, clearly say so without guessing.";
    let user_prompt = format!("Question: {question}\n\nMemory Context:\n{context_block}");

    tauri::async_runtime::spawn(async move {
        let res = stream_chat_completion(
            &chat_url,
            &model,
            system_prompt,
            &user_prompt,
            req_id,
            &cancel_flag,
            &active_id,
            |tok| {
                let _ = app.emit(
                    "rag_token",
                    RagTokenPayload {
                        request_id: req_id,
                        token: tok.to_string(),
                    },
                );
            },
        )
        .await;

        let cancelled = cancel_flag.load(Ordering::Relaxed)
            || active_id.load(Ordering::Relaxed) != req_id;
        match res {
            Ok(()) => {
                let _ = app.emit(
                    "rag_done",
                    RagDonePayload {
                        request_id: req_id,
                        cancelled,
                        offline: false,
                        error: None,
                    },
                );
            }
            Err(StreamError::Offline(msg)) => {
                let _ = app.emit(
                    "rag_done",
                    RagDonePayload {
                        request_id: req_id,
                        cancelled: false,
                        offline: true,
                        error: Some(msg),
                    },
                );
            }
            Err(StreamError::Failed(msg)) => {
                let _ = app.emit(
                    "rag_done",
                    RagDonePayload {
                        request_id: req_id,
                        cancelled: false,
                        offline: false,
                        error: Some(msg),
                    },
                );
            }
        }
    });

    Ok(req_id)
}

pub fn compute_recap_window(range: &str) -> (String, String, String) {
    let now_utc = Utc::now();
    let now_local = Local::now();
    let today_start_local = now_local
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| Local.from_local_datetime(&dt).single())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or(now_utc - ChronoDuration::hours(24));

    match range.trim().to_lowercase().as_str() {
        "2h" | "last_2_hours" | "last 2 hours" => (
            (now_utc - ChronoDuration::hours(2)).to_rfc3339(),
            now_utc.to_rfc3339(),
            "Last 2 Hours".to_string(),
        ),
        "yesterday" => (
            (today_start_local - ChronoDuration::days(1)).to_rfc3339(),
            today_start_local.to_rfc3339(),
            "Yesterday".to_string(),
        ),
        _ => (
            today_start_local.to_rfc3339(),
            now_utc.to_rfc3339(),
            "Today".to_string(),
        ),
    }
}

pub fn format_fallback_recap(range_label: &str, data: &ActivityWindowData) -> String {
    let mut md = format!("## What You Worked On ({range_label})\n");
    if data.total_captures == 0 && data.indexed_files.is_empty() && data.clipboard_highlights.is_empty() {
        md.push_str("- No recorded screen captures, file changes, or clipboard items in this window.\n");
        return md;
    }

    if data.top_apps.is_empty() {
        md.push_str("- No foreground app activity captured.\n");
    } else {
        for app in data.top_apps.iter().take(6) {
            md.push_str(&format!("- **{}** ({} captures)\n", app.app_name, app.capture_count));
        }
    }

    md.push_str("\n## Key Files & Links\n");
    let mut listed = 0usize;
    for f in data.indexed_files.iter().take(8) {
        md.push_str(&format!("- `{f}`\n"));
        listed += 1;
    }
    for src in data.visited_sources.iter().take(10) {
        md.push_str(&format!("- {src}\n"));
        listed += 1;
    }
    if listed == 0 {
        md.push_str("- No external URLs or file paths recorded.\n");
    }

    md.push_str("\n## Open Threads\n");
    if data.ocr_highlights.is_empty() {
        md.push_str("- Start a local LLM (`Ollama` or `llama-server`) for AI synthesis of OCR highlights.\n");
    } else {
        for h in data.ocr_highlights.iter().take(5) {
            md.push_str(&format!("- {h}\n"));
        }
    }
    md
}

pub fn spawn_generate_recap(
    range_label: String,
    activity: ActivityWindowData,
    settings: LlmSettingsDto,
    app: AppHandle,
    rag_ctrl: RagControl,
) -> Result<u64, String> {
    let validated = validate_localhost_url(&settings.base_url)?;
    let req_id = rag_ctrl.start_new_request();

    if activity.total_captures == 0
        && activity.indexed_files.is_empty()
        && activity.clipboard_highlights.is_empty()
    {
        let fallback = format_fallback_recap(&range_label, &activity);
        let _ = app.emit(
            "recap_token",
            RagTokenPayload {
                request_id: req_id,
                token: fallback,
            },
        );
        let _ = app.emit(
            "recap_done",
            RecapDonePayload {
                request_id: req_id,
                range_label,
                cancelled: false,
                offline: false,
                error: None,
            },
        );
        return Ok(req_id);
    }

    let chat_url = endpoint_join(&validated, "chat/completions");
    let model = settings.model;
    let cancel_flag = rag_ctrl.cancel_flag.clone();
    let active_id = rag_ctrl.active_request_id.clone();

    let mut activity_summary = format!(
        "Period: {range_label}\nTotal Screen Captures: {}\n\nTop Apps:\n",
        activity.total_captures
    );
    for a in &activity.top_apps {
        activity_summary.push_str(&format!("- {} ({})\n", a.app_name, a.capture_count));
    }
    activity_summary.push_str("\nVisited URLs / Windows:\n");
    for s in activity.visited_sources.iter().take(15) {
        activity_summary.push_str(&format!("- {s}\n"));
    }
    activity_summary.push_str("\nModified Files:\n");
    for f in activity.indexed_files.iter().take(12) {
        activity_summary.push_str(&format!("- {f}\n"));
    }
    activity_summary.push_str("\nOCR Highlights:\n");
    for h in &activity.ocr_highlights {
        if activity_summary.len() + h.len() + 4 > MAX_CONTEXT_CHARS {
            break;
        }
        activity_summary.push_str(&format!("- {h}\n"));
    }

    let system_prompt = "Summarize the user's local activity concisely in Markdown using ONLY the provided telemetry. Use exact headings: ## What You Worked On, ## Key Files & Links, ## Open Threads.";

    tauri::async_runtime::spawn(async move {
        let res = stream_chat_completion(
            &chat_url,
            &model,
            system_prompt,
            &activity_summary,
            req_id,
            &cancel_flag,
            &active_id,
            |tok| {
                let _ = app.emit(
                    "recap_token",
                    RagTokenPayload {
                        request_id: req_id,
                        token: tok.to_string(),
                    },
                );
            },
        )
        .await;

        let cancelled = cancel_flag.load(Ordering::Relaxed)
            || active_id.load(Ordering::Relaxed) != req_id;

        match res {
            Ok(()) => {
                let _ = app.emit(
                    "recap_done",
                    RecapDonePayload {
                        request_id: req_id,
                        range_label,
                        cancelled,
                        offline: false,
                        error: None,
                    },
                );
            }
            Err(StreamError::Offline(msg)) => {
                let fallback = format_fallback_recap(&range_label, &activity);
                let _ = app.emit(
                    "recap_token",
                    RagTokenPayload {
                        request_id: req_id,
                        token: fallback,
                    },
                );
                let _ = app.emit(
                    "recap_done",
                    RecapDonePayload {
                        request_id: req_id,
                        range_label,
                        cancelled: false,
                        offline: true,
                        error: Some(msg),
                    },
                );
            }
            Err(StreamError::Failed(msg)) => {
                let _ = app.emit(
                    "recap_done",
                    RecapDonePayload {
                        request_id: req_id,
                        range_label,
                        cancelled: false,
                        offline: false,
                        error: Some(msg),
                    },
                );
            }
        }
    });

    Ok(req_id)
}

enum StreamError {
    Offline(String),
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
async fn stream_chat_completion<F>(
    chat_url: &str,
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    req_id: u64,
    cancel_flag: &AtomicBool,
    active_id: &AtomicU64,
    mut on_token: F,
) -> Result<(), StreamError>
where
    F: FnMut(&str),
{
    // Re-validate right before every outbound HTTP call.
    validate_localhost_url(chat_url).map_err(StreamError::Failed)?;

    let client = Client::builder()
        .connect_timeout(Duration::from_millis(1500))
        .build()
        .map_err(|e| StreamError::Failed(format!("HTTP client error: {e}")))?;

    let payload = serde_json::json!({
        "model": model,
        "stream": true,
        "temperature": 0.2,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_prompt }
        ]
    });

    let response = client
        .post(chat_url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| StreamError::Offline(format!("Local LLM unreachable at {chat_url}: {e}")))?;

    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(StreamError::Failed(format!(
            "Local LLM returned HTTP {status}: {text}"
        )));
    }

    let mut stream = response.bytes_stream();
    let mut line_buf = String::new();

    while let Some(chunk_res) = stream.next().await {
        if cancel_flag.load(Ordering::Relaxed) || active_id.load(Ordering::Relaxed) != req_id {
            break;
        }

        let chunk = chunk_res.map_err(|e| StreamError::Failed(format!("Stream read error: {e}")))?;
        let chunk_str = String::from_utf8_lossy(&chunk);
        line_buf.push_str(&chunk_str);

        while let Some(nl_pos) = line_buf.find('\n') {
            let line = line_buf[..nl_pos].trim().to_string();
            line_buf.drain(..=nl_pos);

            if line.is_empty() || line.starts_with(':') {
                continue;
            }

            let data_payload = line.strip_prefix("data:").map(str::trim).unwrap_or(&line);
            if data_payload == "[DONE]" {
                return Ok(());
            }

            if let Ok(json) = serde_json::from_str::<serde_json::Value>(data_payload) {
                if let Some(tok) = extract_stream_delta(&json) {
                    if !tok.is_empty() {
                        on_token(&tok);
                    }
                }
            }
        }
    }

    if !line_buf.trim().is_empty()
        && !cancel_flag.load(Ordering::Relaxed)
        && active_id.load(Ordering::Relaxed) == req_id
    {
        let tail = line_buf.trim();
        let data_payload = tail.strip_prefix("data:").map(str::trim).unwrap_or(tail);
        if data_payload != "[DONE]" {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(data_payload) {
                if let Some(tok) = extract_stream_delta(&json) {
                    if !tok.is_empty() {
                        on_token(&tok);
                    }
                }
            }
        }
    }

    Ok(())
}

fn extract_stream_delta(val: &serde_json::Value) -> Option<String> {
    if let Some(content) = val
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c0| c0.get("delta"))
        .and_then(|d| d.get("content"))
        .and_then(|s| s.as_str())
    {
        return Some(content.to_string());
    }
    if let Some(content) = val
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c0| c0.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|s| s.as_str())
    {
        return Some(content.to_string());
    }
    None
}
