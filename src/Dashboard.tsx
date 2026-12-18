import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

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
  models_ready: boolean;
}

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

export function Dashboard() {
  const [folders, setFolders] = useState<WatchedFolderInfo[]>([]);
  const [stats, setStats] = useState<IndexStats | null>(null);
  const [newPath, setNewPath] = useState("");
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const refreshAll = useCallback(async () => {
    try {
      const [folderList, indexStats] = await Promise.all([
        invoke<WatchedFolderInfo[]>("list_watched_folders"),
        invoke<IndexStats>("get_index_stats"),
      ]);
      setFolders(folderList);
      setStats(indexStats);
    } catch (err) {
      setErrorMsg(String(err));
    }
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

  const handleRemove = async (id: number) => {
    setErrorMsg(null);
    try {
      await invoke("remove_watched_folder", { id });
      await refreshAll();
    } catch (err) {
      setErrorMsg(String(err));
    }
  };

  const handleToggle = async (folder: WatchedFolderInfo) => {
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

  return (
    <div className="dashboard-root">
      <header className="dashboard-header">
        <div>
          <h1 className="dashboard-title">Manuu Dashboard</h1>
          <p className="dashboard-subtitle">
            Local-first multimodal memory &amp; watched document folders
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
            <span className="stat-sub">PDF, text/code, images</span>
          </div>
          <div className="stat-card">
            <span className="stat-label">File Chunks</span>
            <strong className="stat-value">{stats.file_chunks_count}</strong>
            <span className="stat-sub">{stats.file_chunks_embedded_count} embedded</span>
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

        {errorMsg && <div className="dash-error">{errorMsg}</div>}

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
                    onClick={() => void handleToggle(folder)}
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
                    onClick={() => void handleRemove(folder.id)}
                  >
                    Remove
                  </button>
                </div>
              </div>
            ))
          )}
        </div>
      </section>
    </div>
  );
}

export default Dashboard;
