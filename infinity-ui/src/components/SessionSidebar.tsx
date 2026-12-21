import { useCallback, useRef, useState, useEffect, memo, useMemo } from "react";
import {
  formatElapsedSince,
  remoteStatusError,
  remoteStatusKind,
  type SessionInfo,
  type SubthreadInfo,
  type RemoteInfo,
  type ConnectionStatus,
} from "../types";
import css from "./SessionSidebar.module.css";
import {
  PinIcon,
  CopyIcon,
  CheckIcon,
  ChevronRightIcon,
  ChevronDownIcon,
} from "./icons";

function CopyThreadId({ id }: { id: string }) {
  const bare = id.includes("/") ? id.split("/").pop()! : id;
  const short = bare.slice(0, 8);
  const [copied, setCopied] = useState(false);
  const copy = (e: React.MouseEvent) => {
    e.stopPropagation();
    navigator.clipboard.writeText(bare);
    setCopied(true);
    setTimeout(() => setCopied(false), 1200);
  };
  return (
    <span className={css.threadId}>
      <code className={css.threadIdText}>{short}</code>
      <button
        className={css.threadIdCopy}
        onClick={copy}
        aria-label="Copy thread ID"
      >
        {copied ? <CheckIcon size={11} /> : <CopyIcon size={11} />}
      </button>
    </span>
  );
}

interface Props {
  sessions: Record<string, SessionInfo>;
  activeSessionId: string | null;
  activeThreadId: string | null;
  pinned: boolean;
  visible: boolean;
  remotes: RemoteInfo[];
  localStatus: ConnectionStatus;
  onSelect: (sessionId: string, threadId: string | null) => void;
  onNew: () => void;
  onTogglePin: () => void;
  onWidthChange: (width: number) => void;
  onDragStateChange: (dragging: boolean) => void;
  /** When true, uses relative positioning and skips document-level side effects. */
  embedded?: boolean;
}

function ThreadTree({
  threads,
  parentId,
  sessionId,
  activeThreadId,
  onSelect,
  depth,
}: {
  threads: SubthreadInfo[];
  parentId: string;
  sessionId: string;
  activeThreadId: string | null;
  onSelect: (sessionId: string, threadId: string | null) => void;
  depth: number;
}) {
  const children = threads.filter((t) => t.parent_thread_id === parentId);
  if (children.length === 0) return null;
  return (
    <div
      className={css.threadList}
      style={{ paddingLeft: depth > 0 ? 12 : 16 }}
    >
      {children.map((t) => (
        <div key={t.thread_id}>
          <button
            className={`${css.threadItem} ${activeThreadId === t.thread_id ? css.active : ""}`}
            onClick={(e) => {
              e.stopPropagation();
              onSelect(sessionId, t.thread_id);
            }}
          >
            <span className={css.threadLine} />
            <span className={css.threadTitle}>
              {t.title || t.thread_id.slice(0, 8)}
            </span>
          </button>
          <ThreadTree
            threads={threads}
            parentId={t.thread_id}
            sessionId={sessionId}
            activeThreadId={activeThreadId}
            onSelect={onSelect}
            depth={depth + 1}
          />
        </div>
      ))}
    </div>
  );
}

const SessionItem = memo(function SessionItem({
  id,
  info,
  activeSessionId,
  activeThreadId,
  onSelect,
  dimmed,
}: {
  id: string;
  info: SessionInfo;
  activeSessionId: string | null;
  activeThreadId: string | null;
  onSelect: (sessionId: string, threadId: string | null) => void;
  dimmed?: boolean;
}) {
  return (
    <div style={dimmed ? DIMMED_STYLE : undefined}>
      <div
        role="button"
        tabIndex={0}
        className={`${css.item} ${id === activeSessionId && !activeThreadId ? css.active : ""}`}
        onClick={() => onSelect(id, null)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            onSelect(id, null);
          }
        }}
      >
        <span className={css.itemTitle}>
          <span className={css.itemTitleText}>
            {info.title ||
              (id.includes("/")
                ? id.split("/").pop()!.slice(0, 8)
                : id.slice(0, 8))}
          </span>
          {info.remote && <span className={css.remotePill}>{info.remote}</span>}
        </span>
        <span className={css.itemMeta}>
          <span className={css.statusDot} data-status={info.status} />
          {info.total_tokens_used.toLocaleString()} tokens
          <CopyThreadId id={id} />
        </span>
      </div>
      {info.threads && info.threads.length > 0 && (
        <ThreadTree
          threads={info.threads}
          parentId={id}
          sessionId={id}
          activeThreadId={activeThreadId}
          onSelect={onSelect}
          depth={0}
        />
      )}
    </div>
  );
});

const MIN_WIDTH = 200;
const MAX_WIDTH = 480;
const DEFAULT_WIDTH = 272;
const DIMMED_STYLE: React.CSSProperties = { opacity: 0.5 };

export const SessionSidebar = memo(function SessionSidebar({
  sessions,
  activeSessionId,
  activeThreadId,
  pinned,
  visible,
  remotes,
  localStatus,
  onSelect,
  onNew,
  onTogglePin,
  onWidthChange,
  onDragStateChange,
  embedded,
}: Props) {
  const [width, setWidth] = useState(DEFAULT_WIDTH);
  const dragging = useRef(false);

  // Publish sidebar offset as CSS variable on :root
  useEffect(() => {
    if (embedded) return;
    const offset = pinned ? width + 12 : 0;
    document.documentElement.style.setProperty(
      "--sidebar-offset",
      `${offset}px`,
    );
    onWidthChange(width);
  }, [pinned, width, onWidthChange, embedded]);

  const onDragStart = useCallback(
    (e: React.MouseEvent) => {
      e.preventDefault();
      dragging.current = true;
      onDragStateChange(true);
      const onMove = (ev: MouseEvent) => {
        if (!dragging.current) return;
        // 12px left margin, so sidebar left edge is at 12
        const newW = Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, ev.clientX - 12));
        setWidth(newW);
      };
      const onUp = () => {
        dragging.current = false;
        onDragStateChange(false);
        window.removeEventListener("mousemove", onMove);
        window.removeEventListener("mouseup", onUp);
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
    },
    [onDragStateChange],
  );

  const onDragDoubleClick = useCallback(() => {
    setWidth(DEFAULT_WIDTH);
  }, []);

  const sorted = useMemo(
    () =>
      Object.entries(sessions)
        .filter(([, info]) => info.status !== "Archived")
        .sort(([, a], [, b]) => b.last_updated.localeCompare(a.last_updated)),
    [sessions],
  );

  const archived = useMemo(
    () =>
      Object.entries(sessions)
        .filter(([, info]) => info.status === "Archived")
        .sort(([, a], [, b]) => b.last_updated.localeCompare(a.last_updated)),
    [sessions],
  );

  const [showArchived, setShowArchived] = useState(false);

  // Tick once a second while any remote is not connected, so the banner's
  // "time in this state" stays current.
  const anyRemoteDown = remotes.some(
    (r) => remoteStatusKind(r.status) !== "connected",
  );
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!anyRemoteDown) return;
    setNow(Date.now());
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [anyRemoteDown]);

  const disconnectedRemotes = useMemo(
    () =>
      new Set(
        remotes
          .filter((r) => remoteStatusKind(r.status) !== "connected")
          .map((r) => r.name),
      ),
    [remotes],
  );

  const sessionList = useMemo(
    () => (
      <div className={css.list}>
        {sorted.map(([id, info]) => (
          <SessionItem
            key={id}
            id={id}
            info={info}
            activeSessionId={activeSessionId}
            activeThreadId={activeThreadId}
            onSelect={onSelect}
            dimmed={!!(info.remote && disconnectedRemotes.has(info.remote))}
          />
        ))}
        {sorted.length === 0 && archived.length === 0 && (
          <div className={css.empty}>No sessions yet</div>
        )}
        {archived.length > 0 && (
          <>
            <button
              className={css.archivedToggle}
              onClick={() => setShowArchived((p) => !p)}
            >
              {showArchived ? (
                <ChevronDownIcon size={12} />
              ) : (
                <ChevronRightIcon size={12} />
              )}
              Archived ({archived.length})
            </button>
            {showArchived &&
              archived.map(([id, info]) => (
                <SessionItem
                  key={id}
                  id={id}
                  info={info}
                  activeSessionId={activeSessionId}
                  activeThreadId={activeThreadId}
                  onSelect={onSelect}
                  dimmed
                />
              ))}
          </>
        )}
      </div>
    ),
    [
      sorted,
      archived,
      showArchived,
      activeSessionId,
      activeThreadId,
      disconnectedRemotes,
      onSelect,
    ],
  );

  return (
    <aside
      className={`${css.sidebar} ${!visible && !pinned ? css.hidden : ""}`}
      data-floating={!pinned && visible ? "" : undefined}
      style={{ width }}
    >
      <div className={css.header}>
        <span className={css.title}>Sessions</span>
        <div className={css.headerActions}>
          <button className={css.newBtn} onClick={onNew}>
            + New
          </button>
          <button
            className={css.collapseBtn}
            onClick={onTogglePin}
            aria-label={pinned ? "Unpin sidebar" : "Pin sidebar"}
            data-pinned={pinned}
          >
            <PinIcon size={14} />
          </button>
        </div>
      </div>
      {localStatus !== "connected" && (
        <div className={css.remoteBanner}>
          <div
            className={css.remoteBannerItem}
            data-status={
              localStatus === "connecting" ? "connecting" : "disconnected"
            }
          >
            <span
              className={css.remoteBannerDot}
              data-status={
                localStatus === "connecting" ? "connecting" : "disconnected"
              }
            />
            local: {localStatus}
          </div>
        </div>
      )}
      {anyRemoteDown && (
        <div className={css.remoteBanner}>
          {remotes
            .filter((r) => remoteStatusKind(r.status) !== "connected")
            .map((r) => {
              const kind = remoteStatusKind(r.status);
              const elapsed = formatElapsedSince(r.status_since, now);
              const error = remoteStatusError(r.status);
              return (
                <div
                  key={r.name}
                  className={css.remoteItem}
                  data-status={kind}
                  data-testid="remote-status"
                >
                  <div className={css.remoteItemHeader}>
                    <span className={css.remoteBannerDot} data-status={kind} />
                    <span className={css.remoteItemName}>{r.name}</span>
                    <span className={css.remoteItemState}>{kind}</span>
                    {elapsed !== null && (
                      <span
                        className={css.remoteItemElapsed}
                        data-testid="remote-status-elapsed"
                        title={
                          r.status_since !== undefined
                            ? `since ${new Date(r.status_since).toLocaleString()}`
                            : undefined
                        }
                      >
                        {elapsed}
                      </span>
                    )}
                  </div>
                  {error !== null && (
                    <div
                      className={css.remoteItemError}
                      data-testid="remote-status-error"
                    >
                      {error}
                    </div>
                  )}
                </div>
              );
            })}
        </div>
      )}
      {sessionList}
      {!embedded && (
        <div
          className={css.resizeHandle}
          onMouseDown={onDragStart}
          onDoubleClick={onDragDoubleClick}
        />
      )}
    </aside>
  );
});
