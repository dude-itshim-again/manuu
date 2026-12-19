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

interface UtilityResult {
  kind_label: string;
  expression: string;
  answer: string;
  detail: string;
}

interface RagSourceItem {
  index: number;
  kind: "Screen" | "PDF" | "File" | "Clip" | string;
  title: string;
  capture_id: number | null;
  image_path: string | null;
  source_path: string | null;
  file_path: string | null;
  page_number: number | null;
  timestamp: string;
  app_name: string;
  excerpt: string;
}

interface RagState {
  active: boolean;
  requestId: number;
  question: string;
  streaming: boolean;
  answer: string;
  sources: RagSourceItem[];
  offlineNotice: string | null;
  error: string | null;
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

interface LanDropSessionDto {
  session_id: number;
  url: string;
  svg_qr: string;
  expires_at: string;
  share_mode: string;
  share_label: string;
  download_dir: string;
}

interface LanDropReceivedEvent {
  session_id: number;
  kind: string;
  label: string;
  saved_path: string | null;
}

const BASE_WIDTH = 640;
const BASE_HEIGHT = 72;
const MAX_HEIGHT = 480;
const MAX_RAG_HEIGHT = 520;
const LANDROP_CARD_HEIGHT = 310;
const ALIAS_ROW_HEIGHT = 42;
const MEMORY_ROW_HEIGHT = 82;
const CONFIRM_BAR_HEIGHT = 56;
const TIER2_BANNER_HEIGHT = 64;
const UTILITY_CARD_HEIGHT = 68;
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
  if (lower.startsWith("?")) return "Ask RAG";
  if (lower.startsWith("ask:")) return "Ask RAG";
  if (lower.startsWith("file:")) return "Files";
  if (lower.startsWith("screen:")) return "Screens";
  if (lower.startsWith("clip:")) return "Clipboard";
  if (lower.startsWith("snip:")) return "Snippets";
  if (lower.startsWith("bm:")) return "Bookmarks";
  return null;
}

function parseAskQuestion(raw: string): string | null {
  const trimmed = raw.trim();
  const lower = trimmed.toLowerCase();
  if (trimmed.startsWith("?")) {
    const rest = trimmed.slice(1).trim();
    return rest || null;
  }
  if (lower.startsWith("ask:")) {
    const rest = trimmed.slice(4).trim();
    return rest || null;
  }
  return null;
}

const EMPTY_RAG_STATE: RagState = {
  active: false,
  requestId: 0,
  question: "",
  streaming: false,
  answer: "",
  sources: [],
  offlineNotice: null,
  error: null,
};

function suggestionBadgeLabel(item: SuggestionItem): string {
  if (item.kind === "action") return "Action";
  if (item.kind === "workflow") return "Workflow";
  if (item.kind === "snippet") return "Snippet";
  if (item.kind === "plugin") return "Plugin";
  if (item.kind === "workspace") return "Workspace";
  if (item.kind === "bookmark") return "Bookmark";
  return "Action";
}

export function App() {
  const [query, setQuery] = useState("");
  const [suggestions, setSuggestions] = useState<SuggestionItem[]>([]);
  const [utilityResult, setUtilityResult] = useState<UtilityResult | null>(null);
  const [tier2Preview, setTier2Preview] = useState<Tier2Preview | null>(null);
  const [memoryHits, setMemoryHits] = useState<MemorySearchHit[]>([]);
  const [selectedIndex, setSelectedIndex] = useState(0);
  const [previewHit, setPreviewHit] = useState<MemorySearchHit | null>(null);
  const [pendingConfirm, setPendingConfirm] = useState<PendingConfirmation | null>(null);
  const [isListening, setIsListening] = useState(false);
  const [voiceError, setVoiceError] = useState<string | null>(null);
  const [ragState, setRagState] = useState<RagState>(EMPTY_RAG_STATE);
  const [lanDropSession, setLanDropSession] = useState<LanDropSessionDto | null>(null);
  const [lanDropEvents, setLanDropEvents] = useState<LanDropReceivedEvent[]>([]);

  const inputRef = useRef<HTMLInputElement>(null);
  const shownAtRef = useRef<number>(0);
  const isHidingRef = useRef(false);
  const pendingConfirmRef = useRef<PendingConfirmation | null>(null);
  pendingConfirmRef.current = pendingConfirm;
  const ragRequestRef = useRef<number>(0);
  const ragStreamingRef = useRef<boolean>(false);
  ragStreamingRef.current = ragState.streaming;
  const lanDropSessionRef = useRef<LanDropSessionDto | null>(null);
  lanDropSessionRef.current = lanDropSession;

  const syncWindowHeight = useCallback(
    async (opts: {
      aliasCount: number;
      memoryCount: number;
      hasUtility: boolean;
      hasTier2: boolean;
      hasConfirm: boolean;
      hasNotice: boolean;
      hasPreview: boolean;
      hasRag: boolean;
      hasLanDrop: boolean;
    }) => {
      const win = getCurrentWindow();
      let targetHeight = BASE_HEIGHT;

      if (opts.hasPreview) {
        targetHeight = MAX_HEIGHT;
      } else if (opts.hasRag) {
        targetHeight = MAX_RAG_HEIGHT;
      } else if (opts.hasLanDrop) {
        targetHeight = BASE_HEIGHT + LANDROP_CARD_HEIGHT;
      } else {
        let extra = 0;
        if (opts.hasConfirm) {
          extra += CONFIRM_BAR_HEIGHT;
        }
        if (opts.hasNotice) {
          extra += NOTICE_HEIGHT;
        }
        if (opts.hasUtility) {
          extra += UTILITY_CARD_HEIGHT;
        } else if (opts.hasTier2) {
          extra += TIER2_BANNER_HEIGHT;
        }
        if (!opts.hasUtility) {
          if (opts.memoryCount > 0) {
            extra += DROPDOWN_CHROME + opts.memoryCount * MEMORY_ROW_HEIGHT;
          } else if (opts.aliasCount > 1) {
            extra += DROPDOWN_CHROME + opts.aliasCount * ALIAS_ROW_HEIGHT;
          }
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
      setUtilityResult(null);
      setTier2Preview(null);
      setMemoryHits([]);
      setSelectedIndex(0);
      setPreviewHit(null);
      setPendingConfirm(null);
      setIsListening(false);
      setVoiceError(null);
      setRagState(EMPTY_RAG_STATE);
      setLanDropSession(null);
      setLanDropEvents([]);
      ragRequestRef.current = 0;
      const win = getCurrentWindow();
      await win.setSize(new LogicalSize(BASE_WIDTH, BASE_HEIGHT));
      await win.hide();
      void invoke("stop_landrop").catch(() => {});
      void invoke("cancel_ask").catch(() => {});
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

  const startAskMemory = useCallback(
    async (question: string) => {
      setSuggestions([]);
      setUtilityResult(null);
      setTier2Preview(null);
      setMemoryHits([]);
      setPendingConfirm(null);
      setVoiceError(null);
      try {
        const reqId = await invoke<number>("ask_memory", { question });
        ragRequestRef.current = reqId;
        setRagState({
          active: true,
          requestId: reqId,
          question,
          streaming: true,
          answer: "",
          sources: [],
          offlineNotice: null,
          error: null,
        });
      } catch (err) {
        setRagState({
          active: true,
          requestId: 0,
          question,
          streaming: false,
          answer: "",
          sources: [],
          offlineNotice: null,
          error: String(err),
        });
      }
    },
    [],
  );

  const openCitation = useCallback(
    async (src: RagSourceItem) => {
      if (src.kind === "Clip") {
        await invoke("copy_clipboard_item", { text: src.excerpt }).catch(() => {});
        await hideWindow();
        return;
      }
      if ((src.kind === "File" || src.kind === "PDF") && (src.file_path || src.source_path)) {
        await invoke("open_file_hit", {
          filePath: src.file_path ?? src.source_path,
          pageNumber: src.page_number,
        }).catch(() => {});
        await hideWindow();
        return;
      }
      if (src.image_path) {
        setPreviewHit({
          id: src.capture_id ?? src.index,
          result_kind: "screen",
          captured_at: src.timestamp,
          app_name: src.app_name,
          window_title: src.title,
          source_path: src.source_path,
          image_path: src.image_path,
          file_path: src.file_path,
          file_type: null,
          page_number: src.page_number,
          ocr_text: src.excerpt,
          snippet: src.excerpt,
          match_source: "hybrid",
          score: 1,
        });
      }
    },
    [hideWindow],
  );

  const sendToPhone = useCallback(
    async (kind: "file" | "text", target: string) => {
      setSuggestions([]);
      setMemoryHits([]);
      setTier2Preview(null);
      setUtilityResult(null);
      setRagState(EMPTY_RAG_STATE);
      try {
        const session = await invoke<LanDropSessionDto>("start_landrop_share", {
          kind,
          target,
        });
        setLanDropSession(session);
        setLanDropEvents([]);
      } catch (err) {
        setVoiceError(String(err));
      }
    },
    [],
  );

  const stopLanDrop = useCallback(async () => {
    setLanDropSession(null);
    setLanDropEvents([]);
    await invoke("stop_landrop").catch(() => {});
    focusInput();
  }, [focusInput]);

  const openBookmarkHit = useCallback(
    async (url: string) => {
      try {
        await invoke("open_bookmark_url", { url });
      } catch (err) {
        console.error("open_bookmark_url failed:", err);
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

      const askQ = parseAskQuestion(trimmed);
      if (askQ) {
        await startAskMemory(askQ);
        return;
      }

      try {
        const res = await invoke<ExecuteResult>("execute_query", { input: trimmed });
        if (res.action === "ask_memory" && res.target) {
          await startAskMemory(res.target);
          return;
        }
        if (res.action === "landrop" && res.target) {
          const parsed = JSON.parse(res.target) as LanDropSessionDto;
          setSuggestions([]);
          setMemoryHits([]);
          setTier2Preview(null);
          setUtilityResult(null);
          setRagState(EMPTY_RAG_STATE);
          setLanDropSession(parsed);
          setLanDropEvents([]);
          return;
        }
        if (res.status === "confirm_required" && res.action_id && res.summary) {
          setPendingConfirm({ actionId: res.action_id, summary: res.summary });
          return;
        }
        if (res.action === "plugin_text") {
          setUtilityResult({
            kind_label: "Plugin",
            expression: res.trigger ?? trimmed,
            answer: res.target ?? res.message,
            detail: `${res.trigger ?? "Plugin"} output (copied to clipboard)`,
          });
          return;
        }
        if (
          (res.action === "memory_search" || res.action === "plugin_items") &&
          res.memory_hits.length > 0
        ) {
          setMemoryHits(res.memory_hits);
          setSelectedIndex(0);
          return;
        }
      } catch (err) {
        console.error("execute_query failed:", err);
      }
      await hideWindow();
    },
    [hideWindow, startAskMemory],
  );

  useEffect(() => {
    const win = getCurrentWindow();
    const unlisteners: Array<() => void> = [];

    listen("command-bar-shown", () => {
      shownAtRef.current = Date.now();
      setQuery("");
      setSuggestions([]);
      setUtilityResult(null);
      setTier2Preview(null);
      setMemoryHits([]);
      setSelectedIndex(0);
      setPreviewHit(null);
      setPendingConfirm(null);
      setVoiceError(null);
      setRagState(EMPTY_RAG_STATE);
      setLanDropSession(null);
      setLanDropEvents([]);
      ragRequestRef.current = 0;
      void syncWindowHeight({
        aliasCount: 0,
        memoryCount: 0,
        hasUtility: false,
        hasTier2: false,
        hasConfirm: false,
        hasNotice: false,
        hasPreview: false,
        hasRag: false,
        hasLanDrop: false,
      });
      focusInput();
    }).then((u) => unlisteners.push(u));

    listen<LanDropReceivedEvent>("landrop-received", (event) => {
      if (lanDropSessionRef.current && event.payload.session_id === lanDropSessionRef.current.session_id) {
        setLanDropEvents((prev) => [event.payload, ...prev].slice(0, 6));
      }
    }).then((u) => unlisteners.push(u));

    listen<number>("landrop-stopped", (event) => {
      if (lanDropSessionRef.current && event.payload === lanDropSessionRef.current.session_id) {
        setLanDropSession(null);
      }
    }).then((u) => unlisteners.push(u));

    listen<{ request_id: number; sources: RagSourceItem[] }>("rag_sources", (event) => {
      if (event.payload.request_id !== ragRequestRef.current) return;
      setRagState((prev) => ({ ...prev, sources: event.payload.sources }));
    }).then((u) => unlisteners.push(u));

    listen<{ request_id: number; token: string }>("rag_token", (event) => {
      if (event.payload.request_id !== ragRequestRef.current) return;
      setRagState((prev) => ({ ...prev, answer: prev.answer + event.payload.token }));
    }).then((u) => unlisteners.push(u));

    listen<{ request_id: number; cancelled: boolean; offline: boolean; error: string | null }>(
      "rag_done",
      (event) => {
        if (event.payload.request_id !== ragRequestRef.current) return;
        setRagState((prev) => ({
          ...prev,
          streaming: false,
          offlineNotice: event.payload.offline
            ? event.payload.error || "Local LLM server is offline."
            : null,
          error: !event.payload.offline ? event.payload.error : null,
        }));
      },
    ).then((u) => unlisteners.push(u));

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
      setUtilityResult(null);
      setTier2Preview(null);
      setMemoryHits([]);
      setSelectedIndex(0);
      return;
    }

    setPendingConfirm(null);

    const lower = trimmed.toLowerCase();
    const isAskMode = lower.startsWith("?") || lower.startsWith("ask:");
    if (isAskMode) {
      setUtilityResult(null);
      setSuggestions([]);
      setTier2Preview(null);
      setMemoryHits([]);
      return;
    }

    setRagState(EMPTY_RAG_STATE);
    const hasScopePrefix =
      lower.startsWith("file:") ||
      lower.startsWith("screen:") ||
      lower.startsWith("clip:") ||
      lower.startsWith("snip:") ||
      lower.startsWith("bm:");

    if (!hasScopePrefix) {
      invoke<UtilityResult | null>("evaluate_utility", { input: trimmed })
        .then((util) => {
          if (cancelled) return;
          if (util) {
            setUtilityResult(util);
            setSuggestions([]);
            setTier2Preview(null);
            setMemoryHits([]);
            return;
          }
          setUtilityResult(null);
          runSuggestionsAndMemory();
        })
        .catch(() => {
          if (!cancelled) {
            setUtilityResult(null);
            runSuggestionsAndMemory();
          }
        });
    } else {
      setUtilityResult(null);
      runSuggestionsAndMemory();
    }

    function runSuggestionsAndMemory() {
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
            const delay =
              lower.startsWith("clip:") || lower.startsWith("snip:") || lower.startsWith("bm:")
                ? 40
                : 150;
            searchTimer = window.setTimeout(() => {
              Promise.all([
                lower.startsWith("clip:") || lower.startsWith("snip:") || lower.startsWith("bm:")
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
    }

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
      hasUtility: Boolean(utilityResult),
      hasTier2: Boolean(tier2Preview) && suggestions.length === 0,
      hasConfirm: Boolean(pendingConfirm),
      hasNotice: Boolean(voiceError),
      hasPreview: Boolean(previewHit),
      hasRag: ragState.active,
      hasLanDrop: Boolean(lanDropSession),
    });
  }, [
    suggestions.length,
    memoryHits.length,
    utilityResult,
    tier2Preview,
    pendingConfirm,
    voiceError,
    previewHit,
    ragState.active,
    lanDropSession,
    syncWindowHeight,
  ]);

  const confirmPending = useCallback(async () => {
    if (!pendingConfirm) return;
    const id = pendingConfirm.actionId;
    setPendingConfirm(null);
    try {
      const res = await invoke<ExecuteResult>("confirm_action", {
        actionId: id,
      });
      if (res.action === "plugin_text") {
        setSuggestions([]);
        setMemoryHits([]);
        setUtilityResult({
          kind_label: "Plugin",
          expression: res.trigger ?? "Plugin",
          answer: res.target ?? res.message,
          detail: `${res.trigger ?? "Plugin"} output (copied to clipboard)`,
        });
        return;
      }
      if (res.action === "plugin_items" && res.memory_hits.length > 0) {
        setSuggestions([]);
        setMemoryHits(res.memory_hits);
        setSelectedIndex(0);
        return;
      }
    } catch (err) {
      console.error("confirm_action failed:", err);
    }
    await hideWindow();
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
      } else if (lanDropSession) {
        void stopLanDrop();
      } else if (ragStreamingRef.current) {
        void invoke("cancel_ask").catch(() => {});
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
      if (utilityResult) {
        void invoke("copy_clipboard_item", { text: utilityResult.answer })
          .catch(() => navigator.clipboard.writeText(utilityResult.answer))
          .finally(() => {
            void hideWindow();
          });
      } else if (suggestions.length > 0) {
        const topMatch = suggestions[selectedIndex] ?? suggestions[0];
        void runCommand(topMatch ? topMatch.trigger : query);
      } else if (tier2Preview) {
        void runCommand(query);
      } else if (memoryHits.length > 0) {
        const hit = memoryHits[selectedIndex] ?? memoryHits[0];
        if (hit) {
          if (hit.result_kind === "file") {
            void openFileHit(hit);
          } else if (hit.result_kind === "bookmark" && hit.source_path) {
            void openBookmarkHit(hit.source_path);
          } else if (hit.result_kind === "snippet" && hit.source_path) {
            void runCommand(`!${hit.source_path}`);
          } else if (hit.result_kind === "plugin" && (hit.file_path || hit.source_path)) {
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
  const askQuestionPreview = parseAskQuestion(query);

  const renderCitedAnswer = (text: string, sources: RagSourceItem[]) => {
    const parts = text.split(/(\[\d+\])/g);
    return parts.map((part, idx) => {
      const m = /^\[(\d+)\]$/.exec(part);
      if (!m) return <Fragment key={idx}>{part}</Fragment>;
      const num = Number(m[1]);
      const src = sources.find((s) => s.index === num);
      if (!src) return <Fragment key={idx}>{part}</Fragment>;
      return (
        <button
          key={idx}
          type="button"
          className="inline-cite-chip"
          title={`${src.kind}: ${src.title}`}
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => void openCitation(src)}
        >
          [{num}]
        </button>
      );
    });
  };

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

        {askQuestionPreview ? (
          <span className="hint-pill rag-pill">
            <span className="kind-badge kind-rag">Ask AI</span>
            <span className="hint-label">{askQuestionPreview}</span>
            <kbd>Enter</kbd>
          </span>
        ) : utilityResult ? (
          <span className="hint-pill utility-pill">
            <span className="kind-badge kind-utility">{utilityResult.kind_label}</span>
            <span className="hint-label">{utilityResult.answer}</span>
            <kbd>Enter</kbd>
          </span>
        ) : activeSuggestion ? (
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

      {lanDropSession && (
        <section className="landrop-card" aria-label="Zero-App LAN Phone Drop">
          <div className="landrop-qr-wrap">
            <img
              src={`data:image/svg+xml;utf8,${encodeURIComponent(lanDropSession.svg_qr)}`}
              alt="Scan QR from phone browser"
              className="landrop-qr-img"
            />
          </div>
          <div className="landrop-info">
            <div className="landrop-head">
              <span className="kind-badge kind-landrop">LAN Drop</span>
              <strong className="landrop-share-label" title={lanDropSession.share_label}>
                {lanDropSession.share_label}
              </strong>
            </div>
            <p className="landrop-url">{lanDropSession.url}</p>
            <p className="landrop-sub">
              Scan from phone on same Wi-Fi · Uploads save to{" "}
              <code>Downloads\OmniDrops</code> · Auto-stops in 5m
            </p>
            {lanDropEvents.length > 0 && (
              <div className="landrop-events">
                {lanDropEvents.map((ev, i) => (
                  <span key={i} className="landrop-event-pill">
                    ✓ Received {ev.kind}: {ev.label}
                  </span>
                ))}
              </div>
            )}
            <div className="landrop-actions">
              <button
                type="button"
                className="copy-button"
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => void invoke("copy_clipboard_item", { text: lanDropSession.url })}
              >
                Copy URL
              </button>
              <button
                type="button"
                className="copy-button danger-pill"
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => void stopLanDrop()}
              >
                Stop Transfer
              </button>
            </div>
          </div>
        </section>
      )}

      {!lanDropSession && ragState.active && (
        <section className="rag-panel" aria-label="Local RAG Answer">
          <div className="rag-header">
            <div className="rag-title-group">
              <span className="kind-badge kind-rag">Local RAG</span>
              <span className="rag-status-text">
                {ragState.streaming
                  ? "Streaming from localhost..."
                  : ragState.offlineNotice
                    ? "Local LLM offline (sources ready)"
                    : "Answer ready"}
              </span>
            </div>
            <div className="rag-actions">
              {ragState.streaming && (
                <button
                  type="button"
                  className="copy-button"
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => void invoke("cancel_ask")}
                >
                  Stop (Esc)
                </button>
              )}
              {ragState.answer && (
                <button
                  type="button"
                  className="copy-button primary"
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() =>
                    void invoke("copy_clipboard_item", { text: ragState.answer }).finally(() =>
                      void hideWindow(),
                    )
                  }
                >
                  Copy Answer
                </button>
              )}
            </div>
          </div>

          {ragState.offlineNotice && (
            <div className="rag-offline-banner">{ragState.offlineNotice}</div>
          )}
          {ragState.error && <div className="rag-error-banner">{ragState.error}</div>}

          <div className="rag-answer-body">
            {ragState.answer ? (
              <p className="rag-answer-text">
                {renderCitedAnswer(ragState.answer, ragState.sources)}
              </p>
            ) : ragState.streaming ? (
              <p className="rag-answer-placeholder">Thinking with local model...</p>
            ) : null}
          </div>

          {ragState.sources.length > 0 && (
            <div className="rag-sources-list">
              {ragState.sources.map((src) => (
                <button
                  key={src.index}
                  type="button"
                  className="rag-source-chip"
                  title={src.excerpt}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => void openCitation(src)}
                >
                  <span className="rag-cite-num">[{src.index}]</span>
                  <span className="rag-cite-kind">
                    {src.kind}
                    {src.page_number ? ` p.${src.page_number}` : ""}
                  </span>
                  <span className="rag-cite-title">{src.title}</span>
                </button>
              ))}
            </div>
          )}
        </section>
      )}

      {!lanDropSession && !ragState.active && utilityResult && (
        <div
          className="utility-card"
          onMouseDown={(e) => {
            e.preventDefault();
            void invoke("copy_clipboard_item", { text: utilityResult.answer })
              .catch(() => navigator.clipboard.writeText(utilityResult.answer))
              .finally(() => {
                void hideWindow();
              });
          }}
        >
          <span className="kind-badge kind-utility">{utilityResult.kind_label}</span>
          <div className="utility-main">
            <strong className="utility-answer">{utilityResult.answer}</strong>
            <span className="utility-detail">{utilityResult.detail}</span>
          </div>
          <span className="utility-copy-hint">
            <kbd>Enter</kbd> Copy
          </span>
        </div>
      )}

      {!utilityResult && suggestions.length === 0 && tier2Preview && (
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
            const isSnippet = hit.result_kind === "snippet";
            const isPlugin = hit.result_kind === "plugin";
            const isBookmark = hit.result_kind === "bookmark";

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
                ) : isClip || isSnippet || isPlugin || isBookmark ? (
                  <button
                    type="button"
                    className={`file-icon-box ${isSnippet ? "is-snippet" : isPlugin ? "is-plugin" : isBookmark ? "is-bookmark" : "is-clip"}`}
                    title={
                      isSnippet
                        ? "Expand & paste snippet"
                        : isBookmark
                          ? "Open bookmark"
                          : "Copy item"
                    }
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => {
                      if (isBookmark && hit.source_path) {
                        void openBookmarkHit(hit.source_path);
                      } else if (isSnippet && hit.source_path) {
                        void runCommand(`!${hit.source_path}`);
                      } else if (isPlugin && (hit.file_path || hit.source_path)) {
                        void openFileHit(hit);
                      } else {
                        void copyMemoryText(hit);
                      }
                    }}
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
                    <span className="file-kind-tag">
                      {isSnippet ? "SNIP" : isPlugin ? "PLUG" : isBookmark ? "BM" : "CLIP"}
                    </span>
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
                    } else if (isBookmark && hit.source_path) {
                      void openBookmarkHit(hit.source_path);
                    } else if (isSnippet && hit.source_path) {
                      void runCommand(`!${hit.source_path}`);
                    } else if (isPlugin && (hit.file_path || hit.source_path)) {
                      void openFileHit(hit);
                    } else if (isClip || isPlugin) {
                      void copyMemoryText(hit);
                    } else {
                      setPreviewHit(hit);
                    }
                  }}
                >
                  <div className="memory-header">
                    <span
                      className={`kind-badge kind-${
                        isFile
                          ? "file"
                          : isSnippet
                            ? "snippet"
                            : isPlugin
                              ? "plugin"
                              : isBookmark
                                ? "bookmark"
                                : isClip
                                  ? "clip"
                                  : "screen"
                      }`}
                    >
                      {isFile
                        ? "File"
                        : isSnippet
                          ? "Snippet"
                          : isPlugin
                            ? "Plugin"
                            : isBookmark
                              ? "Bookmark"
                              : isClip
                                ? "Clip"
                                : "Screen"}
                    </span>
                    <span className="memory-app">{hit.app_name}</span>
                    {isFile && hit.page_number && (
                      <span className="pdf-page-badge">Page {hit.page_number}</span>
                    )}
                    {!isClip && !isSnippet && !isPlugin && !isBookmark && (
                      <span className={`memory-source source-${hit.match_source || "text"}`}>
                        {hit.match_source === "hybrid"
                          ? "Hybrid"
                          : hit.match_source === "visual"
                            ? "Visual"
                            : "Text"}
                      </span>
                    )}
                    <span className="memory-title" title={hit.file_path ?? hit.source_path ?? hit.window_title}>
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
                      onClick={() => void sendToPhone("file", hit.file_path ?? hit.source_path ?? "")}
                    >
                      Send to Phone
                    </button>
                  </div>
                ) : isBookmark ? (
                  <button
                    type="button"
                    className="copy-button primary"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => {
                      if (hit.source_path) void openBookmarkHit(hit.source_path);
                    }}
                  >
                    Open URL
                  </button>
                ) : isClip ? (
                  <div className="file-action-group">
                    <button
                      type="button"
                      className="copy-button primary"
                      onMouseDown={(e) => e.preventDefault()}
                      onClick={() => void copyMemoryText(hit)}
                    >
                      Copy Back
                    </button>
                    <button
                      type="button"
                      className="copy-button"
                      onMouseDown={(e) => e.preventDefault()}
                      onClick={() => void sendToPhone("text", hit.ocr_text)}
                    >
                      Send to Phone
                    </button>
                  </div>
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
