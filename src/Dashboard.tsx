import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

interface WatchedFolderInfo {
  id: number;
  folder_path: string;
  enabled: boolean;
  last_scanned_at: string | null;
  file_count: number;
}

interface IndexStats {
  captures_count: number;
  captures_embedded_count: number;
  indexed_files_count: number;
  file_chunks_count: number;
  file_chunks_embedded_count: number;
  clipboard_count: number;
  workflows_count: number;
  models_ready: boolean;
}

interface WorkflowStep {
  type: "web_app" | "exe" | "url" | "sys" | "shell" | "kill";
  target?: string;
  hint?: string;
  action?: string;
  value?: number;
}

interface WorkflowRecord {
  id: number;
  trigger: string;
  description: string;
  steps_json: string;
  use_count: number;
}

interface ExecuteResult {
  status: string;
  action_id: string | null;
  summary: string | null;
  message: string;
}

interface DiagnosticsReport {
  working_set_mb: number;
  private_mb: number;
  capture_status: string;
  auto_throttle_enabled: boolean;
  simulated_fullscreen: boolean;
  power_source: string;
  cpu_usage_pct: number;
  captures_count: number;
  pending_captures_count: number;
  indexed_files_count: number;
  file_chunks_count: number;
  pending_chunks_count: number;
  clipboard_count: number;
  aliases_count: number;
  workflows_count: number;
  db_size_bytes: number;
  wal_size_bytes: number;
  captures_dir_bytes: number;
  models_dir_bytes: number;
  avg_ocr_latency_ms: number;
  last_worker_run_at: string | null;
  last_worker_duration_ms: number | null;
  last_worker_items: number | null;
  data_dir: string;
}

interface OptimizeResult {
  wal_checkpoint_result: string;
  integrity_check: string;
  db_size_bytes: number;
  wal_size_bytes: number;
  duration_ms: number;
}

interface ConfigSyncSummary {
  path: string;
  aliases_count: number;
  workflows_count: number;
  privacy_rules_count: number;
  watched_folders_count: number;
  settings_count: number;
}

interface BackupSummary {
  path: string;
  archive_bytes: number;
  created_at: string;
  captures_count: number;
  workflows_count: number;
}

interface HotkeyStateDto {
  launcher: string;
  voice: string;
  snipper: string;
  launcher_error: string | null;
  voice_error: string | null;
  snipper_error: string | null;
}

interface SetupStatus {
  browser_detected: boolean;
  browser_name: string | null;
  ocr_available: boolean;
  models_ready: boolean;
  has_watched_folder: boolean;
  hotkeys_ok: boolean;
  hotkey_launcher: string;
  hotkey_voice: string;
  hotkey_snipper: string;
  hotkey_error: string | null;
  all_complete: boolean;
}

interface SnippetRecord {
  id: number;
  trigger: string;
  title: string;
  body: string;
  tags: string;
  use_count: number;
}

interface DiscoveredPlugin {
  id: string;
  name: string;
  trigger: string;
  command: string;
  args: string[];
  timeout_ms: number;
  output_mode: string;
  plugin_dir: string;
  trusted: boolean;
}

interface LlmSettingsDto {
  base_url: string;
  model: string;
  max_sources: number;
}

interface LlmHealthResult {
  online: boolean;
  base_url: string;
  available_models: string[];
  error: string | null;
}

interface WorkspaceRecord {
  id: number;
  name: string;
  layout_json: string;
  updated_at: string;
}

interface SavedWindow {
  exe_name: string;
  title: string;
  app_url: string | null;
  x: number;
  y: number;
  width: number;
  height: number;
}

type DashTab =
  | "folders"
  | "workflows"
  | "workspaces"
  | "snippets"
  | "plugins"
  | "privacy"
  | "health"
  | "llm";

function parseWorkspaceWindows(layoutJson: string): SavedWindow[] {
  try {
    const parsed = JSON.parse(layoutJson);
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

function previewSnippetPlaceholders(body: string): string {
  const now = new Date();
  const dateStr = now.toISOString().slice(0, 10);
  const timeStr = `${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}`;
  return body
    .replace(/\{\{date\}\}/g, dateStr)
    .replace(/\{\{time\}\}/g, timeStr)
    .replace(/\{\{clipboard\}\}/g, "<clipboard text>")
    .replace(/\{\{uuid\}\}/g, "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx");
}

function formatKeyEventCombo(e: React.KeyboardEvent<HTMLInputElement>): string | null {
  const mods: string[] = [];
  if (e.ctrlKey) mods.push("Ctrl");
  if (e.altKey) mods.push("Alt");
  if (e.shiftKey) mods.push("Shift");
  if (e.metaKey) mods.push("Super");
  if (mods.length === 0) return null;

  const ignoreCodes = new Set([
    "ControlLeft",
    "ControlRight",
    "ShiftLeft",
    "ShiftRight",
    "AltLeft",
    "AltRight",
    "MetaLeft",
    "MetaRight",
  ]);
  if (ignoreCodes.has(e.code)) return null;

  let keyName: string | null = null;
  if (e.code === "Space") keyName = "Space";
  else if (e.code === "Enter") keyName = "Enter";
  else if (e.code === "Tab") keyName = "Tab";
  else if (e.code === "Backspace") keyName = "Backspace";
  else if (e.code === "Backquote") keyName = "Backquote";
  else if (e.code === "Slash") keyName = "Slash";
  else if (e.code === "Period") keyName = "Period";
  else if (e.code === "Comma") keyName = "Comma";
  else if (e.code === "Minus") keyName = "Minus";
  else if (e.code === "Equal") keyName = "Equal";
  else if (e.code === "Semicolon") keyName = "Semicolon";
  else if (e.code.startsWith("Key") && e.code.length === 4) keyName = e.code.slice(3);
  else if (e.code.startsWith("Digit") && e.code.length === 6) keyName = e.code.slice(5);
  else if (/^F([1-9]|1[0-2])$/.test(e.code)) keyName = e.code;

  if (!keyName) return null;
  return `${mods.join("+")}+${keyName}`;
}

const SYS_ACTIONS = [
  "mute",
  "unmute",
  "volume",
  "play",
  "pause",
  "next_track",
  "prev_track",
  "snap_left",
  "snap_right",
  "maximize",
  "minimize",
  "lock",
  "sleep",
  "restart",
  "shutdown",
];

function formatRelativeTime(iso: string | null): string {
  if (!iso) return "Pending scan";
  const then = Date.parse(iso);
  if (Number.isNaN(then)) return "Pending scan";
  const diffSec = Math.max(0, Math.floor((Date.now() - then) / 1000));
  if (diffSec < 60) return `${diffSec}s ago`;
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}m ago`;
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 24) return `${diffHr}h ago`;
  return `${Math.floor(diffHr / 24)}d ago`;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function parseSteps(stepsJson: string): WorkflowStep[] {
  try {
    const parsed = JSON.parse(stepsJson);
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

function describeStep(step: WorkflowStep): string {
  if (step.type === "sys") {
    if (step.action === "volume") return `sys: vol ${step.value ?? 50}%`;
    return `sys: ${step.action ?? ""}`;
  }
  return `${step.type}: ${step.target ?? ""}`;
}

export function Dashboard() {
  const [activeTab, setActiveTab] = useState<DashTab>("folders");
  const [folders, setFolders] = useState<WatchedFolderInfo[]>([]);
  const [workflows, setWorkflows] = useState<WorkflowRecord[]>([]);
  const [stats, setStats] = useState<IndexStats | null>(null);
  const [newPath, setNewPath] = useState("");
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  // Workflow editor state
  const [editingWfId, setEditingWfId] = useState<number | null>(null);
  const [wfTrigger, setWfTrigger] = useState("");
  const [wfDesc, setWfDesc] = useState("");
  const [wfSteps, setWfSteps] = useState<WorkflowStep[]>([
    { type: "web_app", target: "", hint: "" },
  ]);
  const [confirmWipe, setConfirmWipe] = useState(false);
  const [diag, setDiag] = useState<DiagnosticsReport | null>(null);
  const [optimizeResult, setOptimizeResult] = useState<OptimizeResult | null>(null);
  const [backupPassphrase, setBackupPassphrase] = useState("");
  const [maintBusy, setMaintBusy] = useState(false);

  // Stage 9: Setup checklist, hotkeys & log viewer
  const [setupStatus, setSetupStatus] = useState<SetupStatus | null>(null);
  const [setupDismissed, setSetupDismissed] = useState(false);
  const [hotkeys, setHotkeys] = useState<HotkeyStateDto | null>(null);
  const [launcherHotkeyInput, setLauncherHotkeyInput] = useState("Ctrl+Shift+Space");
  const [voiceHotkeyInput, setVoiceHotkeyInput] = useState("Ctrl+Shift+V");
  const [snipperHotkeyInput, setSnipperHotkeyInput] = useState("Ctrl+Shift+O");
  const [recordingTarget, setRecordingTarget] = useState<"launcher" | "voice" | "snipper" | null>(
    null,
  );
  const [logsExpanded, setLogsExpanded] = useState(false);
  const [logLines, setLogLines] = useState<string[]>([]);

  // Stage 11: Snippets & Plugins
  const [snippetsList, setSnippetsList] = useState<SnippetRecord[]>([]);
  const [editingSnipId, setEditingSnipId] = useState<number | null>(null);
  const [snipTrigger, setSnipTrigger] = useState("");
  const [snipTitle, setSnipTitle] = useState("");
  const [snipBody, setSnipBody] = useState("");
  const [snipTags, setSnipTags] = useState("");
  const [autoPasteSnippets, setAutoPasteSnippets] = useState(true);
  const [pluginsList, setPluginsList] = useState<DiscoveredPlugin[]>([]);

  // Stage 12: Workspaces & Bookmarks
  const [workspacesList, setWorkspacesList] = useState<WorkspaceRecord[]>([]);
  const [wsNameInput, setWsNameInput] = useState("");
  const [renamingWsId, setRenamingWsId] = useState<number | null>(null);
  const [renamingWsValue, setRenamingWsValue] = useState("");
  const [bookmarkCount, setBookmarkCount] = useState<number>(0);

  // Stage 10: Local LLM & Daily Recap
  const [llmBaseUrl, setLlmBaseUrl] = useState("http://127.0.0.1:11434/v1");
  const [llmModel, setLlmModel] = useState("qwen2.5:3b");
  const [ragMaxSources, setRagMaxSources] = useState(6);
  const [llmHealth, setLlmHealth] = useState<LlmHealthResult | null>(null);
  const [recapRangeLabel, setRecapRangeLabel] = useState("Today");
  const [recapMarkdown, setRecapMarkdown] = useState("");
  const [recapStreaming, setRecapStreaming] = useState(false);
  const recapReqRef = useRef<number>(0);

  const refreshAll = useCallback(async () => {
    try {
      const [
        folderList,
        indexStats,
        wfList,
        diagReport,
        setup,
        hk,
        snipList,
        plugList,
        autoPaste,
        wsList,
        bmCount,
      ] = await Promise.all([
        invoke<WatchedFolderInfo[]>("list_watched_folders"),
        invoke<IndexStats>("get_index_stats"),
        invoke<WorkflowRecord[]>("list_workflows"),
        invoke<DiagnosticsReport>("get_diagnostics"),
        invoke<SetupStatus>("get_setup_status"),
        invoke<HotkeyStateDto>("get_hotkey_settings"),
        invoke<SnippetRecord[]>("list_snippets"),
        invoke<DiscoveredPlugin[]>("list_plugins"),
        invoke<boolean>("get_auto_paste_snippets"),
        invoke<WorkspaceRecord[]>("list_workspaces"),
        invoke<number>("get_bookmark_count"),
      ]);
      setFolders(folderList);
      setStats(indexStats);
      setWorkflows(wfList);
      setDiag(diagReport);
      setSetupStatus(setup);
      setHotkeys(hk);
      setSnippetsList(snipList);
      setPluginsList(plugList);
      setAutoPasteSnippets(autoPaste);
      setWorkspacesList(wsList);
      setBookmarkCount(bmCount);
      setRecordingTarget((curr) => {
        if (curr !== "launcher") setLauncherHotkeyInput(hk.launcher);
        if (curr !== "voice") setVoiceHotkeyInput(hk.voice);
        if (curr !== "snipper") setSnipperHotkeyInput(hk.snipper);
        return curr;
      });
    } catch (err) {
      setErrorMsg(String(err));
    }
  }, []);

  useEffect(() => {
    void invoke<LlmSettingsDto>("get_llm_settings")
      .then((s) => {
        setLlmBaseUrl(s.base_url);
        setLlmModel(s.model);
        setRagMaxSources(s.max_sources);
      })
      .catch(() => {});

    const unlisteners: Array<() => void> = [];
    listen<{ request_id: number; token: string }>("recap_token", (event) => {
      if (event.payload.request_id !== recapReqRef.current) return;
      setRecapMarkdown((prev) => prev + event.payload.token);
    }).then((u) => unlisteners.push(u));

    listen<{
      request_id: number;
      range_label: string;
      cancelled: boolean;
      offline: boolean;
      error: string | null;
    }>("recap_done", (event) => {
      if (event.payload.request_id !== recapReqRef.current) return;
      setRecapStreaming(false);
      setRecapRangeLabel(event.payload.range_label);
      if (event.payload.offline) {
        setStatusMsg(
          `Generated local activity recap (${event.payload.range_label}; local LLM offline).`,
        );
      } else if (event.payload.error) {
        setErrorMsg(event.payload.error);
      }
    }).then((u) => unlisteners.push(u));

    return () => {
      unlisteners.forEach((u) => u());
    };
  }, []);

  useEffect(() => {
    void refreshAll();
    const timer = window.setInterval(() => {
      void refreshAll();
    }, 3000);
    return () => window.clearInterval(timer);
  }, [refreshAll]);

  const handlePickFolder = async () => {
    setErrorMsg(null);
    try {
      const picked = await invoke<string | null>("pick_folder");
      if (picked) {
        setNewPath(picked);
        await invoke("add_watched_folder", { folderPath: picked });
        setNewPath("");
        await refreshAll();
      }
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleAddPath = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = newPath.trim();
    if (!trimmed) return;
    setBusy(true);
    setErrorMsg(null);
    try {
      await invoke("add_watched_folder", { folderPath: trimmed });
      setNewPath("");
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setBusy(false);
    }
  };

  const handleRemoveFolder = async (id: number) => {
    setErrorMsg(null);
    try {
      await invoke("remove_watched_folder", { id });
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleToggleFolder = async (folder: WatchedFolderInfo) => {
    setErrorMsg(null);
    try {
      await invoke("toggle_watched_folder", {
        id: folder.id,
        enabled: !folder.enabled,
      });
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleRescan = async (folderPath?: string) => {
    setErrorMsg(null);
    try {
      await invoke("rescan_watched_folder", { folderPath: folderPath ?? null });
      window.setTimeout(() => void refreshAll(), 600);
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const resetWorkflowForm = () => {
    setEditingWfId(null);
    setWfTrigger("");
    setWfDesc("");
    setWfSteps([{ type: "web_app", target: "", hint: "" }]);
  };

  const handleEditWorkflow = (wf: WorkflowRecord) => {
    setEditingWfId(wf.id);
    setWfTrigger(wf.trigger);
    setWfDesc(wf.description);
    const parsed = parseSteps(wf.steps_json);
    setWfSteps(parsed.length > 0 ? parsed : [{ type: "web_app", target: "", hint: "" }]);
    setErrorMsg(null);
    setStatusMsg(null);
  };

  const handleSaveWorkflow = async (e: React.FormEvent) => {
    e.preventDefault();
    setErrorMsg(null);
    setStatusMsg(null);
    const cleanSteps = wfSteps.filter((s) =>
      s.type === "sys" ? Boolean(s.action) : Boolean(s.target?.trim()),
    );
    if (!wfTrigger.trim()) {
      setErrorMsg("Workflow trigger cannot be empty.");
      return;
    }
    if (cleanSteps.length === 0) {
      setErrorMsg("Add at least one valid workflow step.");
      return;
    }

    try {
      await invoke("save_workflow", {
        id: editingWfId,
        trigger: wfTrigger.trim(),
        description: wfDesc.trim() || `${cleanSteps.length}-step workflow`,
        stepsJson: JSON.stringify(cleanSteps),
      });
      setStatusMsg(`Saved workflow '${wfTrigger.trim()}'.`);
      resetWorkflowForm();
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleDeleteWorkflow = async (id: number) => {
    setErrorMsg(null);
    try {
      await invoke("delete_workflow", { id });
      if (editingWfId === id) resetWorkflowForm();
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleTestWorkflow = async (wf: WorkflowRecord) => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const res = await invoke<ExecuteResult>("run_workflow_by_id", { id: wf.id });
      if (res.status === "confirm_required" && res.action_id) {
        if (window.confirm(`Run guarded workflow "${res.summary ?? wf.trigger}"?`)) {
          const confirmed = await invoke<ExecuteResult>("confirm_action", {
            actionId: res.action_id,
          });
          setStatusMsg(confirmed.message);
        } else {
          await invoke("cancel_pending_action", { actionId: res.action_id });
        }
      } else {
        setStatusMsg(res.message);
      }
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const updateStepAt = (idx: number, patch: Partial<WorkflowStep>) => {
    setWfSteps((prev) =>
      prev.map((step, i) => (i === idx ? { ...step, ...patch } : step)),
    );
  };

  const handleClearClipboard = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const removed = await invoke<number>("clear_clipboard_history", {
        includePinned: false,
      });
      setStatusMsg(`Cleared ${removed} unpinned clipboard item(s).`);
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleWipeAllMemory = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      await invoke("wipe_all_memory");
      setConfirmWipe(false);
      setStatusMsg("Wiped all screen captures and unpinned clipboard history.");
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleToggleAutoThrottle = async () => {
    if (!diag) return;
    setErrorMsg(null);
    try {
      const next = !diag.auto_throttle_enabled;
      await invoke("set_auto_throttle_enabled", { enabled: next });
      setStatusMsg(`Smart auto-throttle ${next ? "enabled" : "disabled"}.`);
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleToggleSimFullscreen = async () => {
    if (!diag) return;
    setErrorMsg(null);
    try {
      const next = !diag.simulated_fullscreen;
      await invoke("set_simulated_fullscreen_throttle", { enabled: next });
      setStatusMsg(
        next
          ? "Simulated fullscreen throttle active (capture & worker will pause)."
          : "Simulated fullscreen throttle cleared.",
      );
      window.setTimeout(() => void refreshAll(), 400);
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleRunWorkerNow = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    setMaintBusy(true);
    try {
      const msg = await invoke<string>("run_worker_now");
      setStatusMsg(msg);
      window.setTimeout(() => void refreshAll(), 1200);
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setMaintBusy(false);
    }
  };

  const handleOptimizeDb = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    setMaintBusy(true);
    try {
      const res = await invoke<OptimizeResult>("optimize_database");
      setOptimizeResult(res);
      setStatusMsg(
        `Database optimized in ${res.duration_ms} ms — integrity_check: ${res.integrity_check}`,
      );
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setMaintBusy(false);
    }
  };

  const handleExportConfig = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const res = await invoke<ConfigSyncSummary | null>("export_config_json", { path: null });
      if (res) {
        setStatusMsg(
          `Exported ${res.aliases_count} aliases, ${res.workflows_count} workflows, ${res.privacy_rules_count} privacy rules & ${res.watched_folders_count} folders to ${res.path}`,
        );
      }
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleImportConfig = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const res = await invoke<ConfigSyncSummary | null>("import_config_json", { path: null });
      if (res) {
        setStatusMsg(
          `Imported ${res.aliases_count} aliases, ${res.workflows_count} workflows & ${res.watched_folders_count} folders from ${res.path}`,
        );
        await refreshAll();
      }
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleCreateBackup = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    if (backupPassphrase.length < 4) {
      setErrorMsg("Enter a backup passphrase (at least 4 characters).");
      return;
    }
    setMaintBusy(true);
    try {
      const res = await invoke<BackupSummary | null>("create_encrypted_backup", {
        passphrase: backupPassphrase,
        path: null,
      });
      if (res) {
        setStatusMsg(
          `Created encrypted backup (${formatBytes(res.archive_bytes)}, ${res.captures_count} captures) at ${res.path}`,
        );
      }
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setMaintBusy(false);
    }
  };

  const handleRestoreBackup = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    if (backupPassphrase.length < 4) {
      setErrorMsg("Enter the backup passphrase before restoring.");
      return;
    }
    setMaintBusy(true);
    try {
      const res = await invoke<BackupSummary | null>("restore_encrypted_backup", {
        passphrase: backupPassphrase,
        path: null,
      });
      if (res) {
        setStatusMsg(
          `Restored snapshot from ${res.path} (${res.captures_count} captures, ${res.workflows_count} workflows).`,
        );
        await refreshAll();
      }
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setMaintBusy(false);
    }
  };

  const handleSaveHotkey = async (kind: "launcher" | "voice" | "snipper", combo: string) => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const updated = await invoke<HotkeyStateDto>("update_hotkey", {
        kind,
        shortcut: combo,
      });
      setHotkeys(updated);
      setLauncherHotkeyInput(updated.launcher);
      setVoiceHotkeyInput(updated.voice);
      setSnipperHotkeyInput(updated.snipper);
      setRecordingTarget(null);
      const chosen =
        kind === "launcher"
          ? updated.launcher
          : kind === "voice"
            ? updated.voice
            : updated.snipper;
      setStatusMsg(`Updated ${kind} hotkey to ${chosen}.`);
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const resetSnippetForm = () => {
    setEditingSnipId(null);
    setSnipTrigger("");
    setSnipTitle("");
    setSnipBody("");
    setSnipTags("");
  };

  const handleSaveSnippet = async (e: React.FormEvent) => {
    e.preventDefault();
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const saved = await invoke<SnippetRecord>("save_snippet", {
        id: editingSnipId,
        trigger: snipTrigger,
        title: snipTitle,
        body: snipBody,
        tags: snipTags,
      });
      setStatusMsg(`Saved snippet '!${saved.trigger}'.`);
      resetSnippetForm();
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleDeleteSnippet = async (id: number) => {
    setErrorMsg(null);
    try {
      await invoke("delete_snippet", { id });
      if (editingSnipId === id) resetSnippetForm();
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleToggleAutoPaste = async () => {
    setErrorMsg(null);
    try {
      const next = !autoPasteSnippets;
      await invoke("set_auto_paste_snippets", { enabled: next });
      setAutoPasteSnippets(next);
      setStatusMsg(`Snippet auto-paste ${next ? "enabled" : "disabled"}.`);
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleTogglePluginTrust = async (plugin: DiscoveredPlugin) => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const next = !plugin.trusted;
      await invoke("set_plugin_trusted", { pluginId: plugin.id, trusted: next });
      setStatusMsg(
        `Plugin '${plugin.name}' marked ${next ? "Trusted (runs directly)" : "Guarded (requires confirmation)"}.`,
      );
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleReloadPlugins = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const list = await invoke<DiscoveredPlugin[]>("reload_plugins");
      setPluginsList(list);
      setStatusMsg(`Discovered ${list.length} local plugin(s).`);
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleOpenPluginsFolder = async () => {
    setErrorMsg(null);
    try {
      await invoke("open_plugins_folder");
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleSaveWorkspaceNow = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = wsNameInput.trim();
    if (!trimmed) return;
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const saved = await invoke<WorkspaceRecord>("save_workspace_now", { name: trimmed });
      const winCount = parseWorkspaceWindows(saved.layout_json).length;
      setWsNameInput("");
      setStatusMsg(`Saved workspace "${saved.name}" with ${winCount} window(s).`);
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleRestoreWorkspace = async (ws: WorkspaceRecord) => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const res = await invoke<{ total: number; restored: number; launched: number }>(
        "restore_workspace_by_id",
        { id: ws.id },
      );
      setStatusMsg(
        `Restored "${ws.name}": ${res.restored}/${res.total} window(s) positioned (${res.launched} launched).`,
      );
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleRenameWorkspace = async (e: React.FormEvent, id: number) => {
    e.preventDefault();
    const trimmed = renamingWsValue.trim();
    if (!trimmed) return;
    setErrorMsg(null);
    try {
      await invoke("rename_workspace", { id, newName: trimmed });
      setRenamingWsId(null);
      setRenamingWsValue("");
      setStatusMsg(`Renamed workspace to "${trimmed}".`);
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleDeleteWorkspace = async (ws: WorkspaceRecord) => {
    setErrorMsg(null);
    try {
      await invoke("delete_workspace", { id: ws.id });
      setStatusMsg(`Deleted workspace "${ws.name}".`);
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const loadRecentLogs = async () => {
    try {
      const lines = await invoke<string[]>("get_recent_logs", { lines: 120 });
      setLogLines(lines);
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleToggleLogs = async () => {
    const next = !logsExpanded;
    setLogsExpanded(next);
    if (next) {
      await loadRecentLogs();
    }
  };

  const handleCopyLogs = async () => {
    try {
      const lines =
        logLines.length > 0
          ? logLines
          : await invoke<string[]>("get_recent_logs", { lines: 120 });
      const text = lines.length > 0 ? lines.join("\n") : "(No log lines recorded yet)";
      await invoke("copy_clipboard_item", { text });
      setStatusMsg(`Copied ${lines.length} log line(s) to clipboard.`);
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleSaveLlmSettings = async (e?: React.FormEvent) => {
    e?.preventDefault();
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const saved = await invoke<LlmSettingsDto>("save_llm_settings", {
        baseUrl: llmBaseUrl,
        model: llmModel,
        maxSources: ragMaxSources,
      });
      setLlmBaseUrl(saved.base_url);
      setLlmModel(saved.model);
      setRagMaxSources(saved.max_sources);
      setStatusMsg(`Saved localhost LLM config (${saved.base_url} · ${saved.model}).`);
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleCheckLlm = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      const res = await invoke<LlmHealthResult>("check_local_llm", { baseUrl: llmBaseUrl });
      setLlmHealth(res);
      if (res.online) {
        if (res.available_models.length > 0 && !res.available_models.includes(llmModel)) {
          setLlmModel(res.available_models[0]);
        }
        setStatusMsg(
          `Connected to local LLM (${res.available_models.length} model(s) detected).`,
        );
      } else if (res.error) {
        setErrorMsg(res.error);
      }
    } catch (err) {
      setLlmHealth(null);
      setErrorMsg(String(err));
    }
  };

  const handleGenerateRecap = async (range: "2h" | "today" | "yesterday", label: string) => {
    setErrorMsg(null);
    setStatusMsg(null);
    setRecapRangeLabel(label);
    setRecapMarkdown("");
    setRecapStreaming(true);
    try {
      const reqId = await invoke<number>("generate_recap", { range });
      recapReqRef.current = reqId;
    } catch (err) {
      setRecapStreaming(false);
      setErrorMsg(String(err));
    }
  };

  const handleCopyRecap = async () => {
    if (!recapMarkdown.trim()) return;
    try {
      await invoke("copy_clipboard_item", { text: recapMarkdown });
      setStatusMsg("Copied Daily Recap Markdown to clipboard.");
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleSaveRecapMd = async () => {
    if (!recapMarkdown.trim()) return;
    setErrorMsg(null);
    try {
      const slug = recapRangeLabel.toLowerCase().replace(/\s+/g, "-");
      const savedPath = await invoke<string | null>("save_markdown_file", {
        content: recapMarkdown,
        defaultName: `manuu-recap-${slug}.md`,
      });
      if (savedPath) {
        setStatusMsg(`Saved recap Markdown to ${savedPath}`);
      }
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  return (
    <div className="dashboard-root">
      <header className="dashboard-header">
        <div>
          <h1 className="dashboard-title">Manuu Dashboard</h1>
          <p className="dashboard-subtitle">
            Local-first multimodal memory, workflows &amp; privacy controls
          </p>
        </div>
        <div className="dashboard-header-actions">
          <button type="button" className="dash-btn" onClick={() => void refreshAll()}>
            Refresh
          </button>
          <button
            type="button"
            className="dash-btn primary"
            onClick={() => void handleRescan()}
          >
            Rescan All
          </button>
        </div>
      </header>

      {setupStatus && !setupStatus.all_complete && !setupDismissed && (
        <section className="setup-checklist" aria-label="First-run setup checklist">
          <div className="setup-checklist-head">
            <div>
              <strong>First-Run Setup Checklist</strong>
              <span className="setup-sub">Complete these checks for full offline recall &amp; speed</span>
            </div>
            <button
              type="button"
              className="dash-btn small"
              onClick={() => setSetupDismissed(true)}
            >
              Dismiss
            </button>
          </div>
          <div className="setup-items">
            <span className={`setup-item${setupStatus.browser_detected ? " ok" : " warn"}`}>
              {setupStatus.browser_detected ? "✓" : "!"} Browser (
              {setupStatus.browser_name ?? "Not found"})
            </span>
            <span className={`setup-item${setupStatus.ocr_available ? " ok" : " warn"}`}>
              {setupStatus.ocr_available ? "✓" : "!"} Windows OCR
            </span>
            <span className={`setup-item${setupStatus.models_ready ? " ok" : " warn"}`}>
              {setupStatus.models_ready ? "✓" : "…"} ONNX Models
            </span>
            <span className={`setup-item${setupStatus.has_watched_folder ? " ok" : " warn"}`}>
              {setupStatus.has_watched_folder ? "✓" : "!"} Watched Folder
            </span>
            <span className={`setup-item${setupStatus.hotkeys_ok ? " ok" : " warn"}`}>
              {setupStatus.hotkeys_ok ? "✓" : "!"} Hotkeys ({setupStatus.hotkey_launcher})
            </span>
          </div>
        </section>
      )}

      {stats && (
        <section className="stats-grid">
          <div className="stat-card">
            <span className="stat-label">Screen Captures</span>
            <strong className="stat-value">{stats.captures_count}</strong>
            <span className="stat-sub">{stats.captures_embedded_count} embedded</span>
          </div>
          <div className="stat-card">
            <span className="stat-label">Indexed Files</span>
            <strong className="stat-value">{stats.indexed_files_count}</strong>
            <span className="stat-sub">
              {stats.file_chunks_count} chunks ({stats.file_chunks_embedded_count} vec)
            </span>
          </div>
          <div className="stat-card">
            <span className="stat-label">Clips / Macros / BM</span>
            <strong className="stat-value">
              {stats.clipboard_count} / {stats.workflows_count} / {bookmarkCount}
            </strong>
            <span className="stat-sub">clips / workflows / bookmarks</span>
          </div>
          <div className="stat-card">
            <span className="stat-label">Semantic Engine</span>
            <strong className="stat-value">
              {stats.models_ready ? "Ready" : "Downloading"}
            </strong>
            <span className="stat-sub">MobileCLIP2-S0 ONNX</span>
          </div>
        </section>
      )}

      <nav className="dash-tabs" role="tablist">
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "folders"}
          className={`dash-tab${activeTab === "folders" ? " active" : ""}`}
          onClick={() => setActiveTab("folders")}
        >
          Watched Folders
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "workflows"}
          className={`dash-tab${activeTab === "workflows" ? " active" : ""}`}
          onClick={() => setActiveTab("workflows")}
        >
          Workflows ({workflows.length})
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "workspaces"}
          className={`dash-tab${activeTab === "workspaces" ? " active" : ""}`}
          onClick={() => setActiveTab("workspaces")}
        >
          Workspaces ({workspacesList.length})
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "snippets"}
          className={`dash-tab${activeTab === "snippets" ? " active" : ""}`}
          onClick={() => setActiveTab("snippets")}
        >
          Snippets ({snippetsList.length})
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "plugins"}
          className={`dash-tab${activeTab === "plugins" ? " active" : ""}`}
          onClick={() => setActiveTab("plugins")}
        >
          Plugins ({pluginsList.length})
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "privacy"}
          className={`dash-tab${activeTab === "privacy" ? " active" : ""}`}
          onClick={() => setActiveTab("privacy")}
        >
          Privacy &amp; Storage
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "health"}
          className={`dash-tab${activeTab === "health" ? " active" : ""}`}
          onClick={() => setActiveTab("health")}
        >
          Health &amp; Backup
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "llm"}
          className={`dash-tab${activeTab === "llm" ? " active" : ""}`}
          onClick={() => setActiveTab("llm")}
        >
          Local LLM &amp; Recap
        </button>
      </nav>

      {errorMsg && <div className="dash-error">{errorMsg}</div>}
      {statusMsg && <div className="dash-success">{statusMsg}</div>}

      {activeTab === "folders" && (
        <section className="watched-section">
          <div className="section-header">
            <div>
              <h2 className="section-title">Watched Folders</h2>
              <p className="section-desc">
                Event-driven indexing for PDFs, Markdown/code/text notes, and images (skips{" "}
                <code>node_modules</code>, <code>.git</code>, <code>target</code>, and files &gt; 25 MB).
              </p>
            </div>
            <button type="button" className="dash-btn" onClick={() => void handlePickFolder()}>
              Choose Folder...
            </button>
          </div>

          <form className="add-folder-form" onSubmit={(e) => void handleAddPath(e)}>
            <input
              type="text"
              className="dash-input"
              value={newPath}
              onChange={(e) => setNewPath(e.target.value)}
              placeholder="Paste a folder path (e.g. C:\Users\You\Documents)..."
            />
            <button type="submit" className="dash-btn primary" disabled={busy}>
              Add Folder
            </button>
          </form>

          <div className="folder-list">
            {folders.length === 0 ? (
              <div className="empty-folders">
                No watched folders yet. Choose or paste a folder path above to start indexing local files.
              </div>
            ) : (
              folders.map((folder) => (
                <div key={folder.id} className="folder-row">
                  <div className="folder-main">
                    <div className="folder-path" title={folder.folder_path}>
                      {folder.folder_path}
                    </div>
                    <div className="folder-meta">
                      <span className="folder-pill">{folder.file_count} files</span>
                      <span>Last scanned: {formatRelativeTime(folder.last_scanned_at)}</span>
                    </div>
                  </div>
                  <div className="folder-actions">
                    <button
                      type="button"
                      className={`dash-btn small${folder.enabled ? " active" : ""}`}
                      onClick={() => void handleToggleFolder(folder)}
                    >
                      {folder.enabled ? "Enabled" : "Paused"}
                    </button>
                    <button
                      type="button"
                      className="dash-btn small"
                      onClick={() => void handleRescan(folder.folder_path)}
                    >
                      Rescan
                    </button>
                    <button
                      type="button"
                      className="dash-btn small danger"
                      onClick={() => void handleRemoveFolder(folder.id)}
                    >
                      Remove
                    </button>
                  </div>
                </div>
              ))
            )}
          </div>
        </section>
      )}

      {activeTab === "workflows" && (
        <section className="watched-section">
          <div className="section-header">
            <div>
              <h2 className="section-title">
                {editingWfId ? "Edit Workflow" : "Create Multi-Step Workflow"}
              </h2>
              <p className="section-desc">
                Chain web apps, executables, URLs, and native system controls into one trigger
                usable from text or voice (<code>Ctrl+Shift+V</code>).
              </p>
            </div>
            {editingWfId && (
              <button type="button" className="dash-btn" onClick={resetWorkflowForm}>
                Cancel Edit
              </button>
            )}
          </div>

          <form className="wf-form" onSubmit={(e) => void handleSaveWorkflow(e)}>
            <div className="wf-meta-row">
              <input
                type="text"
                className="dash-input"
                value={wfTrigger}
                onChange={(e) => setWfTrigger(e.target.value)}
                placeholder="Trigger phrase (e.g. morning setup)"
              />
              <input
                type="text"
                className="dash-input"
                value={wfDesc}
                onChange={(e) => setWfDesc(e.target.value)}
                placeholder="Short description..."
              />
            </div>

            <div className="wf-steps-list">
              {wfSteps.map((step, idx) => (
                <div key={idx} className="wf-step-row">
                  <span className="wf-step-num">{idx + 1}</span>
                  <select
                    className="dash-select"
                    value={step.type}
                    onChange={(e) => {
                      const nextType = e.target.value as WorkflowStep["type"];
                      updateStepAt(idx, {
                        type: nextType,
                        action: nextType === "sys" ? step.action || "mute" : undefined,
                      });
                    }}
                  >
                    <option value="web_app">Web App (--app)</option>
                    <option value="exe">Executable / App</option>
                    <option value="url">URL</option>
                    <option value="sys">System Control</option>
                    <option value="shell">Shell (Guarded)</option>
                    <option value="kill">Kill Process (Guarded)</option>
                  </select>

                  {step.type === "sys" ? (
                    <>
                      <select
                        className="dash-select"
                        value={step.action ?? "mute"}
                        onChange={(e) => updateStepAt(idx, { action: e.target.value })}
                      >
                        {SYS_ACTIONS.map((a) => (
                          <option key={a} value={a}>
                            {a}
                          </option>
                        ))}
                      </select>
                      {step.action === "volume" && (
                        <input
                          type="number"
                          min={0}
                          max={100}
                          className="dash-input small-num"
                          value={step.value ?? 40}
                          onChange={(e) =>
                            updateStepAt(idx, { value: Number(e.target.value) })
                          }
                        />
                      )}
                    </>
                  ) : (
                    <>
                      <input
                        type="text"
                        className="dash-input"
                        value={step.target ?? ""}
                        onChange={(e) => updateStepAt(idx, { target: e.target.value })}
                        placeholder={
                          step.type === "web_app" || step.type === "url"
                            ? "https://..."
                            : step.type === "kill"
                              ? "notepad.exe"
                              : "Target path or command..."
                        }
                      />
                      {(step.type === "web_app" || step.type === "exe") && (
                        <input
                          type="text"
                          className="dash-input hint-input"
                          value={step.hint ?? ""}
                          onChange={(e) => updateStepAt(idx, { hint: e.target.value })}
                          placeholder="Window hint (optional)"
                        />
                      )}
                    </>
                  )}

                  <button
                    type="button"
                    className="dash-btn small danger"
                    onClick={() =>
                      setWfSteps((prev) =>
                        prev.length > 1 ? prev.filter((_, i) => i !== idx) : prev,
                      )
                    }
                  >
                    ×
                  </button>
                </div>
              ))}
            </div>

            <div className="wf-form-actions">
              <button
                type="button"
                className="dash-btn"
                onClick={() =>
                  setWfSteps((prev) => [...prev, { type: "sys", action: "mute" }])
                }
              >
                + Add Step
              </button>
              <button type="submit" className="dash-btn primary">
                {editingWfId ? "Update Workflow" : "Save Workflow"}
              </button>
            </div>
          </form>

          <div className="folder-list">
            {workflows.map((wf) => {
              const steps = parseSteps(wf.steps_json);
              return (
                <div key={wf.id} className="folder-row">
                  <div className="folder-main">
                    <div className="folder-path">
                      <span className="wf-trigger-badge">{wf.trigger}</span>{" "}
                      <span className="wf-desc-inline">{wf.description}</span>
                    </div>
                    <div className="folder-meta">
                      {steps.map((st, sIdx) => (
                        <span key={sIdx} className="folder-pill">
                          {describeStep(st)}
                        </span>
                      ))}
                      <span>Runs: {wf.use_count}</span>
                    </div>
                  </div>
                  <div className="folder-actions">
                    <button
                      type="button"
                      className="dash-btn small active"
                      onClick={() => void handleTestWorkflow(wf)}
                    >
                      Test Run
                    </button>
                    <button
                      type="button"
                      className="dash-btn small"
                      onClick={() => handleEditWorkflow(wf)}
                    >
                      Edit
                    </button>
                    <button
                      type="button"
                      className="dash-btn small danger"
                      onClick={() => void handleDeleteWorkflow(wf.id)}
                    >
                      Delete
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        </section>
      )}

      {activeTab === "privacy" && (
        <section className="watched-section">
          <div className="section-header">
            <div>
              <h2 className="section-title">Privacy &amp; Storage</h2>
              <p className="section-desc">
                Password managers, Incognito/InPrivate windows, and Windows privacy clipboard
                formats are automatically excluded from both screen capture and clipboard history.
              </p>
            </div>
          </div>

          <div className="privacy-cards">
            <div className="folder-row">
              <div className="folder-main">
                <div className="folder-path">Clipboard History</div>
                <div className="folder-meta">
                  <span>
                    {stats?.clipboard_count ?? 0} stored item(s) · auto-pruned after 7 days or 500
                    rows
                  </span>
                </div>
              </div>
              <div className="folder-actions">
                <button
                  type="button"
                  className="dash-btn danger"
                  onClick={() => void handleClearClipboard()}
                >
                  Clear Clipboard History
                </button>
              </div>
            </div>

            <div className="folder-row">
              <div className="folder-main">
                <div className="folder-path">Wipe All Memory</div>
                <div className="folder-meta">
                  <span>
                    Removes all saved screen captures, embeddings, and unpinned clipboard history
                  </span>
                </div>
              </div>
              <div className="folder-actions">
                {confirmWipe ? (
                  <>
                    <button
                      type="button"
                      className="dash-btn danger"
                      onClick={() => void handleWipeAllMemory()}
                    >
                      Confirm Wipe
                    </button>
                    <button
                      type="button"
                      className="dash-btn"
                      onClick={() => setConfirmWipe(false)}
                    >
                      Cancel
                    </button>
                  </>
                ) : (
                  <button
                    type="button"
                    className="dash-btn danger"
                    onClick={() => setConfirmWipe(true)}
                  >
                    Wipe All Memory
                  </button>
                )}
              </div>
            </div>
          </div>
        </section>
      )}

      {activeTab === "health" && (
        <section className="watched-section">
          <div className="section-header">
            <div>
              <h2 className="section-title">Live Diagnostics &amp; Auto-Throttle</h2>
              <p className="section-desc">
                Runtime telemetry, fullscreen/battery auto-pause state, database maintenance, and
                portable backups.
              </p>
            </div>
            <div className="folder-actions">
              <button
                type="button"
                className={`dash-btn small${diag?.auto_throttle_enabled ? " active" : ""}`}
                onClick={() => void handleToggleAutoThrottle()}
              >
                Auto-Throttle: {diag?.auto_throttle_enabled ? "ON" : "OFF"}
              </button>
              <button
                type="button"
                className={`dash-btn small${diag?.simulated_fullscreen ? " danger" : ""}`}
                onClick={() => void handleToggleSimFullscreen()}
              >
                {diag?.simulated_fullscreen ? "Stop Fullscreen Test" : "Test Fullscreen Pause"}
              </button>
            </div>
          </div>

          {diag && (
            <>
              <div className="stats-grid">
                <div className="stat-card">
                  <span className="stat-label">Process RAM</span>
                  <strong className="stat-value">{diag.working_set_mb.toFixed(1)} MB</strong>
                  <span className="stat-sub">Private: {diag.private_mb.toFixed(1)} MB</span>
                </div>
                <div className="stat-card">
                  <span className="stat-label">Capture State</span>
                  <strong className="stat-value diag-status-val">{diag.capture_status}</strong>
                  <span className="stat-sub">
                    {diag.power_source} · CPU {diag.cpu_usage_pct.toFixed(0)}%
                  </span>
                </div>
                <div className="stat-card">
                  <span className="stat-label">Pending Queue</span>
                  <strong className="stat-value">
                    {diag.pending_captures_count + diag.pending_chunks_count}
                  </strong>
                  <span className="stat-sub">
                    {diag.pending_captures_count} screen / {diag.pending_chunks_count} file
                  </span>
                </div>
                <div className="stat-card">
                  <span className="stat-label">OCR &amp; Worker</span>
                  <strong className="stat-value">{diag.avg_ocr_latency_ms.toFixed(0)} ms</strong>
                  <span className="stat-sub">
                    {diag.last_worker_run_at
                      ? `Worker: ${formatRelativeTime(diag.last_worker_run_at)} (${diag.last_worker_duration_ms ?? 0} ms)`
                      : "Worker: Idle"}
                  </span>
                </div>
              </div>

              <div className="diag-storage-bar">
                <span className="folder-pill">DB: {formatBytes(diag.db_size_bytes)}</span>
                <span className="folder-pill">WAL: {formatBytes(diag.wal_size_bytes)}</span>
                <span className="folder-pill">
                  Captures: {formatBytes(diag.captures_dir_bytes)}
                </span>
                <span className="folder-pill">Models: {formatBytes(diag.models_dir_bytes)}</span>
                <span className="folder-pill">Aliases: {diag.aliases_count}</span>
              </div>
            </>
          )}

          <div className="privacy-cards">
            <div className="folder-row">
              <div className="folder-main">
                <div className="folder-path">Worker &amp; Database Maintenance</div>
                <div className="folder-meta">
                  <span>
                    {optimizeResult
                      ? `Last Optimize: integrity=${optimizeResult.integrity_check} (${optimizeResult.wal_checkpoint_result})`
                      : "Trigger pending embeddings immediately or run WAL truncate + integrity_check"}
                  </span>
                </div>
              </div>
              <div className="folder-actions">
                <button
                  type="button"
                  className="dash-btn"
                  disabled={maintBusy}
                  onClick={() => void handleRunWorkerNow()}
                >
                  Run Worker Now
                </button>
                <button
                  type="button"
                  className="dash-btn primary"
                  disabled={maintBusy}
                  onClick={() => void handleOptimizeDb()}
                >
                  Optimize Database
                </button>
              </div>
            </div>

            <div className="folder-row">
              <div className="folder-main">
                <div className="folder-path">Portable Config (JSON)</div>
                <div className="folder-meta">
                  <span>
                    Export or import aliases, workflows, privacy rules, watched folders &amp;
                    settings
                  </span>
                </div>
              </div>
              <div className="folder-actions">
                <button type="button" className="dash-btn" onClick={() => void handleExportConfig()}>
                  Export Config JSON
                </button>
                <button
                  type="button"
                  className="dash-btn primary"
                  onClick={() => void handleImportConfig()}
                >
                  Import Config JSON
                </button>
              </div>
            </div>

            <div className="folder-row">
              <div className="folder-main">
                <div className="folder-path">Passphrase-Encrypted Snapshot (.membackup)</div>
                <div className="folder-meta">
                  <span>Argon2id + AES-256-GCM full SQLite snapshot for cross-machine restore</span>
                </div>
              </div>
              <div className="folder-actions backup-controls">
                <input
                  type="password"
                  className="dash-input backup-pass-input"
                  value={backupPassphrase}
                  onChange={(e) => setBackupPassphrase(e.target.value)}
                  placeholder="Passphrase..."
                />
                <button
                  type="button"
                  className="dash-btn"
                  disabled={maintBusy}
                  onClick={() => void handleCreateBackup()}
                >
                  Backup (.membackup)
                </button>
                <button
                  type="button"
                  className="dash-btn primary"
                  disabled={maintBusy}
                  onClick={() => void handleRestoreBackup()}
                >
                  Restore
                </button>
              </div>
            </div>

            <div className="folder-row">
              <div className="folder-main">
                <div className="folder-path">Global Hotkeys</div>
                <div className="folder-meta">
                  <span>
                    Click a shortcut box and press your new key combo (or type e.g.{" "}
                    <code>Ctrl+Alt+Space</code>)
                    {hotkeys?.launcher_error ? ` · ${hotkeys.launcher_error}` : ""}
                    {hotkeys?.voice_error ? ` · ${hotkeys.voice_error}` : ""}
                    {hotkeys?.snipper_error ? ` · ${hotkeys.snipper_error}` : ""}
                  </span>
                </div>
              </div>
              <div className="folder-actions hotkey-controls">
                <label className="hotkey-field">
                  <span>Bar</span>
                  <input
                    type="text"
                    className={`dash-input hotkey-input${recordingTarget === "launcher" ? " recording" : ""}`}
                    value={
                      recordingTarget === "launcher" ? "Press keys..." : launcherHotkeyInput
                    }
                    onFocus={() => setRecordingTarget("launcher")}
                    onBlur={() => setRecordingTarget((c) => (c === "launcher" ? null : c))}
                    onChange={(e) => setLauncherHotkeyInput(e.target.value)}
                    onKeyDown={(e) => {
                      if (recordingTarget !== "launcher") return;
                      e.preventDefault();
                      const combo = formatKeyEventCombo(e);
                      if (combo) {
                        setLauncherHotkeyInput(combo);
                        void handleSaveHotkey("launcher", combo);
                      }
                    }}
                  />
                </label>
                <label className="hotkey-field">
                  <span>Voice</span>
                  <input
                    type="text"
                    className={`dash-input hotkey-input${recordingTarget === "voice" ? " recording" : ""}`}
                    value={recordingTarget === "voice" ? "Press keys..." : voiceHotkeyInput}
                    onFocus={() => setRecordingTarget("voice")}
                    onBlur={() => setRecordingTarget((c) => (c === "voice" ? null : c))}
                    onChange={(e) => setVoiceHotkeyInput(e.target.value)}
                    onKeyDown={(e) => {
                      if (recordingTarget !== "voice") return;
                      e.preventDefault();
                      const combo = formatKeyEventCombo(e);
                      if (combo) {
                        setVoiceHotkeyInput(combo);
                        void handleSaveHotkey("voice", combo);
                      }
                    }}
                  />
                </label>
                <label className="hotkey-field">
                  <span>OCR</span>
                  <input
                    type="text"
                    className={`dash-input hotkey-input${recordingTarget === "snipper" ? " recording" : ""}`}
                    value={recordingTarget === "snipper" ? "Press keys..." : snipperHotkeyInput}
                    onFocus={() => setRecordingTarget("snipper")}
                    onBlur={() => setRecordingTarget((c) => (c === "snipper" ? null : c))}
                    onChange={(e) => setSnipperHotkeyInput(e.target.value)}
                    onKeyDown={(e) => {
                      if (recordingTarget !== "snipper") return;
                      e.preventDefault();
                      const combo = formatKeyEventCombo(e);
                      if (combo) {
                        setSnipperHotkeyInput(combo);
                        void handleSaveHotkey("snipper", combo);
                      }
                    }}
                  />
                </label>
              </div>
            </div>

            <div className="folder-row log-panel-row">
              <div className="log-panel-head">
                <div className="folder-main">
                  <div className="folder-path">Application Logs (app.log · 2 MB rotating)</div>
                  <div className="folder-meta">
                    <span>Structured background thread diagnostics &amp; panic trace</span>
                  </div>
                </div>
                <div className="folder-actions">
                  <button type="button" className="dash-btn" onClick={() => void handleToggleLogs()}>
                    {logsExpanded ? "Hide Logs" : "Show Logs"}
                  </button>
                  <button
                    type="button"
                    className="dash-btn primary"
                    onClick={() => void handleCopyLogs()}
                  >
                    Copy Logs
                  </button>
                </div>
              </div>
              {logsExpanded && (
                <pre className="log-viewer">
                  {logLines.length > 0 ? logLines.join("\n") : "(No log entries recorded yet.)"}
                </pre>
              )}
            </div>
          </div>
        </section>
      )}

      {activeTab === "llm" && (
        <section className="watched-section">
          <div className="section-header">
            <div>
              <h2 className="section-title">Local LLM Endpoint (Loopback-Only Privacy Gate)</h2>
              <p className="section-desc">
                Connects strictly to <code>http://127.0.0.1</code>, <code>http://localhost</code>,
                or <code>http://[::1]</code> when you run <code>? &lt;question&gt;</code> or{" "}
                <code>ask:</code>. External URLs are always rejected.
              </p>
            </div>
            <div className="folder-actions">
              <button type="button" className="dash-btn" onClick={() => void handleCheckLlm()}>
                Check Connection
              </button>
            </div>
          </div>

          <form className="wf-form" onSubmit={(e) => void handleSaveLlmSettings(e)}>
            <div className="llm-grid">
              <label className="llm-field">
                <span>Base URL (OpenAI-compatible /v1)</span>
                <input
                  type="text"
                  className="dash-input"
                  value={llmBaseUrl}
                  onChange={(e) => setLlmBaseUrl(e.target.value)}
                  placeholder="http://127.0.0.1:11434/v1"
                />
              </label>
              <label className="llm-field">
                <span>Model ID</span>
                <input
                  type="text"
                  className="dash-input"
                  list="detected-llm-models"
                  value={llmModel}
                  onChange={(e) => setLlmModel(e.target.value)}
                  placeholder="qwen2.5:3b"
                />
                <datalist id="detected-llm-models">
                  {llmHealth?.available_models.map((m) => (
                    <option key={m} value={m} />
                  ))}
                </datalist>
              </label>
              <label className="llm-field small">
                <span>Max Sources</span>
                <input
                  type="number"
                  min={1}
                  max={12}
                  className="dash-input"
                  value={ragMaxSources}
                  onChange={(e) => setRagMaxSources(Number(e.target.value))}
                />
              </label>
            </div>

            <div className="wf-form-actions">
              <div className="folder-meta">
                {llmHealth ? (
                  llmHealth.online ? (
                    <span className="llm-pill ok">
                      Online · {llmHealth.available_models.length} model(s):{" "}
                      {llmHealth.available_models.slice(0, 4).join(", ") || "none listed"}
                    </span>
                  ) : (
                    <span className="llm-pill off">Offline ({llmHealth.error ?? "unreachable"})</span>
                  )
                ) : (
                  <span>Click &ldquo;Check Connection&rdquo; to probe local models.</span>
                )}
              </div>
              <button type="submit" className="dash-btn primary">
                Save LLM Settings
              </button>
            </div>
          </form>

          <div className="section-header recap-header">
            <div>
              <h2 className="section-title">Daily Recap</h2>
              <p className="section-desc">
                Synthesizes top apps, visited links, modified files &amp; OCR highlights locally.
              </p>
            </div>
            <div className="folder-actions">
              <button
                type="button"
                className="dash-btn"
                disabled={recapStreaming}
                onClick={() => void handleGenerateRecap("2h", "Last 2 Hours")}
              >
                Last 2 Hours
              </button>
              <button
                type="button"
                className="dash-btn primary"
                disabled={recapStreaming}
                onClick={() => void handleGenerateRecap("today", "Today")}
              >
                Today
              </button>
              <button
                type="button"
                className="dash-btn"
                disabled={recapStreaming}
                onClick={() => void handleGenerateRecap("yesterday", "Yesterday")}
              >
                Yesterday
              </button>
            </div>
          </div>

          <div className="recap-box">
            <div className="recap-toolbar">
              <span className="folder-meta">
                {recapStreaming
                  ? `Generating ${recapRangeLabel} recap...`
                  : recapMarkdown
                    ? `${recapRangeLabel} Recap (${recapMarkdown.length} chars)`
                    : "Choose a window above to generate a Markdown recap."}
              </span>
              <div className="folder-actions">
                <button
                  type="button"
                  className="dash-btn small"
                  disabled={!recapMarkdown.trim()}
                  onClick={() => void handleCopyRecap()}
                >
                  Copy Markdown
                </button>
                <button
                  type="button"
                  className="dash-btn small primary"
                  disabled={!recapMarkdown.trim()}
                  onClick={() => void handleSaveRecapMd()}
                >
                  Save .md
                </button>
              </div>
            </div>
            {recapMarkdown && <pre className="log-viewer recap-md">{recapMarkdown}</pre>}
          </div>
        </section>
      )}

      {activeTab === "snippets" && (
        <section className="watched-section">
          <div className="section-header">
            <div>
              <h2 className="section-title">
                {editingSnipId ? "Edit Snippet" : "Smart Reusable Snippets"}
              </h2>
              <p className="section-desc">
                Run via <code>!trigger</code> or search <code>snip: &lt;query&gt;</code>. Supports{" "}
                <code>{"{{date}}"}</code>, <code>{"{{time}}"}</code>,{" "}
                <code>{"{{clipboard}}"}</code>, and <code>{"{{uuid}}"}</code>.
              </p>
            </div>
            <div className="folder-actions">
              <button
                type="button"
                className={`dash-btn small${autoPasteSnippets ? " active" : ""}`}
                onClick={() => void handleToggleAutoPaste()}
              >
                Auto-Paste (Ctrl+V): {autoPasteSnippets ? "ON" : "OFF"}
              </button>
              {editingSnipId && (
                <button type="button" className="dash-btn small" onClick={resetSnippetForm}>
                  Cancel Edit
                </button>
              )}
            </div>
          </div>

          <form className="wf-form" onSubmit={(e) => void handleSaveSnippet(e)}>
            <div className="snip-meta-row">
              <input
                type="text"
                className="dash-input"
                value={snipTrigger}
                onChange={(e) => setSnipTrigger(e.target.value)}
                placeholder="Trigger (e.g. standup)"
              />
              <input
                type="text"
                className="dash-input"
                value={snipTitle}
                onChange={(e) => setSnipTitle(e.target.value)}
                placeholder="Title (e.g. Daily Standup)"
              />
              <input
                type="text"
                className="dash-input"
                value={snipTags}
                onChange={(e) => setSnipTags(e.target.value)}
                placeholder="Tags (optional)"
              />
            </div>
            <textarea
              rows={3}
              className="dash-input snip-textarea"
              value={snipBody}
              onChange={(e) => setSnipBody(e.target.value)}
              placeholder="Snippet body... e.g. Date: {{date}}&#10;- Yesterday: &#10;- Today: "
            />
            {snipBody && (
              <div className="snip-preview-box">
                <span className="snip-preview-label">Preview:</span>
                <pre className="snip-preview-text">{previewSnippetPlaceholders(snipBody)}</pre>
              </div>
            )}
            <div className="wf-form-actions">
              <span className="folder-meta">Tip: typing `!{snipTrigger || "standup"}` copies &amp; pastes immediately.</span>
              <button type="submit" className="dash-btn primary">
                {editingSnipId ? "Update Snippet" : "Save Snippet"}
              </button>
            </div>
          </form>

          <div className="folder-list">
            {snippetsList.length === 0 ? (
              <div className="empty-folders">
                No snippets yet. Create one above (e.g. trigger <code>standup</code>) and run it
                with <code>!standup</code>.
              </div>
            ) : (
              snippetsList.map((sn) => (
                <div key={sn.id} className="folder-row">
                  <div className="folder-main">
                    <div className="folder-path">
                      <span className="wf-trigger-badge">!{sn.trigger}</span>{" "}
                      <span className="wf-desc-inline">{sn.title}</span>
                    </div>
                    <div className="folder-meta">
                      <span>{sn.body.slice(0, 90)}</span>
                      {sn.tags && <span className="folder-pill">{sn.tags}</span>}
                      <span>Uses: {sn.use_count}</span>
                    </div>
                  </div>
                  <div className="folder-actions">
                    <button
                      type="button"
                      className="dash-btn small"
                      onClick={() => {
                        setEditingSnipId(sn.id);
                        setSnipTrigger(sn.trigger);
                        setSnipTitle(sn.title);
                        setSnipBody(sn.body);
                        setSnipTags(sn.tags);
                      }}
                    >
                      Edit
                    </button>
                    <button
                      type="button"
                      className="dash-btn small danger"
                      onClick={() => void handleDeleteSnippet(sn.id)}
                    >
                      Delete
                    </button>
                  </div>
                </div>
              ))
            )}
          </div>
        </section>
      )}

      {activeTab === "plugins" && (
        <section className="watched-section">
          <div className="section-header">
            <div>
              <h2 className="section-title">Local Script Plugins</h2>
              <p className="section-desc">
                Discovers <code>manifest.json</code> scripts under{" "}
                <code>%LOCALAPPDATA%\com.manuu.app\plugins</code>. Untrusted plugins always require{" "}
                <kbd>Enter</kbd> confirmation before running.
              </p>
            </div>
            <div className="folder-actions">
              <button
                type="button"
                className="dash-btn"
                onClick={() => void handleOpenPluginsFolder()}
              >
                Open Plugins Folder
              </button>
              <button
                type="button"
                className="dash-btn primary"
                onClick={() => void handleReloadPlugins()}
              >
                Reload Plugins
              </button>
            </div>
          </div>

          <div className="folder-list">
            {pluginsList.length === 0 ? (
              <div className="empty-folders">
                No valid plugins found. Click &ldquo;Open Plugins Folder&rdquo; to inspect or add
                manifest.json scripts.
              </div>
            ) : (
              pluginsList.map((plug) => (
                <div key={plug.id} className="folder-row">
                  <div className="folder-main">
                    <div className="folder-path">
                      <span className="wf-trigger-badge">{plug.trigger}</span>{" "}
                      <span className="wf-desc-inline">{plug.name}</span>
                    </div>
                    <div className="folder-meta">
                      <span>
                        <code>
                          {plug.command} {plug.args.join(" ")}
                        </code>
                      </span>
                      <span className="folder-pill">{plug.output_mode}</span>
                    </div>
                  </div>
                  <div className="folder-actions">
                    <button
                      type="button"
                      className={`dash-btn small${plug.trusted ? " active" : " danger"}`}
                      onClick={() => void handleTogglePluginTrust(plug)}
                    >
                      {plug.trusted ? "Trusted" : "Untrusted (Confirm)"}
                    </button>
                  </div>
                </div>
              ))
            )}
          </div>
        </section>
      )}

      {activeTab === "workspaces" && (
        <section className="watched-section">
          <div className="section-header">
            <div>
              <h2 className="section-title">Saved Window Workspaces</h2>
              <p className="section-desc">
                Capture visible window positions and apps, then restore them anytime with{" "}
                <code>ws &lt;name&gt;</code> or <code>restore &lt;name&gt;</code>. Browser
                bookmarks indexed: <strong>{bookmarkCount}</strong> (search via{" "}
                <code>bm: &lt;query&gt;</code>).
              </p>
            </div>
          </div>

          <form className="add-folder-form" onSubmit={(e) => void handleSaveWorkspaceNow(e)}>
            <input
              type="text"
              className="dash-input"
              placeholder='Workspace name (e.g. "coding", "research")'
              value={wsNameInput}
              onChange={(e) => setWsNameInput(e.target.value)}
            />
            <button type="submit" className="dash-btn primary" disabled={!wsNameInput.trim()}>
              Snapshot Current Windows
            </button>
          </form>

          <div className="folder-list">
            {workspacesList.length === 0 ? (
              <div className="empty-folders">
                No workspaces saved yet. Arrange your windows and click &ldquo;Snapshot Current
                Windows&rdquo; or type <code>ws save coding</code> in the command bar.
              </div>
            ) : (
              workspacesList.map((ws) => {
                const windows = parseWorkspaceWindows(ws.layout_json);
                return (
                  <div key={ws.id} className="folder-row">
                    <div className="folder-main">
                      {renamingWsId === ws.id ? (
                        <form
                          className="add-folder-form"
                          onSubmit={(e) => void handleRenameWorkspace(e, ws.id)}
                        >
                          <input
                            type="text"
                            className="dash-input"
                            value={renamingWsValue}
                            onChange={(e) => setRenamingWsValue(e.target.value)}
                            autoFocus
                          />
                          <button type="submit" className="dash-btn small primary">
                            Save
                          </button>
                          <button
                            type="button"
                            className="dash-btn small"
                            onClick={() => {
                              setRenamingWsId(null);
                              setRenamingWsValue("");
                            }}
                          >
                            Cancel
                          </button>
                        </form>
                      ) : (
                        <div className="folder-path">
                          <span className="wf-trigger-badge">ws {ws.name}</span>{" "}
                          <span className="wf-desc-inline">
                            {windows.length} window(s) · {formatRelativeTime(ws.updated_at)}
                          </span>
                        </div>
                      )}
                      <div className="ws-windows-list">
                        {windows.map((w, idx) => (
                          <span key={`${ws.id}-${idx}`} className="folder-pill">
                            {w.exe_name}
                            {w.title ? `: ${w.title.slice(0, 34)}` : ""} ({w.width}×{w.height} @{" "}
                            {w.x},{w.y})
                          </span>
                        ))}
                      </div>
                    </div>
                    <div className="folder-actions">
                      <button
                        type="button"
                        className="dash-btn small primary"
                        onClick={() => void handleRestoreWorkspace(ws)}
                      >
                        Restore
                      </button>
                      <button
                        type="button"
                        className="dash-btn small"
                        onClick={() => {
                          setRenamingWsId(ws.id);
                          setRenamingWsValue(ws.name);
                        }}
                      >
                        Rename
                      </button>
                      <button
                        type="button"
                        className="dash-btn small danger"
                        onClick={() => void handleDeleteWorkspace(ws)}
                      >
                        Delete
                      </button>
                    </div>
                  </div>
                );
              })
            )}
          </div>
        </section>
      )}
    </div>
  );
}

export default Dashboard;
