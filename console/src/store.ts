import { useSyncExternalStore } from "react";
import { config } from "./config";
import type {
  EgressMessage,
  GenerationEntry,
  IngressMessage,
  SessionInitEvent,
  TranscriptEntry,
  WsEvent,
} from "./types";
import type { WsStatus } from "./ws";

// ─── State shape ─────────────────────────────────────────────────────

export interface AppState {
  events: WsEvent[];
  transcript: TranscriptEntry[];
  wsStatus: WsStatus;
  wsOpenedAt: number | null;
  session: { identity: SessionInitEvent["data"]; active: boolean } | null;
  lastSeq: number;

  selectedEntryId: string | null;
  logsCollapsed: boolean;
  searchQuery: string;
  logSrc: string;
  logLvl: "ALL" | "INFO+" | "WARN+" | "ERROR";
  micActive: boolean;
  controlError: string | null;
}

const initial: AppState = {
  events: [],
  transcript: [],
  wsStatus: "disconnected",
  wsOpenedAt: null,
  session: null,
  lastSeq: 0,
  selectedEntryId: null,
  logsCollapsed: false,
  searchQuery: "",
  logSrc: "all",
  logLvl: "ALL",
  micActive: false,
  controlError: null,
};

// ─── External store (useSyncExternalStore pattern) ───────────────────
//
// Single mutable snapshot reference behind a getter. Listeners fire on
// every mutation. Mutations always produce a new top-level reference so
// React's referential comparison detects the change. Ring arrays are
// replaced on append (no in-place mutation) for the same reason.

let state: AppState = initial;
const transcriptIndex = new Map<string, number>();
const listeners = new Set<() => void>();

function notify() {
  for (const l of listeners) l();
}

function setState(patch: Partial<AppState>): void {
  state = { ...state, ...patch };
  notify();
}

export function getState(): AppState {
  return state;
}

export function subscribe(cb: () => void): () => void {
  listeners.add(cb);
  return () => listeners.delete(cb);
}

export function useStore<T>(selector: (s: AppState) => T): T {
  return useSyncExternalStore(subscribe, () => selector(state));
}

// ─── Actions ─────────────────────────────────────────────────────────

function pushRing<T>(items: T[], item: T): T[] {
  return items.length >= config.eventBufferCap
    ? [...items.slice(items.length - config.eventBufferCap + 1), item]
    : [...items, item];
}

function pushEvent(ev: WsEvent): void {
  setState({ events: pushRing(state.events, ev) });
}

function extractMessageSeq(msg: EgressMessage): number {
  switch (msg.event_type) {
    case "transcript_replay":
      return msg.data.up_to_seq;
    case "user_input":
    case "response_started":
    case "response_complete":
      return msg.data.seq;
    default:
      return 0;
  }
}

export const actions = {
  recordWsIn(msg: EgressMessage): { sessionChanged: boolean } {
    const event: WsEvent = { kind: "ws_in", ts: Date.now(), msg };
    if (msg.event_type === "session_init") {
      const prev = state.session?.identity;
      const sessionChanged =
        prev != null &&
        (prev.instance_id !== msg.data.instance_id ||
          prev.session_id !== msg.data.session_id);
      const baseEvents = sessionChanged ? [] : state.events;
      const baseLastSeq = sessionChanged ? 0 : state.lastSeq;
      if (sessionChanged) transcriptIndex.clear();
      setState({
        events: pushRing(baseEvents, event),
        session: { identity: msg.data, active: true },
        lastSeq: baseLastSeq,
        ...(sessionChanged ? { selectedEntryId: null, transcript: [] } : {}),
      });
      return { sessionChanged };
    }

    const nextSeq = Math.max(state.lastSeq, extractMessageSeq(msg));
    setState({
      events: pushRing(state.events, event),
      transcript: projectTranscript(state.transcript, transcriptIndex, [event]),
      lastSeq: nextSeq,
    });
    return { sessionChanged: false };
  },
  recordWsOut(msg: IngressMessage): void {
    pushEvent({ kind: "ws_out", ts: Date.now(), msg });
  },
  setWsStatus(status: WsStatus): void {
    if (status === "connected" && state.wsOpenedAt === null) {
      setState({ wsStatus: status, wsOpenedAt: Date.now() });
    } else if (status === "disconnected") {
      setState({
        wsStatus: status,
        wsOpenedAt: null,
        session: state.session ? { ...state.session, active: false } : null,
      });
    } else {
      setState({ wsStatus: status });
    }
  },
  setSelectedEntryId(key: string | null): void { setState({ selectedEntryId: key }); },
  setLogsCollapsed(v: boolean): void { setState({ logsCollapsed: v }); },
  setSearchQuery(q: string): void { setState({ searchQuery: q }); },
  setLogSrc(src: AppState["logSrc"]): void { setState({ logSrc: src }); },
  setLogLvl(lvl: AppState["logLvl"]): void { setState({ logLvl: lvl }); },
  setMicActive(v: boolean): void { setState({ micActive: v }); },
  setControlError(controlError: string | null): void { setState({ controlError }); },
};

// ─── Selectors ───────────────────────────────────────────────────────
//
// Each snapshot owns its row array. The private index is updated only by the
// store writer, so neither React nor reconnect depends on the debug ring.
export function projectTranscript(
  previous: TranscriptEntry[], index: Map<string, number>, events: WsEvent[],
): TranscriptEntry[] {
  let rows = previous;
  function put(row: TranscriptEntry) {
    if (rows === previous) rows = previous.slice();
    const key = entryKey(row);
    const position = index.get(key);
    if (position === undefined) {
      index.set(key, rows.length);
      rows.push(row);
    } else {
      rows[position] = row;
    }
  }
  function generation(id: string): GenerationEntry | undefined {
    const pos = index.get("assistant:" + id);
    const row = pos === undefined ? undefined : rows[pos];
    return row?.kind === "assistant" ? row : undefined;
  }
  for (const ev of events) {
    if (ev.kind !== "ws_in") continue;
    const m = ev.msg;
    switch (m.event_type) {
      case "transcript_replay":
        for (const item of m.data.entries) {
          if (item.kind === "user_input") {
            put({ kind: "user", seq: item.seq, input_id: item.input_id,
              ts: item.created_at_ms, channel: item.channel, text: item.text });
          } else {
            const old = generation(item.generation_id);
            put({ kind: "assistant", seq: item.seq, generation_id: item.generation_id,
              triggered_by: item.triggered_by, started_at: item.created_at_ms,
              completion: item.outcome === null ? null :
                { outcome: item.outcome, completed_at: item.completed_at_ms },
              sentences: item.content ? [{ text: item.content, ts: item.completed_at_ms ?? item.created_at_ms }]
                : item.outcome === null ? old?.sentences ?? [] : [],
              emotion: item.emotions[item.emotions.length - 1] ?? old?.emotion });
          }
        }
        break;
      case "user_input":
        if (!index.has("user:" + m.data.input_id)) put({ kind: "user", ...m.data, ts: ev.ts });
        break;
      case "response_started":
        if (!generation(m.data.generation_id)) put({ kind: "assistant", ...m.data,
          started_at: ev.ts, completion: null, sentences: [] });
        break;
      case "sentence":
      case "emotion":
      case "response_complete": {
        const row = generation(m.data.generation_id);
        if (!row) break;
        if (m.event_type === "sentence") {
          put({ ...row, sentences: [...row.sentences, { text: m.data.text, ts: ev.ts }] });
        } else if (m.event_type === "emotion") {
          put({ ...row, emotion: m.data.emotion });
        } else {
          const { content, emotions, outcome } = m.data;
          put({ ...row, completion: { outcome, completed_at: ev.ts },
            sentences: content?.trim() && content.trim() !== entryBody(row).trim()
              ? [{ text: content, ts: ev.ts }] : row.sentences,
            emotion: emotions?.[emotions.length - 1] ?? row.emotion });
        }
        break;
      }
    }
  }
  return rows;
}

export function entryKey(entry: TranscriptEntry): string {
  return entry.kind === "assistant"
    ? `assistant:${entry.generation_id}`
    : `user:${entry.input_id}`;
}

export function entryBody(entry: TranscriptEntry): string {
  return entry.kind === "assistant"
    ? entry.sentences.map((s) => s.text).join(" ")
    : entry.text;
}

export function selectReconnectSinceSeq(entries: TranscriptEntry[], lastSeq: number): number {
  let minInFlightSeq: number | null = null;
  for (const entry of entries) {
    if (entry.kind === "assistant" && entry.completion === null && entry.seq > 0) {
      minInFlightSeq =
        minInFlightSeq === null ? entry.seq : Math.min(minInFlightSeq, entry.seq);
    }
  }
  return minInFlightSeq !== null ? Math.max(0, minInFlightSeq - 1) : lastSeq;
}

export function selectStreamingGeneration(entries: TranscriptEntry[]): GenerationEntry | null {
  for (let i = entries.length - 1; i >= 0; i--) {
    const entry = entries[i];
    if (entry.kind === "assistant" && entry.completion === null) {
      return entry;
    }
  }
  return null;
}

export function generationDurationMs(entry: GenerationEntry): number | null {
  return entry.completion?.completed_at != null
    ? entry.completion.completed_at - entry.started_at
    : null;
}

export function selectWsInCount(events: WsEvent[]): number {
  return events.reduce((n, e) => n + (e.kind === "ws_in" ? 1 : 0), 0);
}

export function selectWsOutCount(events: WsEvent[]): number {
  return events.reduce((n, e) => n + (e.kind === "ws_out" ? 1 : 0), 0);
}
