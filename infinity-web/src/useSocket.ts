import { useEffect, useRef, useCallback, useState } from "react";
import type {
  ClientMessage,
  DaemonMessage,
  ConnectionStatus,
} from "infinity-ui";
import {
  msgTag,
  parseDaemonMessage,
  serializeClientMessage,
} from "infinity-ui";

/** First backoff after an established connection is closed again. */
const MIN_BACKOFF_MS = 250;
const MAX_BACKOFF_MS = 5000;

interface UseSocketOptions {
  url: string;
  onMessage: (msg: DaemonMessage) => void;
}

export function useSocket({ url, onMessage }: UseSocketOptions) {
  const wsRef = useRef<WebSocket | null>(null);
  const onMessageRef = useRef(onMessage);
  onMessageRef.current = onMessage;
  const [status, setStatus] = useState<ConnectionStatus>("connecting");

  useEffect(() => {
    let cancelled = false;
    let reconnectTimer: ReturnType<typeof setTimeout>;
    // Established connections closed since the last `Connected`; paces
    // reconnects when the daemon keeps dropping us (e.g. a remote session
    // whose channel closes right after Connect).
    let closesWithoutConnected = 0;

    function connect() {
      if (cancelled) return;
      setStatus("connecting");
      const ws = new WebSocket(url);
      wsRef.current = ws;
      let opened = false;

      ws.onopen = () => {
        if (cancelled) {
          ws.close();
          return;
        }
        opened = true;
        setStatus("connected");
      };

      ws.onmessage = (ev) => {
        try {
          const msg = parseDaemonMessage(ev.data as string);
          if (msgTag(msg) === "Connected") closesWithoutConnected = 0;
          onMessageRef.current(msg);
        } catch {
          // ignore malformed messages
        }
      };

      ws.onclose = () => {
        if (cancelled) return;
        setStatus("disconnected");
        // An established connection was closed (e.g. the daemon dropped us
        // after losing a remote session): reconnect right away, backing off
        // if it keeps happening without the session connecting. If the
        // connection attempt itself failed, the daemon is unreachable, so wait
        // before retrying rather than spinning.
        let delay = 2000;
        if (opened) {
          delay =
            closesWithoutConnected === 0
              ? 0
              : Math.min(
                  MIN_BACKOFF_MS * 2 ** (closesWithoutConnected - 1),
                  MAX_BACKOFF_MS,
                );
          closesWithoutConnected++;
        }
        reconnectTimer = setTimeout(connect, delay);
      };

      ws.onerror = () => ws.close();
    }

    connect();

    return () => {
      cancelled = true;
      clearTimeout(reconnectTimer);
      wsRef.current?.close();
    };
  }, [url]);

  const send = useCallback((msg: ClientMessage) => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(serializeClientMessage(msg));
    }
  }, []);

  return { send, status };
}
