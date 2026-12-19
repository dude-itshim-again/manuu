import { Fragment, useCallback, useEffect, useRef, useState } from "react";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";

interface SuggestionItem {
  id: number;
  kind: "action" | "workflow" | "alias" | string;
  trigger: string;
  launch_type: string;
  target: string;
  window_hint: string;
  use_count: number;
}

interface MemorySearchHit {
  id: number;
  result_kind: "screen" | "file" | "clip" | string;
  captured_at: string;
  app_name: string;
  window_title: string;
  source_path: string | null;
  image_path: string;
  file_path: string | null;
  file_type: string | null;
  page_number: number | null;
  ocr_text: string;
  snippet: string;
  match_source: string;
  score: number;
}

interface Tier2Preview {
  hit: MemorySearchHit;
  open_target: string;
  display_label: string;
  is_source_path: boolean;
}

interface PendingConfirmation {
  actionId: string;
  summary: string;
}

interface ExecuteResult {
  status: string;
  matched: boolean;
  action: string;
  trigger: string | null;
  target: string | null;
  message: string;
  action_id: string | null;
  summary: string | null;
  memory_hits: MemorySearchHit[];
}

const BASE_WIDTH = 640;
const BASE_HEIGHT = 72;
const MAX_HEIGHT = 480;
const ALIAS_ROW_HEIGHT = 42;
const MEMORY_ROW_HEIGHT = 82;
const CONFIRM_BAR_HEIGHT = 56;
const TIER2_BANNER_HEIGHT = 64;
const NOTICE_HEIGHT = 38;
const DROPDOWN_CHROME = 18;

function formatRelativeTime(iso: string): string {
  const then = Date.parse(iso);
  if (Number.isNaN(then)) return "";
  const diffSec = Math.max(0, Math.floor((Date.now() - then) / 1000));
  if (diffSec < 60) return `${diffSec}s ago`;
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}m ago`;
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 24) return `${diffHr}h ago`;
  const diffDays = Math.floor(diffHr / 24);
  return `${diffDays}d ago`;
}

function renderSnippet(snippet: string, fallbackText: string, windowTitle: string) {
  const source = snippet.trim()
    ? snippet
    : fallbackText.trim()
      ? fallbackText.slice(0, 140)
      : `Visual match · ${windowTitle}`;
  const parts = source.split("\uE000");
  return parts.map((part, idx) => {
    const closeIdx = part.indexOf("\uE001");
    if (closeIdx === -1) {
      return <Fragment key={idx}>{part}</Fragment>;
    }
    const highlighted = part.slice(0, closeIdx);
    const rest = part.slice(closeIdx + 1);
    return (
      <Fragment key={idx}>
        <mark className="snippet-mark">{highlighted}</mark>
        {rest}
      </Fragment>
    );
  });
}

function detectScopeLabel(query: string): string | null {
  const lower = query.trim().toLowerCase();
  if (lower.startsWith("file:")) return "Files";
  if (lower.startsWith("screen:")) return "Screens";
  if (lower.startsWith("clip:")) return "Clipboard";
  return null;
}

function suggestionBadgeLabel(item: SuggestionItem): string {
  if (item.kind === "action") return "Action";
  if (item.kind === "workflow") return "Workflow";
  return "Action";
}

export function App() {
  const [query, setQuery] = useState("");
  const [suggestions, setSuggestions] = useState<SuggestionItem[]>([]);
  const [tier2Preview, setTier2Preview] = useState<Tier2Preview | null>(null);
  const [memoryHits, setMemoryHits] = useState<MemorySearchHit[]>([]);
  const [selectedIndex, setSelectedIndex] = useState(0);
  const [previewHit, setPreviewHit] = useState<MemorySearchHit | null>(null);
  const [pendingConfirm, setPendingConfirm] = useState<PendingConfirmation | null>(null);
  const [isListening, setIsListening] = useState(false);
  const [voiceError, setVoiceError] = useState<string | null>(null);

  const inputRef = useRef<HTMLInputElement>(null);
  const shownAtRef = useRef<number>(0);
  const isHidingRef = useRef(false);
  const pendingConfirmRef = useRef<PendingConfirmation | null>(null);
  pendingConfirmRef.current = pendingConfirm;

  const syncWindowHeight = useCallback(
    async (opts: {
      aliasCount: number;
      memoryCount: number;
      hasTier2: boolean;
      hasConfirm: boolean;
      hasNotice: boolean;
      hasPreview: boolean;
    }) => {
      const win = getCurrentWindow();
      let targetHeight = BASE_HEIGHT;

      if (opts.hasPreview) {
        targetHeight = MAX_HEIGHT;
      } else {
        let extra = 0;
        if (opts.hasConfirm) {
          extra += CONFIRM_BAR_HEIGHT;
        }
        if (opts.hasNotice) {
          extra += NOTICE_HEIGHT;
        }
        if (opts.hasTier2) {
          extra += TIER2_BANNER_HEIGHT;
        }
        if (opts.memoryCount > 0) {
          extra += DROPDOWN_CHROME + opts.memoryCount * MEMORY_ROW_HEIGHT;
        } else if (opts.aliasCount > 1) {
          extra += DROPDOWN_CHROME + opts.aliasCount * ALIAS_ROW_HEIGHT;
        }
        targetHeight = Math.min(MAX_HEIGHT, BASE_HEIGHT + extra);
      }

      try {
        await win.setSize(new LogicalSize(BASE_WIDTH, targetHeight));
      } catch {
        // Ignore transient resize errors while window is hidden
      }
    },
    [],
  );

  const hideWindow = useCallback(async () => {
    if (isHidingRef.current) return;
    isHidingRef.current = true;
    try {
      const pending = pendingConfirmRef.current;
      setQuery("");
      setSuggestions([]);
      setTier2Preview(null);
      setMemoryHits([]);
      setSelectedIndex(0);
      setPreviewHit(null);
      setPendingConfirm(null);
      setIsListening(false);
      setVoiceError(null);
      const win = getCurrentWindow();
      await win.setSize(new LogicalSize(BASE_WIDTH, BASE_HEIGHT));
      await win.hide();
      void invoke("unload_text_embedder").catch(() => {});
      if (pending) {
        void invoke("cancel_pending_action", { actionId: pending.actionId }).catch(() => {});
      }
    } catch {
      // Ignore if already hidden
    } finally {
      isHidingRef.current = false;
    }
  }, []);

  const focusInput = useCallback(() => {
    requestAnimationFrame(() => {
      inputRef.current?.focus();
    });
  }, []);

  const copyMemoryText = useCallback(
    async (hit: MemorySearchHit) => {
      const textToCopy = hit.ocr_text.trim() ? hit.ocr_text : hit.window_title;
      try {
        if (hit.result_kind === "clip") {
          await invoke("copy_clipboard_item", { text: textToCopy });
        } else {
          await navigator.clipboard.writeText(textToCopy);
        }
      } catch (err) {
        console.error("clipboard write failed:", err);
      } finally {
        await hideWindow();
      }
    },
    [hideWindow],
  );

  const openFileHit = useCallback(
    async (hit: MemorySearchHit) => {
      const target = hit.file_path ?? hit.source_path;
      if (!target) return;
      try {
        await invoke("open_file_hit", {
          filePath: target,
          pageNumber: hit.page_number,
        });
      } catch (err) {
        console.error("open_file_hit failed:", err);
      } finally {
        await hideWindow();
      }
    },
    [hideWindow],
  );

  const runCommand = useCallback(
    async (commandText: string) => {
      const trimmed = commandText.trim();
      if (!trimmed) {
        await hideWindow();
        return;
      }

      try {
        const res = await invoke<ExecuteResult>("execute_query", { input: trimmed });
        if (res.status === "confirm_required" && res.action_id && res.summary) {
          setPendingConfirm({ actionId: res.action_id, summary: res.summary });
          return;
        }
        if (res.action === "memory_search" && res.memory_hits.length > 0) {
          setMemoryHits(res.memory_hits);
          setSelectedIndex(0);
          return;
        }
      } catch (err) {
        console.error("execute_query failed:", err);
      }
      await hideWindow();
    },
    [hideWindow],
  );

  useEffect(() => {
    const win = getCurrentWindow();
    const unlisteners: Array<() => void> = [];

    listen("command-bar-shown", () => {
      shownAtRef.current = Date.now();
      setQuery("");
      setSuggestions([]);
      setTier2Preview(null);
      setMemoryHits([]);
      setSelectedIndex(0);
      setPreviewHit(null);
      setPendingConfirm(null);
      setVoiceError(null);
      void syncWindowHeight({
        aliasCount: 0,
        memoryCount: 0,
        hasTier2: false,
        hasConfirm: false,
        hasNotice: false,
        hasPreview: false,
      });
      focusInput();
    }).then((u) => unlisteners.push(u));

    listen("voice-listening-started", () => {
      shownAtRef.current = Date.now();
      setIsListening(true);
      setVoiceError(null);
      setPendingConfirm(null);
      focusInput();
    }).then((u) => unlisteners.push(u));

    listen<string>("voice-transcript", (event) => {
      setIsListening(false);
      setVoiceError(null);
      const transcript = (event.payload ?? "").trim();
      if (transcript) {
        setQuery(transcript);
        void runCommand(transcript);
      } else {
        focusInput();
      }
    }).then((u) => unlisteners.push(u));

    listen<string>("voice-error", (event) => {
      setIsListening(false);
      setVoiceError(event.payload || "Voice input failed.");
      focusInput();
    }).then((u) => unlisteners.push(u));

    win
      .onFocusChanged(({ payload: focused }) => {
        if (focused) {
          focusInput();
        } else if (Date.now() - shownAtRef.current > 200) {
          void hideWindow();
        }
      })
      .then((u) => unlisteners.push(u));

    const handleWindowBlur = () => {
      if (Date.now() - shownAtRef.current > 200) {
        void hideWindow();
      }
    };

    window.addEventListener("blur", handleWindowBlur);
    focusInput();

    return () => {
      unlisteners.forEach((u) => u());
      window.removeEventListener("blur", handleWindowBlur);
    };
  }, [focusInput, hideWindow, runCommand, syncWindowHeight]);

  useEffect(() => {
    let cancelled = false;
    let searchTimer: number | undefined;
    const trimmed = query.trim();

    if (!trimmed) {
      setSuggestions([]);
      setTier2Preview(null);
      setMemoryHits([]);
      setSelectedIndex(0);
      return;
    }

    setPendingConfirm(null);

    const lower = trimmed.toLowerCase();
    const hasScopePrefix =
      lower.startsWith("file:") ||
      lower.startsWith("screen:") ||
      lower.startsWith("clip:");

    const suggestionPromise = hasScopePrefix
      ? Promise.resolve<SuggestionItem[]>([])
      : invoke<SuggestionItem[]>("get_suggestions", { prefix: trimmed });

    suggestionPromise
      .then((items) => {
        if (cancelled) return;
        setSuggestions(items);
        setSelectedIndex(0);

        if (items.length > 0) {
          setTier2Preview(null);
          setMemoryHits([]);
        } else {
          const delay = lower.startsWith("clip:") ? 40 : 150;
          searchTimer = window.setTimeout(() => {
            Promise.all([
              lower.startsWith("clip:")
                ? Promise.resolve(null)
                : invoke<Tier2Preview | null>("resolve_tier2_preview", { input: trimmed }),
              invoke<MemorySearchHit[]>("search_memory", { query: trimmed, limit: 8 }),
            ])
              .then(([t2, hits]) => {
                if (cancelled) return;
                setTier2Preview(t2);
                setMemoryHits(
                  t2
                    ? hits.filter(
                        (h) => !(h.result_kind === t2.hit.result_kind && h.id === t2.hit.id),
                      )
                    : hits,
                );
                setSelectedIndex(0);
              })
              .catch((err) => {
                if (!cancelled) {
                  console.error("Tier 2/3 live search failed:", err);
                }
              });
          }, delay);
        }
      })
      .catch((err) => {
        if (!cancelled) {
          console.error("get_suggestions failed:", err);
        }
      });

    return () => {
      cancelled = true;
      if (searchTimer !== undefined) {
        window.clearTimeout(searchTimer);
      }
    };
  }, [query]);

  useEffect(() => {
    void syncWindowHeight({
      aliasCount: suggestions.length,
      memoryCount: memoryHits.length,
      hasTier2: Boolean(tier2Preview) && suggestions.length === 0,
      hasConfirm: Boolean(pendingConfirm),
      hasNotice: Boolean(voiceError),
      hasPreview: Boolean(previewHit),
    });
  }, [
    suggestions.length,
    memoryHits.length,
    tier2Preview,
    pendingConfirm,
    voiceError,
    previewHit,
    syncWindowHeight,
  ]);

  const confirmPending = useCallback(async () => {
    if (!pendingConfirm) return;
    try {
      await invoke<ExecuteResult>("confirm_action", {
        actionId: pendingConfirm.actionId,
      });
    } catch (err) {
      console.error("confirm_action failed:", err);
    } finally {
      await hideWindow();
    }
  }, [pendingConfirm, hideWindow]);

  const cancelPending = useCallback(() => {
    if (!pendingConfirm) return;
    const id = pendingConfirm.actionId;
    setPendingConfirm(null);
    void invoke("cancel_pending_action", { actionId: id }).catch(() => {});
  }, [pendingConfirm]);

  const handleKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "Escape") {
      e.preventDefault();
      if (previewHit) {
        setPreviewHit(null);
      } else if (pendingConfirm) {
        cancelPending();
      } else {
        void hideWindow();
      }
      return;
    }

    if (e.key === "Enter" && pendingConfirm) {
      e.preventDefault();
      void confirmPending();
      return;
    }

    const activeListLen = suggestions.length > 0 ? suggestions.length : memoryHits.length;

    if (e.key === "ArrowDown" && activeListLen > 0) {
      e.preventDefault();
      setSelectedIndex((prev) => (prev + 1) % activeListLen);
      return;
    }

    if (e.key === "ArrowUp" && activeListLen > 0) {
      e.preventDefault();
      setSelectedIndex((prev) => (prev - 1 + activeListLen) % activeListLen);
      return;
    }

    if (e.key === "Tab" && suggestions.length > 0) {
      e.preventDefault();
      const picked = suggestions[selectedIndex] ?? suggestions[0];
      if (picked) {
        setQuery(picked.trigger);
      }
      return;
    }

    if (e.key === "Enter") {
      e.preventDefault();
      if (suggestions.length > 0) {
        const topMatch = suggestions[selectedIndex] ?? suggestions[0];
        void runCommand(topMatch ? topMatch.trigger : query);
      } else if (tier2Preview) {
        void runCommand(query);
      } else if (memoryHits.length > 0) {
        const hit = memoryHits[selectedIndex] ?? memoryHits[0];
        if (hit) {
          if (hit.result_kind === "file") {
            void openFileHit(hit);
          } else {
            void copyMemoryText(hit);
          }
        }
      } else {
        void runCommand(query);
      }
    }
  };

  const activeSuggestion = suggestions[selectedIndex] ?? suggestions[0];
  const scopeLabel = detectScopeLabel(query);

  return (
    <main className="shell">
      <div className="command-bar">
        <span className="search-icon" aria-hidden="true">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none">
            <path
              d="M21 21L16.65 16.65M19 11C19 15.4183 15.4183 19 11 19C6.58172 19 3 15.4183 3 11C3 6.58172 6.58172 3 11 3C15.4183 3 19 6.58172 19 11Z"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          </svg>
        </span>

        {scopeLabel && <span className="scope-chip">{scopeLabel}</span>}

        <input
          ref={inputRef}
          type="text"
          className="command-input"
          value={query}
          onChange={(e) => {
            setQuery(e.target.value);
            if (voiceError) setVoiceError(null);
          }}
          onKeyDown={handleKeyDown}
          placeholder={
            isListening
              ? "Listening... speak a command (e.g. open whatsapp)"
              : "Command, workflow, or search (file: / screen: / clip:)..."
          }
          spellCheck={false}
          autoComplete="off"
          autoFocus
        />

        {activeSuggestion ? (
          <span className="hint-pill">
            <span className={`kind-badge kind-${activeSuggestion.kind}`}>
              {suggestionBadgeLabel(activeSuggestion)}
            </span>
            <span className="hint-label">
              {activeSuggestion.window_hint || activeSuggestion.trigger}
            </span>
            <kbd>Enter</kbd>
          </span>
        ) : tier2Preview ? (
          <span className="hint-pill open-source-pill">
            Open: {tier2Preview.display_label}
            <kbd>Enter</kbd>
          </span>
        ) : memoryHits.length > 0 ? (
          <span className="hint-pill">
            {memoryHits.length} {memoryHits.length === 1 ? "match" : "matches"}
            <kbd>Enter</kbd>
          </span>
        ) : null}

        <button
          type="button"
          className={`mic-button${isListening ? " listening" : ""}`}
          title="Push-to-Talk Voice Input (Ctrl+Shift+V)"
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => void invoke("start_voice_input")}
        >
          <span className="mic-dot" aria-hidden="true" />
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none">
            <path
              d="M12 15C13.6569 15 15 13.6569 15 12V6C15 4.34315 13.6569 3 12 3C10.3431 3 9 4.34315 9 6V12C9 13.6569 10.3431 15 12 15Z"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
            <path
              d="M19 10V12C19 15.866 15.866 19 12 19M5 10V12C5 15.866 8.13401 19 12 19M12 19V22"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          </svg>
        </button>
      </div>

      {voiceError && (
        <div className="voice-notice" role="status">
          <span>{voiceError}</span>
          <button
            type="button"
            className="notice-dismiss"
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              setVoiceError(null);
              focusInput();
            }}
          >
            Dismiss
          </button>
        </div>
      )}

      {pendingConfirm && (
        <div className="confirm-bar" role="alertdialog" aria-label="Confirm guarded action">
          <div className="confirm-text">
            Run <strong>&ldquo;{pendingConfirm.summary}&rdquo;</strong>?
          </div>
          <div className="confirm-actions">
            <button
              type="button"
              className="confirm-btn primary"
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => void confirmPending()}
            >
              <kbd>Enter</kbd> Confirm
            </button>
            <button
              type="button"
              className="confirm-btn"
              onMouseDown={(e) => e.preventDefault()}
              onClick={cancelPending}
            >
              <kbd>Esc</kbd> Cancel
            </button>
          </div>
        </div>
      )}

      {suggestions.length === 0 && tier2Preview && (
        <div
          className="tier2-card"
          onMouseDown={(e) => {
            e.preventDefault();
            void runCommand(query);
          }}
        >
          <span className="tier2-badge">Open Source</span>
          <span className="tier2-label" title={tier2Preview.open_target}>
            {tier2Preview.display_label}
          </span>
          <span className="tier2-meta">
            {tier2Preview.hit.result_kind === "file" ? "File" : tier2Preview.hit.app_name} ·{" "}
            {formatRelativeTime(tier2Preview.hit.captured_at)}
          </span>
        </div>
      )}

      {suggestions.length > 1 && (
        <ul className="suggestions" role="listbox">
          {suggestions.map((item, idx) => {
            const isSelected = idx === selectedIndex;
            return (
              <li
                key={`${item.kind}-${item.id}-${item.trigger}`}
                role="option"
                aria-selected={isSelected}
                className={`suggestion-row${isSelected ? " selected" : ""}`}
                onMouseEnter={() => setSelectedIndex(idx)}
                onMouseDown={(e) => {
                  e.preventDefault();
                  void runCommand(item.trigger);
                }}
              >
                <div className="suggestion-left">
                  <span className={`kind-badge kind-${item.kind}`}>
                    {suggestionBadgeLabel(item)}
                  </span>
                  <span className="suggestion-trigger">{item.trigger}</span>
                  {item.window_hint && (
                    <span className="suggestion-title">{item.window_hint}</span>
                  )}
                </div>
                <div className="suggestion-right">
                  <span className="suggestion-type">{item.launch_type}</span>
                </div>
              </li>
            );
          })}
        </ul>
      )}

      {suggestions.length === 0 && memoryHits.length > 0 && (
        <ul className="memory-results" role="listbox">
          {memoryHits.map((hit, idx) => {
            const isSelected = idx === selectedIndex;
            const isFile = hit.result_kind === "file";
            const isClip = hit.result_kind === "clip";

            return (
              <li
                key={`${hit.result_kind}-${hit.id}`}
                role="option"
                aria-selected={isSelected}
                className={`memory-row${isSelected ? " selected" : ""}`}
                onMouseEnter={() => setSelectedIndex(idx)}
              >
                {isFile ? (
                  <button
                    type="button"
                    className="file-icon-box"
                    title={hit.file_path ?? hit.window_title}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => void openFileHit(hit)}
                  >
                    <svg width="20" height="20" viewBox="0 0 24 24" fill="none">
                      <path
                        d="M14 2H6C4.89543 2 4 2.89543 4 4V20C4 21.1046 4.89543 22 6 22H18C19.1046 22 20 21.1046 20 20V8L14 2Z"
                        stroke="currentColor"
                        strokeWidth="1.8"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      />
                      <path
                        d="M14 2V8H20"
                        stroke="currentColor"
                        strokeWidth="1.8"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      />
                    </svg>
                    <span className="file-kind-tag">
                      {(hit.file_type ?? "FILE").toUpperCase()}
                    </span>
                  </button>
                ) : isClip ? (
                  <button
                    type="button"
                    className="file-icon-box is-clip"
                    title="Copy clipboard item"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => void copyMemoryText(hit)}
                  >
                    <svg width="19" height="19" viewBox="0 0 24 24" fill="none">
                      <path
                        d="M9 5H7C5.89543 5 5 5.89543 5 7V19C5 20.1046 5.89543 21 7 21H17C18.1046 21 19 20.1046 19 19V7C19 5.89543 18.1046 5 17 5H15M9 5C9 3.89543 9.89543 3 11 3H13C14.1046 3 15 3.89543 15 5M9 5C9 6.10457 9.89543 7 11 7H13C14.1046 7 15 6.10457 15 5"
                        stroke="currentColor"
                        strokeWidth="1.8"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      />
                    </svg>
                    <span className="file-kind-tag">CLIP</span>
                  </button>
                ) : (
                  <button
                    type="button"
                    className="thumb-button"
                    title="Preview full capture"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => setPreviewHit(hit)}
                  >
                    <img
                      src={convertFileSrc(hit.image_path)}
                      alt={hit.window_title}
                      className="memory-thumb"
                      loading="lazy"
                    />
                  </button>
                )}

                <div
                  className="memory-meta"
                  onMouseDown={(e) => {
                    e.preventDefault();
                    if (isFile) {
                      void openFileHit(hit);
                    } else if (isClip) {
                      void copyMemoryText(hit);
                    } else {
                      setPreviewHit(hit);
                    }
                  }}
                >
                  <div className="memory-header">
                    <span
                      className={`kind-badge kind-${
                        isFile ? "file" : isClip ? "clip" : "screen"
                      }`}
                    >
                      {isFile ? "File" : isClip ? "Clip" : "Screen"}
                    </span>
                    <span className="memory-app">{hit.app_name}</span>
                    {isFile && hit.page_number && (
                      <span className="pdf-page-badge">Page {hit.page_number}</span>
                    )}
                    {!isClip && (
                      <span className={`memory-source source-${hit.match_source || "text"}`}>
                        {hit.match_source === "hybrid"
                          ? "Hybrid"
                          : hit.match_source === "visual"
                            ? "Visual"
                            : "Text"}
                      </span>
                    )}
                    <span className="memory-title" title={hit.file_path ?? hit.window_title}>
                      {hit.window_title}
                    </span>
                    <span className="memory-time">{formatRelativeTime(hit.captured_at)}</span>
                  </div>
                  <div className="memory-snippet">
                    {renderSnippet(hit.snippet, hit.ocr_text, hit.window_title)}
                  </div>
                </div>

                {isFile ? (
                  <div className="file-action-group">
                    <button
                      type="button"
                      className="copy-button primary"
                      onMouseDown={(e) => e.preventDefault()}
                      onClick={() => void openFileHit(hit)}
                    >
                      Open File
                    </button>
                    <button
                      type="button"
                      className="copy-button"
                      onMouseDown={(e) => e.preventDefault()}
                      onClick={() => void copyMemoryText(hit)}
                    >
                      Copy Excerpt
                    </button>
                  </div>
                ) : isClip ? (
                  <button
                    type="button"
                    className="copy-button primary"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => void copyMemoryText(hit)}
                  >
                    Copy Back
                  </button>
                ) : (
                  <button
                    type="button"
                    className="copy-button"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => void copyMemoryText(hit)}
                  >
                    Copy Text
                  </button>
                )}
              </li>
            );
          })}
        </ul>
      )}

      {previewHit && (
        <div
          className="preview-modal-backdrop"
          onMouseDown={(e) => {
            e.preventDefault();
            setPreviewHit(null);
          }}
        >
          <div
            className="preview-modal"
            onMouseDown={(e) => {
              e.stopPropagation();
            }}
          >
            <div className="preview-modal-header">
              <div className="preview-modal-title">
                <span className="memory-app">{previewHit.app_name}</span>
                <span className="memory-title">{previewHit.window_title}</span>
                <span className="memory-time">{formatRelativeTime(previewHit.captured_at)}</span>
              </div>
              <div className="preview-modal-actions">
                <button
                  type="button"
                  className="copy-button"
                  onClick={() => void copyMemoryText(previewHit)}
                >
                  Copy Text
                </button>
                <button
                  type="button"
                  className="close-button"
                  onClick={() => setPreviewHit(null)}
                >
                  Close
                </button>
              </div>
            </div>

            <div className="preview-image-wrap">
              <img
                src={convertFileSrc(previewHit.image_path)}
                alt={previewHit.window_title}
                className="preview-image"
              />
            </div>
          </div>
        </div>
      )}
    </main>
  );
}

export default App;
