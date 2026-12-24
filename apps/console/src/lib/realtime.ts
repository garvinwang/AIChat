import { getStoredToken } from './api';

type RealtimeHandler = (payload: any) => void;

export interface RealtimeClient {
  on(event: string, handler: RealtimeHandler): () => void;
  off(event: string, handler: RealtimeHandler): void;
  joinConversation(conversationId: string): void;
  disconnect(): void;
}

function buildWsUrl(): string {
  const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
  const token = getStoredToken();
  const qs = token ? `?token=${encodeURIComponent(token)}` : '';
  return `${proto}//${window.location.host}/ws${qs}`;
}

/**
 * Minimal native WebSocket client for the admin realtime channel (`/ws`).
 * Keeps the same `on(event, handler)` / `disconnect()` ergonomics as the old
 * socket.io-client usage, with auto-reconnect and a lightweight heartbeat.
 */
export function createRealtimeClient(): RealtimeClient {
  let ws: WebSocket | null = null;
  let stopped = false;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  let pingTimer: ReturnType<typeof setInterval> | null = null;
  let retryDelay = 1000;
  const listeners = new Map<string, Set<RealtimeHandler>>();
  const pendingJoins = new Set<string>();

  const emit = (event: string, payload: any) => {
    const set = listeners.get(event);
    if (!set) return;
    for (const handler of Array.from(set)) {
      try {
        handler(payload);
      } catch (err) {
        console.error('[realtime] listener error', err);
      }
    }
  };

  const send = (data: unknown): boolean => {
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    try {
      ws.send(JSON.stringify(data));
      return true;
    } catch {
      return false;
    }
  };

  const clearPing = () => {
    if (pingTimer) {
      clearInterval(pingTimer);
      pingTimer = null;
    }
  };

  const scheduleReconnect = () => {
    if (stopped || retryTimer) return;
    retryTimer = setTimeout(() => {
      retryTimer = null;
      connect();
    }, retryDelay);
    retryDelay = Math.min(retryDelay * 2, 10000);
  };

  const connect = () => {
    if (stopped) return;
    let socket: WebSocket;
    try {
      socket = new WebSocket(buildWsUrl());
    } catch {
      scheduleReconnect();
      return;
    }
    ws = socket;
    socket.onopen = () => {
      retryDelay = 1000;
      for (const conversationId of pendingJoins) {
        send({ event: 'conversation:join', conversationId });
      }
      if (!pingTimer) {
        pingTimer = setInterval(() => send({ event: 'ping' }), 25000);
      }
    };
    socket.onmessage = (ev) => {
      try {
        const msg = JSON.parse(String(ev.data));
        if (msg && typeof msg.event === 'string') {
          emit(msg.event, msg.payload);
        }
      } catch {
        // ignore malformed frames
      }
    };
    socket.onerror = () => {
      try {
        socket.close();
      } catch {
        // ignore
      }
    };
    socket.onclose = () => {
      if (ws === socket) ws = null;
      clearPing();
      if (!stopped) scheduleReconnect();
    };
  };

  connect();

  return {
    on(event, handler) {
      let set = listeners.get(event);
      if (!set) {
        set = new Set();
        listeners.set(event, set);
      }
      set.add(handler);
      return () => {
        set?.delete(handler);
      };
    },
    off(event, handler) {
      listeners.get(event)?.delete(handler);
    },
    joinConversation(conversationId) {
      if (!conversationId) return;
      pendingJoins.add(conversationId);
      send({ event: 'conversation:join', conversationId });
    },
    disconnect() {
      stopped = true;
      pendingJoins.clear();
      if (retryTimer) {
        clearTimeout(retryTimer);
        retryTimer = null;
      }
      clearPing();
      listeners.clear();
      const socket = ws;
      ws = null;
      if (socket) {
        try {
          socket.close();
        } catch {
          // ignore
        }
      }
    },
  };
}
