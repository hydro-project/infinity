import { useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useSocket } from "./useSocket";
import { workerFactory } from "./workerFactory";
import {
  msgTag,
  msgPayload,
  ChatView,
  SessionSidebar,
  MigratePicker,
  DiffView,
  Spinner,
  PinIcon,
  SunIcon,
  MoonIcon,
  MonitorIcon,
  remoteModels,
  remoteFailedProviders,
  remoteOfThread,
  remoteStatusKind,
  sameModel,
  sortByFavorites,
  toggleFavorite,
  reorderFavorites,
} from "infinity-ui";
import type {
  ClientMessage,
  DaemonMessage,
  DisplaySegment,
  SessionInfo,
  ModelInfo,
  ModelRef,
  ProviderFailure,
  RemoteInfo,
  SpinnerState,
  MessageItemType as MessageItem,
  TokenUsage,
} from "infinity-ui";
import css from "./App.module.css";
import chatCss from "infinity-ui/src/components/ChatPanel.module.css";

const WS_URL = import.meta.env.VITE_WS_PORT
  ? `ws://${window.location.hostname}:${import.meta.env.VITE_WS_PORT}`
  : `ws://${window.location.host}`;

type Theme = "light" | "dark" | "system";

function getInitialTheme(): Theme {
  return (localStorage.getItem("infinity-theme") as Theme) ?? "system";
}

function resolveTheme(t: Theme): "light" | "dark" {
  if (t !== "system") return t;
  return window.matchMedia("(prefers-color-scheme: light)").matches
    ? "light"
    : "dark";
}

/** Outlined (or filled, when `filled`) star for the favorite toggle. */
function StarIcon({ filled }: { filled: boolean }) {
  return (
    <svg
      width="13"
      height="13"
      viewBox="0 0 24 24"
      fill={filled ? "currentColor" : "none"}
      stroke="currentColor"
      strokeWidth="2"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2" />
    </svg>
  );
}

/** Six-dot grip marking a favorite's drag handle. */
function GripIcon() {
  return (
    <svg
      width="12"
      height="12"
      viewBox="0 0 24 24"
      fill="currentColor"
      aria-hidden="true"
    >
      {[6, 12, 18].map((y) => (
        <g key={y}>
          <circle cx="9" cy={y} r="1.8" />
          <circle cx="15" cy={y} r="1.8" />
        </g>
      ))}
    </svg>
  );
}

/** Space kept free below the model dropdown, in px. */
const DROPDOWN_BOTTOM_MARGIN = 12;

/** Compact context-window size for the model dropdown, e.g. `100k ctx`. */
function formatContextSize(cw: number): string {
  return cw >= 1_000_000
    ? `${Math.round(cw / 1_000_000)}m ctx`
    : `${Math.round(cw / 1_000)}k ctx`;
}

export function App() {
  const [msgState, setMsgState] = useState<{
    messages: MessageItem[];
    gen: number;
  }>({ messages: [], gen: 0 });
  const messages = msgState.messages;
  const setMessages = useCallback(
    (updater: MessageItem[] | ((prev: MessageItem[]) => MessageItem[])) => {
      setMsgState((prev) => ({
        ...prev,
        messages:
          typeof updater === "function" ? updater(prev.messages) : updater,
      }));
    },
    [],
  );
  const resetMessages = useCallback(() => {
    setMsgState((prev) => ({ messages: [], gen: prev.gen + 1 }));
    inputDraftRef.current = "";
  }, []);
  const [sessions, setSessions] = useState<Record<string, SessionInfo>>({});
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [failedProviders, setFailedProviders] = useState<ProviderFailure[]>([]);
  const [modelName, setModelName] = useState("");
  const [providerName, setProviderName] = useState("");
  const [modelMenuOpen, setModelMenuOpen] = useState(false);
  // Ordered favorite models (persisted by the daemon). May include models
  // that are not currently available; those are simply not shown.
  const [favorites, setFavorites] = useState<ModelRef[]>([]);
  const favoritesRef = useRef<ModelRef[]>([]);
  // Height available to the model dropdown below the pill, so long model
  // lists scroll inside the viewport instead of overflowing the page.
  const [modelMenuMaxHeight, setModelMenuMaxHeight] = useState<number | null>(
    null,
  );
  const modelPillWrapRef = useRef<HTMLDivElement>(null);
  const modelPanelRef = useRef<HTMLDivElement>(null);
  // An in-progress drag of a favorite: the dragged model and the live
  // (previewed) order of the displayed favorites. Committed on release.
  const [favoriteDrag, setFavoriteDrag] = useState<{
    model: ModelRef;
    order: ModelRef[];
  } | null>(null);
  const [contextWindow, setContextWindow] = useState(0);
  const [totalTokens, setTotalTokens] = useState(0);
  const [spinner, setSpinner] = useState<SpinnerState | null>(null);
  const [sidebarPinned, setSidebarPinned] = useState(true);
  const [sidebarHover, setSidebarHover] = useState(false);
  const [sidebarWidth, setSidebarWidth] = useState(272);
  const [theme, setTheme] = useState<Theme>(getInitialTheme);
  const [resolved, setResolved] = useState<"light" | "dark">(() =>
    resolveTheme(getInitialTheme()),
  );
  const [newSessionPickerOpen, setNewSessionPickerOpen] = useState(false);
  const [migratePickerOpen, setMigratePickerOpen] = useState(false);
  const [remotes, setRemotes] = useState<RemoteInfo[]>([]);
  const [pendingChoices, setPendingChoices] = useState<
    { id: string; prompt: string; choices: string[]; default: number }[]
  >([]);
  const [views, setViews] = useState<Record<string, any>>({});
  const [activeTab, setActiveTab] = useState<string | null>(null);
  const [chatPinned, setChatPinned] = useState(false);
  const [chatHover, setChatHover] = useState(false);
  const [chatPanelWidth, setChatPanelWidth] = useState(420);
  const [chatAsTab, setChatAsTab] = useState(false);
  const [dirEntries, setDirEntries] = useState<string[]>([]);
  // Thread navigation: viewThreadId is the currently viewed thread (null = root).
  // threadStack tracks the path from root so we can pop back when threads close.
  // e.g. [childA, grandchildB] means we navigated root → childA → grandchildB.
  const [viewThreadId, setViewThreadId] = useState<string | null>(null);
  const threadStackRef = useRef<string[]>([]);

  const sessionRef = useRef<string | null>(null);
  const threadRef = useRef<string | null>(null);
  const pendingInputRef = useRef<string[]>([]);
  // The model most recently selected while no session was connected. Passed
  // when creating new sessions so the choice applies from the first request.
  const pendingModelRef = useRef<ModelRef | null>(null);
  const sendRef = useRef<(msg: ClientMessage) => void>(() => {});
  // Track whether we're currently accumulating assistant text
  const streamingRef = useRef(false);
  const chatSpinnerPortalRef = useRef<HTMLDivElement>(null);
  const inputDraftRef = useRef("");
  const sidebarDragging = useRef(false);
  // Track whether we've received Connected for the current session
  const [sessionConnected, setSessionConnected] = useState(false);
  // The session/thread we want to be attached to; re-sent after the WebSocket
  // reconnects. The daemon closes the socket when it loses (or can't reach) a
  // remote session, so this is how a failed remote connection gets retried.
  const connectTargetRef = useRef<{
    sessionId: string;
    threadId: string | null;
  } | null>(null);
  // Latest remote statuses, readable synchronously from message handlers.
  const remotesRef = useRef<RemoteInfo[]>([]);
  // Set when Connect is deferred until the target's remote is connected;
  // `RemotesUpdated` then sends it.
  const awaitingRemoteRef = useRef(false);

  /** Whether the session's host (local, or its remote) can accept a Connect. */
  const hostReady = useCallback((sessionId: string) => {
    const remote = remoteOfThread(sessionId);
    if (remote === null) return true;
    const info = remotesRef.current.find((r) => r.name === remote);
    return info !== undefined && remoteStatusKind(info.status) === "connected";
  }, []);

  /**
   * Connect to the given session/thread. If it lives on a remote that is not
   * connected, defer until `RemotesUpdated` reports it connected.
   */
  const sendConnect = useCallback(
    (sessionId: string, threadId: string | null) => {
      setSessionConnected(false);
      connectTargetRef.current = { sessionId, threadId };
      if (!hostReady(sessionId)) {
        awaitingRemoteRef.current = true;
        return;
      }
      awaitingRemoteRef.current = false;
      sendRef.current({
        Connect: { root_thread_id: sessionId, thread_id: threadId },
      });
    },
    [hostReady],
  );

  /** Forget the connect target (explicit disconnect / new session). */
  const clearConnectTarget = useCallback(() => {
    connectTargetRef.current = null;
    awaitingRemoteRef.current = false;
  }, []);

  /** Check if a message's thread_id matches the thread we're currently viewing. */
  const isForCurrentView = useCallback(
    (msgThreadId: string | null) => {
      // While still connecting, the target session counts as the view, so
      // e.g. a failed Connect's error is shown.
      const viewing =
        viewThreadId ??
        threadRef.current ??
        connectTargetRef.current?.sessionId ??
        null;
      // null thread_id = root, root_thread_id = root
      return msgThreadId === null || msgThreadId === viewing;
    },
    [viewThreadId],
  );

  // Sync resolved theme from preference + system
  useEffect(() => {
    setResolved(resolveTheme(theme));
    localStorage.setItem("infinity-theme", theme);
    if (theme === "system") {
      const mq = window.matchMedia("(prefers-color-scheme: light)");
      const onChange = () => setResolved(resolveTheme("system"));
      mq.addEventListener("change", onChange);
      return () => mq.removeEventListener("change", onChange);
    }
  }, [theme]);

  // Apply resolved theme to document
  useEffect(() => {
    document.documentElement.setAttribute("data-theme", resolved);
  }, [resolved]);

  const toggleTheme = useCallback(() => {
    setTheme((t) =>
      t === "dark" ? "light" : t === "light" ? "system" : "dark",
    );
  }, []);

  const appendMessage = useCallback((item: MessageItem) => {
    setMessages((prev) => [...prev, item]);
  }, []);

  const updateLastAssistant = useCallback((chunk: string) => {
    setMessages((prev) => {
      const last = prev[prev.length - 1];
      if (last && last.type === "assistant" && !last.done) {
        const updated = [...prev];
        updated[updated.length - 1] = { ...last, text: last.text + chunk };
        return updated;
      }
      return [...prev, { type: "assistant", text: chunk, done: false }];
    });
  }, []);

  const finishAssistant = useCallback(() => {
    setMessages((prev) => {
      const last = prev[prev.length - 1];
      if (last && last.type === "assistant" && !last.done) {
        const updated = [...prev];
        updated[updated.length - 1] = { ...last, done: true };
        return updated;
      }
      return prev;
    });
  }, []);

  const processDaemonMessage = useCallback(
    (msg: DaemonMessage) => {
      // Handle replayed messages recursively
      const processOne = (m: DaemonMessage) => {
        const tag = msgTag(m);
        switch (tag) {
          case "Welcome": {
            const p = msgPayload<{
              sessions: Record<string, SessionInfo>;
              available_models: ModelInfo[];
              default_model_name: string;
              default_context_window: number;
              provider_name: string;
              remotes: RemoteInfo[];
              failed_providers?: ProviderFailure[];
              favorite_models?: ModelRef[];
            }>(m);
            setSessions(p.sessions);
            setModels(p.available_models);
            favoritesRef.current = p.favorite_models ?? [];
            setFavorites(favoritesRef.current);
            setFailedProviders(p.failed_providers ?? []);
            setModelName(p.default_model_name);
            setProviderName(p.provider_name);
            setContextWindow(p.default_context_window);
            remotesRef.current = p.remotes ?? [];
            setRemotes(remotesRef.current);
            // Re-connect to the session we were viewing (or connecting to)
            // before the WS dropped.
            const target = connectTargetRef.current;
            if (target) {
              sendConnect(target.sessionId, target.threadId);
            }
            break;
          }
          case "FavoriteModelsUpdated": {
            const p = msgPayload<{
              favorite_models: ModelRef[];
              default_model_name: string;
              default_context_window: number;
              provider_name: string;
            }>(m);
            favoritesRef.current = p.favorite_models;
            setFavorites(p.favorite_models);
            // Before a session exists, the pill shows the model the next
            // session will use: the new default, unless the user explicitly
            // picked one.
            if (!sessionRef.current && !pendingModelRef.current) {
              setModelName(p.default_model_name);
              setProviderName(p.provider_name);
              setContextWindow(p.default_context_window);
            }
            break;
          }
          case "Connected": {
            const p = msgPayload<{
              root_thread_id: string;
              thread_id: string;
              model_name: string;
              context_window: number;
              title: string | null;
              total_tokens_used: number;
              provider_id: string;
            }>(m);
            sessionRef.current = p.root_thread_id;
            threadRef.current = p.thread_id;
            // Sessions attached without a Connect (CreateSession) become the
            // reconnect target too.
            if (connectTargetRef.current?.sessionId !== p.root_thread_id) {
              connectTargetRef.current = {
                sessionId: p.root_thread_id,
                threadId: null,
              };
            }
            awaitingRemoteRef.current = false;
            setModelName(p.model_name);
            setProviderName(p.provider_id);
            setContextWindow(p.context_window);
            setTotalTokens(p.total_tokens_used);
            setSessionConnected(true);
            // Flush pending inputs
            for (const text of pendingInputRef.current) {
              sendRef.current({
                UserInput: { thread_id: p.thread_id, text },
              });
            }
            pendingInputRef.current = [];
            break;
          }
          case "StartOutput": {
            const p = msgPayload<{ thread_id: string | null }>(m);
            if (isForCurrentView(p.thread_id)) {
              streamingRef.current = false;
              setSpinner((prev) => (prev === "tool" ? "thinking" : "loading"));
            }
            break;
          }
          case "TextChunk": {
            const p = msgPayload<{ thread_id: string | null; chunk: string }>(
              m,
            );
            if (isForCurrentView(p.thread_id)) {
              setSpinner("thinking");
              const chunk = !streamingRef.current
                ? p.chunk.trimStart()
                : p.chunk;
              streamingRef.current = true;
              if (chunk) updateLastAssistant(chunk);
            }
            break;
          }
          case "ThinkingStart": {
            const p = msgPayload<{ thread_id: string | null }>(m);
            if (isForCurrentView(p.thread_id)) {
              setSpinner("thinking");
            }
            break;
          }
          case "ThinkingChunk": {
            const p = msgPayload<{ thread_id: string | null; chunk: string }>(
              m,
            );
            if (isForCurrentView(p.thread_id)) {
              setSpinner("thinking");
              setMessages((prev) => {
                const last = prev[prev.length - 1];
                if (last && last.type === "thinking" && !last.done) {
                  const updated = [...prev];
                  updated[updated.length - 1] = {
                    ...last,
                    text: last.text + p.chunk,
                  };
                  return updated;
                }
                return [
                  ...prev,
                  { type: "thinking", text: p.chunk, done: false },
                ];
              });
            }
            break;
          }
          case "ThinkingEnd": {
            const p = msgPayload<{ thread_id: string | null }>(m);
            if (isForCurrentView(p.thread_id)) {
              setMessages((prev) => {
                const last = prev[prev.length - 1];
                if (last && last.type === "thinking" && !last.done) {
                  const updated = [...prev];
                  updated[updated.length - 1] = { ...last, done: true };
                  return updated;
                }
                return prev;
              });
            }
            break;
          }
          case "ToolCall": {
            const p = msgPayload<{
              name: string;
              args: string;
              thread_id: string | null;
              display_as: string | null;
            }>(m);
            if (isForCurrentView(p.thread_id)) {
              finishAssistant();
              streamingRef.current = false;
              setSpinner("tool");
              const displayText = p.display_as ?? `${p.name}(${p.args})`;
              appendMessage({ type: "tool_call", name: p.name, displayText });
            }
            break;
          }
          case "ToolResult": {
            const p = msgPayload<{
              segments: DisplaySegment[];
              thread_id: string | null;
            }>(m);
            if (isForCurrentView(p.thread_id)) {
              appendMessage({
                type: "tool_result",
                segments: p.segments,
              });
              // The result arrived — the model continues its turn.
              setSpinner((prev) => (prev === "tool" ? "thinking" : prev));
            }
            break;
          }
          case "ResponseDone": {
            const p = msgPayload<{
              thread_id: string | null;
              token_usage: TokenUsage | null;
            }>(m);
            if (isForCurrentView(p.thread_id)) {
              if (p.token_usage) {
                const total =
                  p.token_usage.total_tokens ??
                  (p.token_usage.input_tokens ?? 0) +
                    (p.token_usage.output_tokens ?? 0);
                setTotalTokens(total);
              }
              finishAssistant();
              streamingRef.current = false;
              setSpinner((prev) => (prev === "tool" ? prev : null));
            }
            break;
          }
          case "UserInputEcho": {
            const p = msgPayload<{ thread_id: string | null; text: string }>(m);
            if (isForCurrentView(p.thread_id)) {
              finishAssistant();
              appendMessage({ type: "user", text: p.text });
              setSpinner("loading");
              streamingRef.current = false;
            }
            break;
          }
          case "Info": {
            const p = msgPayload<{ thread_id: string | null; text: string }>(m);
            if (isForCurrentView(p.thread_id)) {
              appendMessage({ type: "info", text: p.text });
            }
            break;
          }
          case "Error": {
            const p = msgPayload<{ thread_id: string | null; text: string }>(m);
            if (isForCurrentView(p.thread_id)) {
              appendMessage({ type: "error", text: p.text });
            }
            break;
          }
          case "CompactionApplied": {
            const p = msgPayload<{ thread_id: string | null }>(m);
            if (isForCurrentView(p.thread_id)) {
              appendMessage({ type: "compaction" });
              // The pre-compaction usage is stale; reset the context indicator
              // until the next response reports fresh usage.
              setTotalTokens(0);
            }
            break;
          }
          case "ModelSwitched": {
            const p = msgPayload<{
              thread_id: string;
              model_name: string;
              context_window: number;
              provider_id: string;
            }>(m);
            if (isForCurrentView(p.thread_id)) {
              setModelName(p.model_name);
              setProviderName(p.provider_id);
              setContextWindow(p.context_window);
              appendMessage({
                type: "info",
                text: `Switched model to ${p.provider_id}: ${p.model_name}`,
              });
            }
            break;
          }
          case "SubscriptionEvent": {
            const p = msgPayload<{
              name: string;
              text: string;
              thread_id: string | null;
            }>(m);
            if (isForCurrentView(p.thread_id)) {
              appendMessage({
                type: "subscription",
                name: p.name,
                text: p.text,
              });
              setSpinner("loading");
            }
            break;
          }
          case "SessionsUpdated": {
            const p = msgPayload<{ sessions: Record<string, SessionInfo> }>(m);
            setSessions((prev) => {
              const next = { ...prev, ...p.sessions };
              const stack = threadStackRef.current;
              const sid = sessionRef.current;
              if (stack.length > 0 && sid && next[sid]) {
                const threads = next[sid].threads;
                const currentView = stack[stack.length - 1];
                if (!threads.some((t) => t.thread_id === currentView)) {
                  // Current thread gone — pop until we find one that exists.
                  while (
                    stack.length > 0 &&
                    !threads.some(
                      (t) => t.thread_id === stack[stack.length - 1],
                    )
                  ) {
                    stack.pop();
                  }
                  const newView =
                    stack.length > 0 ? stack[stack.length - 1] : null;
                  threadStackRef.current = stack;
                  setViewThreadId(newView);
                  resetMessages();
                  setSpinner(null);
                  setPendingChoices([]);
                  setViews({});
                  setActiveTab(null);
                  setChatAsTab(false);
                  streamingRef.current = false;
                  sendConnect(sid, newView);
                }
              }
              return next;
            });
            break;
          }
          case "Replay": {
            const p = msgPayload<{
              history: DaemonMessage[];
              pending_choices: DaemonMessage[];
              views: Record<string, any>;
              in_progress?: boolean;
            }>(m);
            // A Replay always carries the complete transcript for the
            // connected thread, so rebuild the view from scratch instead of
            // appending. On a WS reconnect (Welcome → re-Connect) the old
            // transcript is still loaded; appending the replayed history
            // duplicated the entire message list (and DOM) on every
            // reconnect, degrading performance permanently. Bumping the
            // generation invalidates MessageList's prefix cache so the
            // fresh list re-renders once. (Unlike resetMessages, keep the
            // input draft — the user may be mid-typing during a blip.)
            setMsgState((prev) => ({ messages: [], gen: prev.gen + 1 }));
            setPendingChoices([]);
            streamingRef.current = false;
            for (const h of p.history) processOne(h);
            // After replay, mark any open assistant as done
            finishAssistant();
            // If the response is still in progress, the spinner state
            // implied by the end of the history (thinking, tool, …) is live
            // and more events will follow. Otherwise the response finished
            // and the spinner clears — except a trailing unresolved tool
            // call, which keeps its "tool" spinner (same as a live
            // ResponseDone, and matching the terminal's WaitingToolCall).
            if (!p.in_progress) {
              setSpinner((prev) => (prev === "tool" ? prev : null));
            }
            for (const c of p.pending_choices) processOne(c);
            if (p.views && Object.keys(p.views).length > 0) {
              setViews(p.views);
            }
            break;
          }
          case "ViewUpdate": {
            const p = msgPayload<{
              thread_id: string | null;
              view_type: string;
              content: any;
            }>(m);
            if (isForCurrentView(p.thread_id)) {
              setViews((prev) => ({ ...prev, [p.view_type]: p.content }));
            }
            break;
          }
          case "UserChoiceRequired": {
            const p = msgPayload<{
              thread_id: string | null;
              id: string;
              prompt: string;
              choices: string[];
              default: number;
            }>(m);
            if (isForCurrentView(p.thread_id)) {
              setPendingChoices((prev) => [...prev, p]);
            }
            break;
          }
          case "UserChoiceComplete": {
            const p = msgPayload<{ choice_id: string }>(m);
            setPendingChoices((prev) =>
              prev.filter((c) => c.id !== p.choice_id),
            );
            break;
          }
          case "DirectoryListing": {
            const p = msgPayload<{ request_path: string; entries: string[] }>(
              m,
            );
            setDirEntries(p.entries);
            break;
          }
          // Ignored for now
          case "OAuthRequired":
          case "DisconnectNotIdle":
          case "DetachedIdle":
            break;
          case "RemotesUpdated": {
            const p = msgPayload<{ remotes: RemoteInfo[] }>(m);
            remotesRef.current = p.remotes;
            setRemotes(p.remotes);
            const target = connectTargetRef.current;
            if (
              awaitingRemoteRef.current &&
              target &&
              hostReady(target.sessionId)
            ) {
              sendConnect(target.sessionId, target.threadId);
            }
            break;
          }
          case "MigrateStarted": {
            appendMessage({ type: "info", text: "Migrating session\u2026" });
            break;
          }
          case "MigrateComplete": {
            const p = msgPayload<{
              root_thread_id: string;
              new_root_thread_id: string;
            }>(m);
            if (sessionRef.current === p.root_thread_id) {
              sendRef.current("Disconnect");
              clearConnectTarget();
              sessionRef.current = null;
              threadRef.current = null;
              threadStackRef.current = [];
              setViewThreadId(null);
              resetMessages();
              setSpinner(null);
              setPendingChoices([]);
              setViews({});
              setActiveTab(null);
              setChatAsTab(false);
              streamingRef.current = false;
              sendConnect(p.new_root_thread_id, null);
            }
            appendMessage({ type: "info", text: "Migration complete" });
            break;
          }
          case "MigrateError": {
            const p = msgPayload<{ root_thread_id: string; error: string }>(m);
            appendMessage({
              type: "error",
              text: `Migration failed: ${p.error}`,
            });
            break;
          }
        }
      };
      processOne(msg);
    },
    [
      appendMessage,
      updateLastAssistant,
      finishAssistant,
      isForCurrentView,
      sendConnect,
      hostReady,
      clearConnectTarget,
    ],
  );

  const { send, status } = useSocket({
    url: WS_URL,
    onMessage: processDaemonMessage,
  });
  sendRef.current = send;

  const handleSend = useCallback(
    (text: string) => {
      if (threadRef.current) {
        send({ UserInput: { thread_id: threadRef.current, text } });
      } else {
        pendingInputRef.current.push(text);
        setNewSessionPickerOpen(true);
      }
    },
    [send],
  );

  const navigateTo = useCallback(
    (sessionId: string, threadId: string | null) => {
      const switchingSession =
        threadRef.current !== null && threadRef.current !== sessionId;

      // Disconnect from current view
      if (sessionRef.current) {
        send("Disconnect");
      }

      // Build thread stack from sessions data
      if (threadId) {
        const info = sessions[sessionId];
        const stack: string[] = [];
        let cur: string | null = threadId;
        while (cur && cur !== sessionId) {
          stack.unshift(cur);
          const t = info?.threads.find((th) => th.thread_id === cur);
          cur = t?.parent_thread_id ?? null;
        }
        threadStackRef.current = stack;
      } else {
        threadStackRef.current = [];
      }

      setViewThreadId(threadId);
      resetMessages();
      setSpinner(null);
      setPendingChoices([]);
      setViews({});
      setActiveTab(null);
      setChatAsTab(false);
      streamingRef.current = false;

      if (switchingSession) {
        sessionRef.current = null;
        threadRef.current = null;
      }
      sendConnect(sessionId, threadId);
    },
    [send, sessions, sendConnect],
  );

  const handleArchiveSession = useCallback(() => {
    if (!sessionRef.current) return;
    send({ ArchiveSession: { root_thread_id: sessionRef.current } });
    sessionRef.current = null;
    threadRef.current = null;
    setViewThreadId(null);
    threadStackRef.current = [];
    resetMessages();
    setSpinner(null);
    setPendingChoices([]);
    setViews({});
    setActiveTab(null);
    setChatAsTab(false);
    streamingRef.current = false;
    clearConnectTarget();
    setSessionConnected(false);
  }, [send, clearConnectTarget]);

  const handleNewSession = useCallback(() => {
    if (sessionRef.current) {
      send("Disconnect");
    }
    sessionRef.current = null;
    threadRef.current = null;
    setViewThreadId(null);
    threadStackRef.current = [];
    resetMessages();
    setSpinner(null);
    setPendingChoices([]);
    setViews({});
    setActiveTab(null);
    setChatAsTab(false);
    streamingRef.current = false;
    clearConnectTarget();
    setSessionConnected(false);
    setNewSessionPickerOpen(true);
  }, [send, clearConnectTarget]);

  const handleNewSessionConfirm = useCallback(
    (destination: string | null, cwd: string) => {
      setNewSessionPickerOpen(false);
      send({
        CreateSession: {
          cwd,
          location: destination,
          model: pendingModelRef.current,
        },
      });
    },
    [send],
  );

  const handleNewSessionCancel = useCallback(() => {
    setNewSessionPickerOpen(false);
    pendingInputRef.current = [];
  }, []);

  const handleChoiceSelect = useCallback((index: number) => {
    setPendingChoices((prev) => {
      if (prev.length === 0) return prev;
      sendRef.current({
        UserChoiceAnswered: { choice_id: prev[0].id, selected: index },
      });
      return prev.slice(1);
    });
  }, []);

  const handleModelSelect = useCallback(
    (m: ModelInfo) => {
      setModelMenuOpen(false);
      const target = viewThreadId ?? threadRef.current;
      if (target) {
        // No optimistic update — the pill changes when the daemon confirms
        // with ModelSwitched.
        send({
          SwitchModel: {
            thread_id: target,
            model: { provider_id: m.provider_id, model_id: m.model_id },
          },
        });
      } else {
        // No session yet — remember the choice for the next CreateSession
        // and reflect it in the pill immediately (there is no daemon
        // confirmation to wait for).
        pendingModelRef.current = {
          provider_id: m.provider_id,
          model_id: m.model_id,
        };
        setModelName(m.display_name);
        setProviderName(m.provider_id);
        setContextWindow(m.context_window);
      }
    },
    [send, viewThreadId],
  );

  const currentHost =
    (sessionRef.current && sessions[sessionRef.current]?.remote) ?? null;

  // The model picker must list the models of the daemon that actually runs
  // the active session: a remote daemon may have a different provider/model
  // catalog than the local one.
  const currentModels: ModelInfo[] = (() => {
    if (!currentHost) return models;
    const remote = remotes.find((r) => r.name === currentHost);
    return remote ? remoteModels(remote.status) : [];
  })();
  // Favorites first (in the user's order), then the rest in catalog order.
  const sortedModels = sortByFavorites(currentModels, favorites);
  const isFavorite = (m: ModelRef) => favorites.some((f) => sameModel(f, m));
  const visibleFavoriteCount = sortedModels.filter(isFavorite).length;
  // While dragging, the favorites are shown in the previewed order.
  const displayedModels = favoriteDrag
    ? [
        ...favoriteDrag.order.flatMap(
          (f) => sortedModels.find((m) => sameModel(m, f)) ?? [],
        ),
        ...sortedModels.slice(visibleFavoriteCount),
      ]
    : sortedModels;

  const updateFavorites = useCallback(
    (next: ModelRef[]) => {
      // Optimistic: the daemon persists the list and broadcasts
      // FavoriteModelsUpdated (with the resulting default) to every client.
      favoritesRef.current = next;
      setFavorites(next);
      send({ SetFavoriteModels: { favorite_models: next } });
    },
    [send],
  );
  const handleToggleFavorite = useCallback(
    (m: ModelRef) => updateFavorites(toggleFavorite(favoritesRef.current, m)),
    [updateFavorites],
  );

  // Drag-to-reorder favorites. The handle captures the pointer, so the
  // drag keeps tracking (and the hover dropdown stays open) even when the
  // pointer strays outside the panel.
  const handleDragStart = (e: React.PointerEvent, m: ModelRef) => {
    if (e.button !== 0) return;
    e.preventDefault();
    e.currentTarget.setPointerCapture(e.pointerId);
    setFavoriteDrag({
      model: m,
      order: sortedModels.slice(0, visibleFavoriteCount),
    });
  };
  const handleDragMove = (e: React.PointerEvent) => {
    if (!favoriteDrag) return;
    const panel = modelPanelRef.current;
    if (!panel) return;
    // The dragged favorite goes after every other favorite row whose
    // midpoint is above the pointer.
    const others = Array.from(
      panel.querySelectorAll<HTMLElement>(
        "[data-favorite]:not([data-dragging])",
      ),
    );
    const index = others.filter((row) => {
      const r = row.getBoundingClientRect();
      return r.top + r.height / 2 < e.clientY;
    }).length;
    const rest = favoriteDrag.order.filter(
      (f) => !sameModel(f, favoriteDrag.model),
    );
    const order = [
      ...rest.slice(0, index),
      favoriteDrag.model,
      ...rest.slice(index),
    ];
    if (order.some((f, i) => !sameModel(f, favoriteDrag.order[i]))) {
      setFavoriteDrag({ ...favoriteDrag, order });
    }
  };
  const handleDragEnd = () => {
    if (!favoriteDrag) return;
    const before = sortedModels.slice(0, visibleFavoriteCount);
    if (favoriteDrag.order.some((f, i) => !sameModel(f, before[i]))) {
      updateFavorites(
        reorderFavorites(favoritesRef.current, favoriteDrag.order),
      );
    }
    setFavoriteDrag(null);
  };

  // Fit the open dropdown between the pill and the bottom of the viewport.
  useEffect(() => {
    if (!modelMenuOpen) return;
    const measure = () => {
      const wrap = modelPillWrapRef.current;
      if (!wrap) return;
      const bottom = wrap.getBoundingClientRect().bottom;
      setModelMenuMaxHeight(
        Math.max(0, window.innerHeight - bottom - DROPDOWN_BOTTOM_MARGIN),
      );
    };
    measure();
    window.addEventListener("resize", measure);
    return () => window.removeEventListener("resize", measure);
  }, [modelMenuOpen]);

  const currentFailedProviders: ProviderFailure[] = (() => {
    if (!currentHost) return failedProviders;
    const remote = remotes.find((r) => r.name === currentHost);
    return remote ? remoteFailedProviders(remote.status) : [];
  })();

  const handleMigrateConfirm = useCallback(
    (destination: string | null, cwd: string) => {
      setMigratePickerOpen(false);
      if (sessionRef.current) {
        send({
          RequestMigrate: {
            root_thread_id: sessionRef.current,
            to: destination,
            dest_cwd: cwd,
          },
        });
      }
    },
    [send],
  );

  const handleMigrateCancel = useCallback(() => {
    setMigratePickerOpen(false);
  }, []);

  const handleToggleSidebarPin = useCallback(() => {
    setSidebarPinned((p) => {
      if (p) setSidebarHover(true);
      return !p;
    });
  }, []);

  const handleSidebarDragState = useCallback((d: boolean) => {
    sidebarDragging.current = d;
  }, []);

  const handleInputValueChange = useCallback((v: string) => {
    inputDraftRef.current = v;
  }, []);

  const handleToggleChatPin = useCallback(() => {
    setChatPinned((p) => {
      if (p) setChatHover(true);
      return !p;
    });
  }, []);

  const chatDragging = useRef(false);
  const onChatDragStart = useCallback((e: React.MouseEvent) => {
    e.preventDefault();
    chatDragging.current = true;
    const onMove = (ev: MouseEvent) => {
      if (!chatDragging.current) return;
      const newW = Math.min(
        700,
        Math.max(300, window.innerWidth - ev.clientX - 12),
      );
      setChatPanelWidth(newW);
    };
    const onUp = () => {
      chatDragging.current = false;
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  }, []);

  const contextPct =
    contextWindow > 0 ? Math.min(100, (totalTokens / contextWindow) * 100) : 0;

  const viewKeys = Object.keys(views);
  const hasViews = viewKeys.length > 0;
  const chatVisible =
    (chatPinned || chatHover || pendingChoices.length > 0) && !chatAsTab;
  const chatPanelOffset =
    hasViews && chatPinned && !chatAsTab ? chatPanelWidth + 16 : 24;

  // Whether the floating chat panel has finished sliding in and now fully
  // covers the top-right corner (where the portal spinner lives). Set on the
  // slide-in transition's end, cleared as soon as the panel starts hiding, so
  // the spinner keeps animating while visible during the slide and only
  // pauses once actually obscured.
  const [chatCovering, setChatCovering] = useState(false);
  useEffect(() => {
    if (!chatVisible) setChatCovering(false);
  }, [chatVisible]);

  // Auto-select first view tab when views first appear
  useEffect(() => {
    if (hasViews && activeTab === null) {
      setActiveTab(viewKeys[0]);
    }
  }, [hasViews]);

  // Edge hover zones for unpinned panels, with velocity-based flick detection
  const EDGE_SIZE = 16;
  const DEHOVER_BUFFER = 40;
  const VELOCITY_THRESHOLD = 4800; // px/s
  const Y_VELOCITY_MAX = 400; // px/s
  const SMOOTHING = 0.3; // exponential moving average factor
  const lastMouseRef = useRef({ x: 0, y: 0, t: 0, vx: 0, vy: 0 });
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      const now = performance.now();
      const dt = (now - lastMouseRef.current.t) / 1000;
      const dx = e.clientX - lastMouseRef.current.x;
      const dy = e.clientY - lastMouseRef.current.y;
      const instantVx = dt > 0 ? dx / dt : 0;
      const instantVy = dt > 0 ? dy / dt : 0;
      const vx =
        lastMouseRef.current.t === 0
          ? instantVx
          : SMOOTHING * instantVx + (1 - SMOOTHING) * lastMouseRef.current.vx;
      const vy =
        lastMouseRef.current.t === 0
          ? instantVy
          : SMOOTHING * instantVy + (1 - SMOOTHING) * lastMouseRef.current.vy;
      lastMouseRef.current = { x: e.clientX, y: e.clientY, t: now, vx, vy };

      const horizontalFlick = Math.abs(vy) < Y_VELOCITY_MAX;

      if (!sidebarPinned) {
        if (
          e.clientX <= EDGE_SIZE ||
          (horizontalFlick &&
            vx < -VELOCITY_THRESHOLD &&
            e.clientX <= sidebarWidth + 12)
        ) {
          setSidebarHover(true);
        } else if (
          !sidebarDragging.current &&
          e.clientX > sidebarWidth + 12 + DEHOVER_BUFFER
        ) {
          setSidebarHover(false);
        }
      }
      if (hasViews && !chatPinned && !chatAsTab) {
        const fromRight = window.innerWidth - e.clientX;
        if (
          fromRight <= EDGE_SIZE ||
          (horizontalFlick &&
            vx > VELOCITY_THRESHOLD &&
            fromRight <= chatPanelWidth + 12)
        ) {
          setChatHover(true);
        } else if (
          !chatDragging.current &&
          fromRight > chatPanelWidth + 12 + DEHOVER_BUFFER
        ) {
          setChatHover(false);
        }
      }
    };
    window.addEventListener("mousemove", onMove);
    return () => window.removeEventListener("mousemove", onMove);
  }, [
    sidebarPinned,
    chatPinned,
    chatAsTab,
    hasViews,
    sidebarWidth,
    chatPanelWidth,
  ]);

  return (
    <div
      className={css.root}
      style={
        {
          "--chat-panel-offset": `${chatPanelOffset}px`,
          "--chat-panel-width": `${chatPanelWidth}px`,
        } as React.CSSProperties
      }
    >
      <SessionSidebar
        sessions={sessions}
        activeSessionId={sessionRef.current}
        activeThreadId={viewThreadId}
        pinned={sidebarPinned}
        visible={sidebarHover}
        remotes={remotes}
        localStatus={status}
        onSelect={navigateTo}
        onNew={handleNewSession}
        onTogglePin={handleToggleSidebarPin}
        onWidthChange={setSidebarWidth}
        onDragStateChange={handleSidebarDragState}
      />
      <div className={css.topRight} data-menu-open={modelMenuOpen || undefined}>
        {chatAsTab && (
          <button
            className={css.archivePill}
            onClick={() => {
              setChatAsTab(false);
              setActiveTab(viewKeys[0] ?? null);
            }}
            aria-label="Move chat back to side panel"
            title="Move chat back to side panel"
          >
            <svg
              width="16"
              height="16"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
            >
              <polyline points="9 18 15 12 9 6" />
              <rect x="3" y="3" width="18" height="18" rx="2" fill="none" />
            </svg>
          </button>
        )}
        {sessionRef.current && (
          <button
            className={css.hostPill}
            onClick={() => setMigratePickerOpen(true)}
            aria-label="Migrate session"
          >
            {currentHost ?? "local"}
          </button>
        )}
        <div
          ref={modelPillWrapRef}
          className={css.modelPillWrap}
          onMouseEnter={() => setModelMenuOpen(true)}
          onMouseLeave={() => setModelMenuOpen(false)}
        >
          <span className={css.infoPill} data-testid="model-pill">
            {providerName && `${providerName}: `}
            {modelName}
            {modelName && " \u00b7 "}
            {Math.round(contextPct)}% context
          </span>
          {modelMenuOpen &&
            (currentModels.length > 0 || currentFailedProviders.length > 0) && (
              <div className={css.modelDropdown}>
                <div
                  ref={modelPanelRef}
                  className={css.modelDropdownPanel}
                  data-testid="model-dropdown"
                  data-dragging={favoriteDrag ? true : undefined}
                  style={
                    modelMenuMaxHeight !== null
                      ? { maxHeight: modelMenuMaxHeight }
                      : undefined
                  }
                >
                  {displayedModels.map((m, i) => {
                    const selected =
                      m.provider_id === providerName &&
                      m.display_name === modelName;
                    const favorite = i < visibleFavoriteCount;
                    const dragging =
                      favoriteDrag !== null && sameModel(favoriteDrag.model, m);
                    return (
                      <div
                        key={`${m.provider_id}/${m.model_id}`}
                        className={css.modelOption}
                        data-testid="model-option"
                        data-selected={selected || undefined}
                        data-favorite={favorite || undefined}
                        data-dragging={dragging || undefined}
                        data-divider-after={
                          (favorite &&
                            i === visibleFavoriteCount - 1 &&
                            i < displayedModels.length - 1) ||
                          undefined
                        }
                      >
                        <button
                          className={css.modelFavoriteToggle}
                          data-testid="model-favorite-toggle"
                          aria-label={
                            favorite
                              ? `Unfavorite ${m.display_name}`
                              : `Favorite ${m.display_name}`
                          }
                          aria-pressed={favorite}
                          title={
                            favorite
                              ? "Remove from favorites"
                              : "Add to favorites (the first favorite is the default for new sessions)"
                          }
                          onClick={(e) => {
                            e.stopPropagation();
                            handleToggleFavorite(m);
                          }}
                        >
                          <StarIcon filled={favorite} />
                        </button>
                        <button
                          className={css.modelOptionSelect}
                          data-testid="model-option-select"
                          onClick={() => handleModelSelect(m)}
                        >
                          <span className={css.modelOptionProvider}>
                            {m.provider_id}
                          </span>
                          <span className={css.modelOptionName}>
                            {m.display_name}
                          </span>
                          <span className={css.modelOptionCtx}>
                            {formatContextSize(m.context_window)}
                          </span>
                          <span className={css.modelOptionCheck}>
                            {selected ? "\u2713" : ""}
                          </span>
                        </button>
                        {visibleFavoriteCount > 1 && (
                          <span className={css.modelReorder}>
                            {favorite && (
                              <span
                                className={css.modelDragHandle}
                                data-testid="model-drag-handle"
                                role="button"
                                aria-label={`Drag to reorder ${m.display_name}`}
                                title="Drag to reorder (the first favorite is the default for new sessions)"
                                onPointerDown={(e) => handleDragStart(e, m)}
                                onPointerMove={handleDragMove}
                                onPointerUp={handleDragEnd}
                                onPointerCancel={() => setFavoriteDrag(null)}
                              >
                                <GripIcon />
                              </span>
                            )}
                          </span>
                        )}
                      </div>
                    );
                  })}
                  {currentFailedProviders.map((f) => (
                    <div
                      key={`failed/${f.provider_id}`}
                      className={css.modelFailure}
                      data-testid="model-provider-failure"
                      title={f.error}
                    >
                      <span className={css.modelOptionProvider}>
                        {f.provider_id}
                      </span>
                      <span className={css.modelFailureText}>
                        unavailable: {f.error}
                      </span>
                    </div>
                  ))}
                </div>
              </div>
            )}
        </div>
        {sessionRef.current && (
          <button
            className={css.archivePill}
            onClick={handleArchiveSession}
            aria-label="Archive session"
          >
            <svg
              width="16"
              height="16"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
            >
              <rect x="2" y="3" width="20" height="5" rx="1" />
              <path d="M4 8v11a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8" />
              <path d="M10 12h4" />
            </svg>
          </button>
        )}
        <button
          className={css.themePill}
          onClick={toggleTheme}
          aria-label="Toggle theme"
        >
          {theme === "dark" ? (
            <MoonIcon size={14} />
          ) : theme === "light" ? (
            <SunIcon size={14} />
          ) : (
            <MonitorIcon size={14} />
          )}
        </button>
        <div ref={chatSpinnerPortalRef} className={css.chatSpinnerPortal} />
      </div>
      <div className={css.mainContent}>
        {hasViews && (
          <nav className={css.viewNav}>
            {chatAsTab && (
              <button
                className={
                  activeTab === "__chat" ? css.viewTabActive : css.viewTab
                }
                onClick={() => setActiveTab("__chat")}
              >
                Chat
              </button>
            )}
            {viewKeys.map((key) => (
              <button
                key={key}
                className={activeTab === key ? css.viewTabActive : css.viewTab}
                onClick={() => setActiveTab(key)}
              >
                {key.charAt(0).toUpperCase() + key.slice(1)}
              </button>
            ))}
          </nav>
        )}
        <div className={css.mainBody}>
          {(!hasViews || (chatAsTab && activeTab === "__chat")) && (
            <div style={{ height: "100%" }}>
              <ChatView
                messages={messages}
                generation={msgState.gen}
                spinner={spinner}
                onSend={handleSend}
                inputDisabled={status !== "connected" || !sessionConnected}
                pendingChoice={pendingChoices[0] ?? null}
                onChoiceSelect={handleChoiceSelect}
                theme={resolved}
                initialInputValue={inputDraftRef.current}
                onInputValueChange={handleInputValueChange}
              />
            </div>
          )}
          {views.diff && (
            <div
              style={{
                display: activeTab === "diff" ? undefined : "none",
                height: "100%",
              }}
            >
              <DiffView
                files={views.diff.files ?? []}
                theme={resolved}
                workerFactory={workerFactory}
              />
            </div>
          )}
          {hasViews && activeTab !== "diff" && activeTab !== "__chat" && (
            <div style={{ padding: 24, color: "var(--text-muted)" }}>
              Unsupported view: {activeTab}
            </div>
          )}
        </div>
      </div>
      {hasViews && !chatAsTab && (
        <div
          className={`${chatCss.chatPanel} ${!chatVisible ? chatCss.chatPanelHidden : ""}`}
          data-floating={chatVisible && !chatPinned ? "" : undefined}
          onTransitionEnd={(e) => {
            if (
              e.target === e.currentTarget &&
              e.propertyName === "transform" &&
              chatVisible
            ) {
              setChatCovering(true);
            }
          }}
        >
          <div className={chatCss.chatPanelHeader}>
            <span className={chatCss.chatPanelTitle}>Chat</span>
            <div style={{ display: "flex", gap: 4, alignItems: "center" }}>
              <button
                className={chatCss.chatPanelClose}
                onClick={() => {
                  setChatAsTab(true);
                  setActiveTab("__chat");
                }}
                aria-label="Pop chat into tab"
                title="Pop chat into tab"
                data-pinned="true"
              >
                <svg
                  width="14"
                  height="14"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="2"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                >
                  <polyline points="15 3 21 3 21 9" />
                  <line x1="10" y1="14" x2="21" y2="3" />
                  <path d="M21 14v5a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5" />
                </svg>
              </button>
              <button
                className={chatCss.chatPanelClose}
                onClick={handleToggleChatPin}
                aria-label={chatPinned ? "Unpin chat" : "Pin chat"}
                data-pinned={chatPinned}
              >
                <PinIcon size={14} />
              </button>
            </div>
          </div>
          <div className={chatCss.chatPanelBody}>
            <ChatView
              messages={messages}
              generation={msgState.gen}
              spinner={spinner}
              onSend={handleSend}
              inputDisabled={status !== "connected" || !sessionConnected}
              pendingChoice={pendingChoices[0] ?? null}
              onChoiceSelect={handleChoiceSelect}
              theme={resolved}
              initialInputValue={inputDraftRef.current}
              onInputValueChange={handleInputValueChange}
            />
          </div>
          <div
            className={chatCss.chatPanelResize}
            onMouseDown={onChatDragStart}
            onDoubleClick={() => setChatPanelWidth(420)}
          />
        </div>
      )}
      {hasViews &&
        !chatAsTab &&
        !chatPinned &&
        chatSpinnerPortalRef.current &&
        createPortal(
          <div
            onClick={() => setChatPinned(true)}
            style={{ cursor: "pointer" }}
          >
            {spinner ? (
              // Paused (not hidden — hiding would flash on reveal) once the
              // slid-in chat panel fully covers the top-right corner; keeps
              // animating during the slide itself while still visible.
              <Spinner state={spinner} paused={chatCovering} />
            ) : (
              <div className={css.chatIdleDot} />
            )}
          </div>,
          chatSpinnerPortalRef.current,
        )}
      {newSessionPickerOpen && (
        <MigratePicker
          remotes={remotes}
          title="New session on"
          onConfirm={handleNewSessionConfirm}
          onCancel={handleNewSessionCancel}
          send={send}
          directoryEntries={dirEntries}
          onClearEntries={() => {
            setDirEntries([]);
          }}
        />
      )}
      {migratePickerOpen && (
        <MigratePicker
          remotes={remotes}
          currentHost={currentHost}
          onConfirm={handleMigrateConfirm}
          onCancel={handleMigrateCancel}
          send={send}
          directoryEntries={dirEntries}
          onClearEntries={() => {
            setDirEntries([]);
          }}
        />
      )}
    </div>
  );
}
