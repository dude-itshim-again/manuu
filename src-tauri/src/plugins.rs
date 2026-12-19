use crate::db;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_PLUGIN_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 8_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub trigger: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub output_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredPlugin {
    pub id: String,
    pub name: String,
    pub trigger: String,
    pub command: String,
    pub args: Vec<String>,
    pub timeout_ms: u64,
    pub output_mode: String,
    pub plugin_dir: String,
    pub trusted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginJsonItem {
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub copy_text: Option<String>,
    #[serde(default)]
    pub open_target: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub enum PluginExecResult {
    Text(String),
    Items(Vec<PluginJsonItem>),
}

pub struct PluginRegistry(pub Mutex<Vec<DiscoveredPlugin>>);

impl Default for PluginRegistry {
    fn default() -> Self {
        Self(Mutex::new(Vec::new()))
    }
}

/// Validates manifest fields and ensures script/path arguments cannot escape `plugin_dir`.
pub fn validate_manifest(manifest: &PluginManifest, plugin_dir: &Path) -> Result<DiscoveredPlugin, String> {
    let id = manifest.id.trim();
    let name = manifest.name.trim();
    let trigger = manifest.trigger.trim().to_lowercase();
    let command = manifest.command.trim();

    if id.is_empty() || id.contains(['/', '\\', ' ']) {
        return Err("Invalid plugin 'id': must be a non-empty identifier without spaces or slashes.".to_string());
    }
    if name.is_empty() {
        return Err(format!("Plugin '{id}' has an empty 'name'."));
    }
    if trigger.is_empty() || trigger.contains(char::is_whitespace) || trigger.starts_with('?') || trigger.starts_with('!') {
        return Err(format!("Plugin '{id}' has an invalid 'trigger'."));
    }
    if command.is_empty() {
        return Err(format!("Plugin '{id}' has an empty 'command'."));
    }

    if command.contains(['/', '\\']) {
        validate_path_inside_plugin_dir(command, plugin_dir)?;
    }

    for arg in &manifest.args {
        if arg == "{{query}}" {
            continue;
        }
        let lower = arg.to_lowercase();
        let looks_like_path = arg.contains("..")
            || arg.contains('/')
            || arg.contains('\\')
            || lower.ends_with(".ps1")
            || lower.ends_with(".py")
            || lower.ends_with(".js")
            || lower.ends_with(".bat")
            || lower.ends_with(".cmd")
            || lower.ends_with(".sh")
            || lower.ends_with(".exe");
        if looks_like_path {
            validate_path_inside_plugin_dir(arg, plugin_dir)?;
        }
    }

    let output_mode = manifest
        .output_mode
        .as_deref()
        .unwrap_or("text")
        .trim()
        .to_lowercase();
    if output_mode != "text" && output_mode != "json" {
        return Err(format!(
            "Plugin '{id}' unsupported output_mode '{output_mode}' (expected 'text' or 'json')."
        ));
    }

    let timeout_ms = manifest
        .timeout_ms
        .unwrap_or(DEFAULT_PLUGIN_TIMEOUT_MS)
        .clamp(500, MAX_PLUGIN_TIMEOUT_MS);

    Ok(DiscoveredPlugin {
        id: id.to_string(),
        name: name.to_string(),
        trigger,
        command: command.to_string(),
        args: manifest.args.clone(),
        timeout_ms,
        output_mode,
        plugin_dir: plugin_dir.to_string_lossy().to_string(),
        trusted: false,
    })
}

fn validate_path_inside_plugin_dir(raw_path: &str, plugin_dir: &Path) -> Result<(), String> {
    let p = Path::new(raw_path);
    if p.is_absolute() {
        return Err(format!(
            "Plugin path '{raw_path}' cannot be absolute; paths must be relative inside the plugin folder."
        ));
    }

    for comp in p.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(format!(
                "Plugin path '{raw_path}' escapes plugin directory via parent/root traversal."
            ));
        }
    }

    let joined = plugin_dir.join(p);
    if plugin_dir.exists() && joined.exists() {
        if let (Ok(canon_root), Ok(canon_target)) =
            (std::fs::canonicalize(plugin_dir), std::fs::canonicalize(&joined))
        {
            if !canon_target.starts_with(&canon_root) {
                return Err(format!(
                    "Plugin path '{raw_path}' resolves outside plugin directory."
                ));
            }
        }
    }

    Ok(())
}

/// Seeds one safe starter plugin (`ip-info`) on first run if `plugins/` is empty.
pub fn ensure_starter_plugin(plugins_dir: &Path) {
    if std::fs::create_dir_all(plugins_dir).is_err() {
        return;
    }

    let has_any_subdir = std::fs::read_dir(plugins_dir)
        .ok()
        .map(|entries| entries.flatten().any(|e| e.path().is_dir()))
        .unwrap_or(false);
    if has_any_subdir {
        return;
    }

    let starter_dir = plugins_dir.join("ip-info");
    if std::fs::create_dir_all(&starter_dir).is_err() {
        return;
    }

    let manifest = r#"{
  "id": "ip-info",
  "name": "Local Network IP Info",
  "trigger": "ipinfo",
  "command": "powershell",
  "args": ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "run.ps1", "{{query}}"],
  "timeout_ms": 6000,
  "output_mode": "text"
}
"#;
    let script = r#"param([string]$Query)
$ips = Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
    Where-Object { $_.IPAddress -ne '127.0.0.1' -and $_.PrefixOrigin -ne 'WellKnown' } |
    ForEach-Object { "$($_.InterfaceAlias): $($_.IPAddress)" }
if (-not $ips) {
    Write-Output "127.0.0.1 (no active LAN IPv4)"
} else {
    Write-Output ($ips -join " | ")
}
"#;

    let _ = std::fs::write(starter_dir.join("manifest.json"), manifest);
    let _ = std::fs::write(starter_dir.join("run.ps1"), script);
}

pub fn discover_plugins(conn: &Connection, plugins_dir: &Path) -> Vec<DiscoveredPlugin> {
    ensure_starter_plugin(plugins_dir);

    let trust_map = db::list_plugin_trust(conn).unwrap_or_default();
    let mut found = Vec::new();

    let Ok(entries) = std::fs::read_dir(plugins_dir) else {
        return found;
    };

    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let manifest_path = dir.join("manifest.json");
        if !manifest_path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<PluginManifest>(&raw) else {
            tracing::warn!("Invalid plugin manifest JSON at {:?}", manifest_path);
            continue;
        };
        match validate_manifest(&parsed, &dir) {
            Ok(mut plugin) => {
                plugin.trusted = *trust_map.get(&plugin.id).unwrap_or(&false);
                found.push(plugin);
            }
            Err(err) => {
                tracing::warn!("Rejected plugin {:?}: {err}", manifest_path);
            }
        }
    }

    found.sort_by(|a, b| a.trigger.cmp(&b.trigger));
    found
}

/// Executes a plugin script hidden (`CREATE_NO_WINDOW`) with strict timeout and argument substitution.
pub fn execute_plugin(plugin: &DiscoveredPlugin, query_arg: &str) -> Result<PluginExecResult, String> {
    let plugin_dir = Path::new(&plugin.plugin_dir);
    if !plugin_dir.is_dir() {
        return Err(format!("Plugin directory missing for '{}'", plugin.id));
    }

    let final_args: Vec<String> = plugin
        .args
        .iter()
        .map(|arg| arg.replace("{{query}}", query_arg))
        .collect();

    let mut cmd = Command::new(&plugin.command);
    cmd.args(&final_args)
        .current_dir(plugin_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start plugin '{}': {e}", plugin.name))?;

    let timeout = Duration::from_millis(plugin.timeout_ms.clamp(500, MAX_PLUGIN_TIMEOUT_MS));
    let started = Instant::now();

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "Plugin '{}' timed out after {} ms",
                        plugin.name,
                        timeout.as_millis()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("Failed waiting for plugin '{}': {e}", plugin.name));
            }
        }
    };

    let mut stdout_buf = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout_buf);
    }
    let mut stderr_buf = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr_buf);
    }

    if !status.success() {
        let err_msg = stderr_buf.trim();
        return Err(if err_msg.is_empty() {
            format!("Plugin '{}' exited with status {status}", plugin.name)
        } else {
            format!("Plugin '{}' failed: {err_msg}", plugin.name)
        });
    }

    let trimmed = stdout_buf.trim().to_string();
    if plugin.output_mode == "json" {
        let items: Vec<PluginJsonItem> = serde_json::from_str(&trimmed)
            .map_err(|e| format!("Plugin '{}' returned invalid JSON items: {e}", plugin.name))?;
        Ok(PluginExecResult::Items(items))
    } else {
        Ok(PluginExecResult::Text(trimmed))
    }
}

pub fn match_plugin_query<'a>(
    plugins: &'a [DiscoveredPlugin],
    trimmed_input: &str,
) -> Option<(&'a DiscoveredPlugin, String)> {
    let lower = trimmed_input.to_lowercase();
    for plugin in plugins {
        if lower == plugin.trigger {
            return Some((plugin, String::new()));
        }
        if let Some(rest) = lower.strip_prefix(&format!("{} ", plugin.trigger)) {
            let arg = trimmed_input[trimmed_input.len() - rest.len()..].trim().to_string();
            return Some((plugin, arg));
        }
    }
    None
}
