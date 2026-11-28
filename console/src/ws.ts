import { config } from "./config";
import type { IngressMessage, EgressMessage } from "./types";

export type WsStatus = "connecting" | "connected" | "disconnected";

const CLOSE_SUPERSEDED = 4001;
const CLOSE_LAGGED = 1013;

export type WsCallbacks = {
  onStatus: (status: WsStatus) => void;
  onMessage: (msg: EgressMessage) => void;
  getSinceSeq: () => number;
};

export function createWsClient(callbacks: WsCallbacks) {
  let ws: WebSocket | null = null;
  let attempt = 0;
  let closed = false;
  let lastSessionKey: string | null = null;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;

  function cancelPending() {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
  }

  function connect() {
    if (closed) return;
    cancelPending();
    // Close any existing connection before opening a new one
    if (ws) {
      ws.onmessage = null;
      ws.onclose = null;
      ws.onerror = null;
      ws.close();
      ws = null;
    }
    callbacks.onStatus("connecting");
    const url = new URL(config.gatewayWsUrl);
    const sinceSeq = callbacks.getSinceSeq();
    if (sinceSeq > 0) {
      url.searchParams.set("since_seq", String(sinceSeq));
    }
    const socket = new WebSocket(url.toString());
    const connectedSinceSeq = sinceSeq;
    ws = socket;
    socket.binaryType = "arraybuffer";

    socket.onopen = () => {
      if (socket !== ws) return;
      attempt = 0;
      callbacks.onStatus("connected");
    };

    socket.onmessage = (ev: MessageEvent) => {
      if (socket !== ws || typeof ev.data !== "string") return;
      try {
        const msg = JSON.parse(ev.data as string) as EgressMessage;
        const sessionKey =
          msg.event_type === "session_init"
            ? `${msg.data.instance_id}:${msg.data.session_id}`
            : null;
        const sessionChanged =
          sessionKey !== null &&
          lastSessionKey !== null &&
          lastSessionKey !== sessionKey;
        if (sessionKey !== null) {
          lastSessionKey = sessionKey;
        }
        callbacks.onMessage(msg);
        if (sessionChanged && connectedSinceSeq > 0) {
          reconnect();
        }
      } catch {
        // ignore malformed JSON
      }
    };

    socket.onclose = (ev: CloseEvent) => {
      if (socket !== ws) return;
      ws = null;
      callbacks.onStatus("disconnected");
      if (ev.code === CLOSE_SUPERSEDED) {
        closed = true;
        cancelPending();
        return;
      }
      if (ev.code === CLOSE_LAGGED) {
        attempt = 0;
      }
      scheduleReconnect();
    };

    socket.onerror = () => {
      if (socket !== ws) return;
      socket.close();
    };
  }

  function scheduleReconnect() {
    if (closed) return;
    cancelPending();
    const delays = config.reconnectDelays;
    if (attempt >= delays.length) return;

    let delay = delays[attempt];
    if (attempt > 0) {
      delay += Math.random() * config.reconnectJitterMs;
    }
    attempt++;
    reconnectTimer = setTimeout(connect, delay);
  }

  function send(msg: IngressMessage) {
    if (ws?.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(msg));
    }
  }

  function sendBinary(data: ArrayBuffer) {
    if (ws?.readyState === WebSocket.OPEN) {
      ws.send(data);
    }
  }

  function reconnect() {
    attempt = 0;
    connect();
  }

  function close() {
    closed = true;
    cancelPending();
    if (ws) {
      ws.onmessage = null;
      ws.onclose = null;
      ws.onerror = null;
      ws.close();
      ws = null;
    }
    callbacks.onStatus("disconnected");
  }

  connect();

  return { send, sendBinary, reconnect, close };
}
