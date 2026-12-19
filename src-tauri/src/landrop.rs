use crate::clipboard;
use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::OsRng;
use chrono::{Duration as ChronoDuration, Utc};
use qrcode::render::svg;
use qrcode::QrCode;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tiny_http::{Header, Method, Response, Server, StatusCode};

pub const MAX_UPLOAD_BYTES: usize = 500 * 1024 * 1024;
const IDLE_TIMEOUT_SECS: u64 = 300;
static NEXT_DROP_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DropPayload {
    File {
        path: String,
        file_name: String,
        size_bytes: u64,
    },
    Text {
        text: String,
    },
    InboxOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanDropSessionDto {
    pub session_id: u64,
    pub url: String,
    pub svg_qr: String,
    pub expires_at: String,
    pub share_mode: String,
    pub share_label: String,
    pub download_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LanDropReceivedEvent {
    pub session_id: u64,
    pub kind: String,
    pub label: String,
    pub saved_path: Option<String>,
}

struct ActiveDropHandle {
    #[allow(dead_code)]
    session_id: u64,
    server: Arc<Server>,
    stop_flag: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct LanDropState(Mutex<Option<ActiveDropHandle>>);

impl LanDropState {
    pub fn stop(&self) -> bool {
        let taken = self.0.lock().ok().and_then(|mut g| g.take());
        if let Some(handle) = taken {
            handle.stop_flag.store(true, Ordering::SeqCst);
            handle.server.unblock();
            true
        } else {
            false
        }
    }
}

/// Validates that a request path carries the exact `/s/<token>` prefix.
pub fn verify_session_token(request_url: &str, expected_token: &str) -> bool {
    if expected_token.is_empty() {
        return false;
    }
    let path_only = request_url.split('?').next().unwrap_or("");
    let rest = match path_only.strip_prefix("/s/") {
        Some(r) => r,
        None => return false,
    };
    let seg = rest.split('/').next().unwrap_or("");
    seg == expected_token
}

/// Strips directory prefixes, traversal sequences, and illegal Windows filename characters.
pub fn sanitize_upload_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let mut cleaned: String = base
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
        .collect();

    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }
    let cleaned = cleaned.trim_matches(['.', ' ']).to_string();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return format!("drop_{}.bin", Utc::now().timestamp_millis());
    }

    let stem_upper = cleaned
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    let is_reserved = matches!(
        stem_upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    );
    if is_reserved {
        return format!("drop_{cleaned}");
    }

    cleaned
}

pub fn resolve_omnidrops_dir() -> PathBuf {
    let base = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Downloads").join("OmniDrops")
}

fn generate_hex_token_128bit() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(32);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn detect_lan_ipv4() -> Result<String, String> {
    match local_ip_address::local_ip() {
        Ok(IpAddr::V4(v4)) if !v4.is_loopback() => Ok(v4.to_string()),
        Ok(_) | Err(_) => {
            if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
                for (_name, ip) in ifaces {
                    if let IpAddr::V4(v4) = ip {
                        if !v4.is_loopback() && !v4.is_link_local() {
                            return Ok(v4.to_string());
                        }
                    }
                }
            }
            Err("No active LAN IPv4 address detected (connect laptop and phone to the same Wi-Fi).".to_string())
        }
    }
}

pub fn start_landrop(
    payload: DropPayload,
    app: AppHandle,
    state: &LanDropState,
) -> Result<LanDropSessionDto, String> {
    let _ = state.stop();

    let lan_ip = detect_lan_ipv4()?;
    let server = Server::http("0.0.0.0:0")
        .map_err(|e| format!("Failed to bind ephemeral LAN HTTP server: {e}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .ok_or_else(|| "Unable to determine ephemeral LAN server port".to_string())?;

    let token = generate_hex_token_128bit();
    let url = format!("http://{lan_ip}:{port}/s/{token}");

    let code = QrCode::new(url.as_bytes())
        .map_err(|e| format!("Failed to generate QR code: {e}"))?;
    let svg_qr = code
        .render::<svg::Color>()
        .min_dimensions(196, 196)
        .dark_color(svg::Color("#0f172a"))
        .light_color(svg::Color("#ffffff"))
        .build();

    let download_dir = resolve_omnidrops_dir();
    let _ = std::fs::create_dir_all(&download_dir);

    let (share_mode, share_label) = match &payload {
        DropPayload::File {
            file_name,
            size_bytes,
            ..
        } => ("file".to_string(), format!("{file_name} ({} KB)", (size_bytes / 1024).max(1))),
        DropPayload::Text { text } => {
            let preview: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
            ("text".to_string(), format!("Clipboard: {preview}"))
        }
        DropPayload::InboxOnly => ("inbox".to_string(), "Phone -> Laptop Dropbox".to_string()),
    };

    let session_id = NEXT_DROP_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let expires_at = (Utc::now() + ChronoDuration::seconds(IDLE_TIMEOUT_SECS as i64)).to_rfc3339();

    let server_arc = Arc::new(server);
    let stop_flag = Arc::new(AtomicBool::new(false));

    {
        let mut guard = state
            .0
            .lock()
            .map_err(|_| "LAN Drop state lock poisoned".to_string())?;
        *guard = Some(ActiveDropHandle {
            session_id,
            server: server_arc.clone(),
            stop_flag: stop_flag.clone(),
        });
    }

    let thread_server = server_arc.clone();
    let thread_stop = stop_flag.clone();
    let thread_token = token;
    let thread_dir = download_dir.clone();
    let thread_app = app;

    let _ = std::thread::Builder::new()
        .name(format!("manuu-landrop-{session_id}"))
        .spawn(move || {
            run_landrop_loop(
                session_id,
                thread_server,
                thread_stop,
                thread_token,
                payload,
                thread_dir,
                thread_app,
            );
        });

    Ok(LanDropSessionDto {
        session_id,
        url,
        svg_qr,
        expires_at,
        share_mode,
        share_label,
        download_dir: download_dir.to_string_lossy().to_string(),
    })
}

fn run_landrop_loop(
    session_id: u64,
    server: Arc<Server>,
    stop_flag: Arc<AtomicBool>,
    token: String,
    payload: DropPayload,
    download_dir: PathBuf,
    app: AppHandle,
) {
    let mut last_activity = Instant::now();

    loop {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        if last_activity.elapsed() >= Duration::from_secs(IDLE_TIMEOUT_SECS) {
            break;
        }

        let req_opt = match server.recv_timeout(Duration::from_secs(2)) {
            Ok(opt) => opt,
            Err(_) => break,
        };

        let Some(req) = req_opt else {
            continue;
        };

        let req_url = req.url().to_string();
        if !verify_session_token(&req_url, &token) {
            let resp = Response::from_string("403 Forbidden: Invalid or missing session token")
                .with_status_code(StatusCode(403));
            let _ = req.respond(resp);
            continue;
        }

        last_activity = Instant::now();

        let sub_path = req_url
            .split('?')
            .next()
            .unwrap_or("")
            .strip_prefix(&format!("/s/{token}"))
            .unwrap_or("");

        match (req.method(), sub_path) {
            (&Method::Get, "" | "/") => {
                let html = build_mobile_page(&token, &payload);
                let mut resp = Response::from_string(html);
                if let Ok(h) = Header::from_bytes("Content-Type", "text/html; charset=utf-8") {
                    resp = resp.with_header(h);
                }
                let _ = req.respond(resp);
            }
            (&Method::Get, "/download") => {
                serve_download(req, &payload);
            }
            (&Method::Post, "/upload") => {
                handle_multipart_upload(req, &download_dir, session_id, &app);
            }
            (&Method::Post, "/text") => {
                handle_incoming_text(req, session_id, &app);
            }
            _ => {
                let _ = req.respond(Response::from_string("Not Found").with_status_code(StatusCode(404)));
            }
        }
    }

    stop_flag.store(true, Ordering::SeqCst);
    let _ = app.emit("landrop-stopped", session_id);
}

fn serve_download(req: tiny_http::Request, payload: &DropPayload) {
    match payload {
        DropPayload::File {
            path, file_name, ..
        } => {
            let p = Path::new(path);
            match std::fs::File::open(p) {
                Ok(file) => {
                    let mut resp = Response::from_file(file);
                    let safe_name = sanitize_upload_filename(file_name);
                    if let Ok(h) = Header::from_bytes(
                        "Content-Disposition",
                        format!("attachment; filename=\"{safe_name}\""),
                    ) {
                        resp = resp.with_header(h);
                    }
                    if let Ok(h) =
                        Header::from_bytes("Content-Type", "application/octet-stream")
                    {
                        resp = resp.with_header(h);
                    }
                    let _ = req.respond(resp);
                }
                Err(e) => {
                    let _ = req.respond(
                        Response::from_string(format!("File unavailable: {e}"))
                            .with_status_code(StatusCode(404)),
                    );
                }
            }
        }
        DropPayload::Text { text } => {
            let mut resp = Response::from_string(text.clone());
            if let Ok(h) = Header::from_bytes("Content-Type", "text/plain; charset=utf-8") {
                resp = resp.with_header(h);
            }
            let _ = req.respond(resp);
        }
        DropPayload::InboxOnly => {
            let _ = req.respond(
                Response::from_string("No laptop file attached.").with_status_code(StatusCode(404)),
            );
        }
    }
}

fn handle_incoming_text(mut req: tiny_http::Request, session_id: u64, app: &AppHandle) {
    let mut body = String::new();
    let mut limited = req.as_reader().take(128 * 1024);
    if limited.read_to_string(&mut body).is_err() {
        let _ = req.respond(Response::from_string("Invalid UTF-8").with_status_code(StatusCode(400)));
        return;
    }

    let trimmed = body.trim().to_string();
    if trimmed.is_empty() {
        let _ = req.respond(Response::from_string("Empty text").with_status_code(StatusCode(400)));
        return;
    }

    if let Err(e) = clipboard::set_clipboard_text(&trimmed) {
        let _ = req.respond(
            Response::from_string(format!("Clipboard failed: {e}"))
                .with_status_code(StatusCode(500)),
        );
        return;
    }

    let preview: String = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(64)
        .collect();
    let _ = app.emit(
        "landrop-received",
        LanDropReceivedEvent {
            session_id,
            kind: "text".to_string(),
            label: preview,
            saved_path: None,
        },
    );

    let _ = req.respond(Response::from_string("Copied to laptop clipboard"));
}

fn handle_multipart_upload(
    mut req: tiny_http::Request,
    download_dir: &Path,
    session_id: u64,
    app: &AppHandle,
) {
    if let Some(len) = req.body_length() {
        if len > MAX_UPLOAD_BYTES {
            let _ = req.respond(
                Response::from_string("Upload exceeds 500 MB limit")
                    .with_status_code(StatusCode(413)),
            );
            return;
        }
    }

    let content_type = req
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("content-type"))
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();

    let Some(boundary) = extract_boundary(&content_type) else {
        let _ = req.respond(
            Response::from_string("Expected multipart/form-data with boundary")
                .with_status_code(StatusCode(400)),
        );
        return;
    };

    let mut raw = Vec::new();
    let mut limited = req.as_reader().take((MAX_UPLOAD_BYTES + 1024) as u64);
    if limited.read_to_end(&mut raw).is_err() {
        let _ = req.respond(
            Response::from_string("Failed to read upload body").with_status_code(StatusCode(400)),
        );
        return;
    }
    if raw.len() > MAX_UPLOAD_BYTES {
        let _ = req.respond(
            Response::from_string("Upload exceeds 500 MB limit").with_status_code(StatusCode(413)),
        );
        return;
    }

    let saved_files = match parse_and_save_multipart(&raw, &boundary, download_dir) {
        Ok(list) => list,
        Err(err) => {
            let _ = req.respond(Response::from_string(err).with_status_code(StatusCode(400)));
            return;
        }
    };

    if saved_files.is_empty() {
        let _ = req.respond(
            Response::from_string("No file part found in upload").with_status_code(StatusCode(400)),
        );
        return;
    }

    for saved in &saved_files {
        let fname = saved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let _ = app.emit(
            "landrop-received",
            LanDropReceivedEvent {
                session_id,
                kind: "file".to_string(),
                label: fname,
                saved_path: Some(saved.to_string_lossy().to_string()),
            },
        );
    }

    let _ = req.respond(Response::from_string(format!(
        "Saved {} file(s) to OmniDrops",
        saved_files.len()
    )));
}

fn extract_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed
            .strip_prefix("boundary=")
            .or_else(|| trimmed.strip_prefix("BOUNDARY="))
        {
            let b = rest.trim_matches('"').trim();
            if !b.is_empty() {
                return Some(b.to_string());
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|pos| from + pos)
}

fn parse_and_save_multipart(
    body: &[u8],
    boundary: &str,
    download_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(download_dir)
        .map_err(|e| format!("Failed to create OmniDrops folder: {e}"))?;

    let delim = format!("--{boundary}").into_bytes();
    let mut saved = Vec::new();
    let mut cursor = match find_bytes(body, &delim, 0) {
        Some(pos) => pos + delim.len(),
        None => return Ok(saved),
    };

    while cursor < body.len() {
        if body[cursor..].starts_with(b"--") {
            break;
        }
        if body[cursor..].starts_with(b"\r\n") {
            cursor += 2;
        } else if body[cursor..].starts_with(b"\n") {
            cursor += 1;
        }

        let header_end = match find_bytes(body, b"\r\n\r\n", cursor) {
            Some(pos) => pos,
            None => break,
        };
        let header_str = String::from_utf8_lossy(&body[cursor..header_end]);
        let content_start = header_end + 4;

        let next_delim = match find_bytes(body, &delim, content_start) {
            Some(pos) => pos,
            None => break,
        };
        let mut content_end = next_delim;
        if content_end >= 2 && &body[content_end - 2..content_end] == b"\r\n" {
            content_end -= 2;
        } else if content_end >= 1 && body[content_end - 1] == b'\n' {
            content_end -= 1;
        }

        if let Some(raw_filename) = extract_filename_from_headers(&header_str) {
            let safe_name = sanitize_upload_filename(&raw_filename);
            let target = unique_destination_path(download_dir, &safe_name);
            std::fs::write(&target, &body[content_start..content_end])
                .map_err(|e| format!("Failed to save uploaded file '{safe_name}': {e}"))?;
            saved.push(target);
        }

        cursor = next_delim + delim.len();
    }

    Ok(saved)
}

fn extract_filename_from_headers(headers: &str) -> Option<String> {
    for line in headers.lines() {
        let lower = line.to_lowercase();
        if lower.contains("content-disposition:") {
            if let Some(idx) = lower.find("filename=\"") {
                let start = idx + 10;
                if let Some(end_rel) = line[start..].find('"') {
                    return Some(line[start..start + end_rel].to_string());
                }
            }
        }
    }
    None
}

fn unique_destination_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let path_obj = Path::new(filename);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = path_obj.extension().and_then(|e| e.to_str());
    for i in 1..1000 {
        let next_name = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let p = dir.join(next_name);
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{}_{}", Utc::now().timestamp_millis(), filename))
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn build_mobile_page(token: &str, payload: &DropPayload) -> String {
    let shared_section = match payload {
        DropPayload::File {
            file_name,
            size_bytes,
            ..
        } => {
            let safe_name = html_escape(file_name);
            let kb = (*size_bytes / 1024).max(1);
            format!(
                r#"<div class="card">
  <h2>Download from Laptop</h2>
  <p class="meta">{safe_name} · {kb} KB</p>
  <a class="btn primary" href="/s/{token}/download">Download File</a>
</div>"#
            )
        }
        DropPayload::Text { text } => {
            let escaped = html_escape(text);
            format!(
                r#"<div class="card">
  <h2>Shared Clipboard Text</h2>
  <pre id="shared-text">{escaped}</pre>
  <button class="btn primary" onclick="copyText()">Copy Text</button>
</div>"#
            )
        }
        DropPayload::InboxOnly => {
            r#"<div class="card">
  <h2>Laptop Inbox Ready</h2>
  <p class="meta">Send files, photos, or text straight to this Windows laptop.</p>
</div>"#
                .to_string()
        }
    };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Manuu LAN Drop</title>
<style>
  body {{ margin:0; font-family: system-ui, -apple-system, sans-serif; background:#0b0f19; color:#f1f5f9; padding:20px; }}
  .wrap {{ max-width:480px; margin:0 auto; display:flex; flex-direction:column; gap:16px; }}
  h1 {{ font-size:20px; margin:0; color:#f8fafc; }}
  h2 {{ font-size:16px; margin:0 0 8px; color:#e2e8f0; }}
  .sub {{ font-size:13px; color:#94a3b8; margin:4px 0 0; }}
  .card {{ background:#141b2d; border:1px solid rgba(255,255,255,.1); border-radius:14px; padding:16px; display:flex; flex-direction:column; gap:10px; }}
  .meta {{ margin:0; font-size:13px; color:#cbd5e1; word-break:break-all; }}
  pre {{ margin:0; padding:10px; border-radius:8px; background:#090d16; color:#e2e8f0; font-size:13px; white-space:pre-wrap; word-break:break-word; max-height:180px; overflow:auto; }}
  input[type=file], textarea {{ width:100%; box-sizing:border-box; padding:10px; border-radius:10px; border:1px solid rgba(255,255,255,.16); background:#090d16; color:#f8fafc; font-size:14px; }}
  .btn {{ display:inline-block; text-align:center; text-decoration:none; padding:11px 16px; border-radius:10px; border:0; font-weight:600; font-size:14px; cursor:pointer; background:#334155; color:#fff; }}
  .btn.primary {{ background:#4f46e5; }}
  .status {{ font-size:13px; color:#6ee7b7; min-height:18px; }}
</style>
</head>
<body>
<div class="wrap">
  <div>
    <h1>Manuu LAN Drop</h1>
    <p class="sub">Local Wi-Fi · Zero cloud · Session protected</p>
  </div>
  {shared_section}
  <div class="card">
    <h2>Send Files / Photos to Laptop</h2>
    <input id="files" type="file" multiple>
    <button class="btn primary" onclick="uploadFiles()">Upload to Downloads\OmniDrops</button>
    <div id="up-status" class="status"></div>
  </div>
  <div class="card">
    <h2>Send Text to Laptop Clipboard</h2>
    <textarea id="txt" rows="3" placeholder="Paste link or note for your laptop..."></textarea>
    <button class="btn" onclick="sendText()">Send to Clipboard</button>
    <div id="txt-status" class="status"></div>
  </div>
</div>
<script>
async function copyText() {{
  const el = document.getElementById('shared-text');
  if (!el) return;
  try {{ await navigator.clipboard.writeText(el.innerText); }} catch {{}}
}}
async function uploadFiles() {{
  const inp = document.getElementById('files');
  const st = document.getElementById('up-status');
  if (!inp.files.length) {{ st.textContent = 'Select at least one file first.'; return; }}
  const fd = new FormData();
  for (const f of inp.files) fd.append('file', f);
  st.textContent = 'Uploading...';
  const res = await fetch('/s/{token}/upload', {{ method:'POST', body: fd }});
  st.textContent = await res.text();
  inp.value = '';
}}
async function sendText() {{
  const box = document.getElementById('txt');
  const st = document.getElementById('txt-status');
  if (!box.value.trim()) return;
  const res = await fetch('/s/{token}/text', {{ method:'POST', body: box.value }});
  st.textContent = await res.text();
  if (res.ok) box.value = '';
}}
</script>
</body>
</html>"#
    )
}
