import { useSyncExternalStore } from "react";
import { config } from "./config";
import type {
  EgressMessage,
  GenerationCompletion,
  GenerationEntry,
  IngressMessage,
  InputEntry,
  SessionInitEvent,
  TranscriptEntry,
  WsEvent,
} from "./types";
import type { WsStatus } from "./ws";

// ─── State shape ─────────────────────────────────────────────────────

export interface AppState {
  events: WsEvent[];
  wsStatus: WsStatus;
  wsOpenedAt: number | null;
  session: { identity: SessionInitEvent["data"]; active: boolean } | null;
  lastSeq: number;

  selectedEntryId: string | null;
  logsCollapsed: boolean;
  searchQuery: string;
  logSrc: "all" | "gateway" | "talker" | "llm_server";
  logLvl: "ALL" | "INFO+" | "WARN+" | "ERROR";
  micActive: boolean;
}

const initial: AppState = {
  events: [],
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
};

// ─── External store (useSyncExternalStore pattern) ───────────────────
//
// Single mutable snapshot reference behind a getter. Listeners fire on
// every mutation. Mutations always produce a new top-level reference so
// React's referential comparison detects the change. Ring arrays are
// replaced on append (no in-place mutation) for the same reason.

let state: AppState = initial;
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
      setState({
        events: pushRing(baseEvents, event),
        session: { identity: msg.data, active: true },
        lastSeq: baseLastSeq,
        ...(sessionChanged ? { selectedEntryId: null } : {}),
      });
      return { sessionChanged };
    }

    const nextSeq = Math.max(state.lastSeq, extractMessageSeq(msg));
    setState({
      events: pushRing(state.events, event),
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
};

// ─── Selectors ───────────────────────────────────────────────────────
//
// Pure functions over `events`. Memoize at the call site when needed
// (useMemo with `events` as the dep, since the array reference is
// stable across renders that don't append).

export function selectTranscript(events: WsEvent[]): TranscriptEntry[] {
  const entries: TranscriptEntry[] = [];
  const assistantById = new Map<string, GenerationEntry>();
  const userById = new Map<string, InputEntry>();

  for (const ev of events) {
    if (ev.kind !== "ws_in") continue;
    const m = ev.msg;
    switch (m.event_type) {
      case "transcript_replay": {
        for (const item of m.data.entries) {
          if (item.kind === "user_input") {
            if (!userById.has(item.input_id)) {
              const entry: InputEntry = {
                kind: "user",
                input_id: item.input_id,
                seq: item.seq,
                ts: item.created_at_ms,
                text: item.text,
                channel: item.channel,
              };
              userById.set(item.input_id, entry);
              entries.push(entry);
            }
          } else {
            const completion: GenerationCompletion | null =
              item.outcome !== null
                ? { outcome: item.outcome, completed_at: item.completed_at_ms }
                : null;
            const sentences = item.content
              ? [{ text: item.content, ts: item.completed_at_ms ?? item.created_at_ms }]
              : [];
            const emotion =
              item.emotions.length > 0
                ? item.emotions[item.emotions.length - 1]
                : undefined;

            const existing = assistantById.get(item.generation_id);
            if (existing) {
              existing.seq = item.seq;
              existing.triggered_by = item.triggered_by;
              existing.started_at = item.created_at_ms;
              existing.completion = completion;
              if (sentences.length > 0) {
                existing.sentences = sentences;
              }
              if (emotion !== undefined) {
                existing.emotion = emotion;
              }
            } else {
              const entry: GenerationEntry = {
                kind: "assistant",
                seq: item.seq,
                generation_id: item.generation_id,
                triggered_by: item.triggered_by,
                started_at: item.created_at_ms,
                completion,
                sentences,
                ...(emotion !== undefined ? { emotion } : {}),
              };
              assistantById.set(item.generation_id, entry);
              entries.push(entry);
            }
          }
        }
        break;
      }
      case "response_started": {
        const existing = assistantById.get(m.data.generation_id);
        if (existing) {
          existing.seq = m.data.seq;
          existing.triggered_by = m.data.triggered_by;
        } else {
          const entry: GenerationEntry = {
            kind: "assistant",
            seq: m.data.seq,
            generation_id: m.data.generation_id,
            triggered_by: m.data.triggered_by,
            started_at: ev.ts,
            completion: null,
            sentences: [],
          };
          assistantById.set(m.data.generation_id, entry);
          entries.push(entry);
        }
        break;
      }
      case "sentence": {
        // Preserve the validated output-envelope generation, including delayed output.
        const open = assistantById.get(m.data.generation_id);
        if (open) open.sentences.push({ text: m.data.text, ts: ev.ts });
        break;
      }
      case "emotion": {
        const open = assistantById.get(m.data.generation_id);
        if (open) open.emotion = m.data.emotion;
        break;
      }
      case "response_complete": {
        const entry = assistantById.get(m.data.generation_id);
        if (entry) {
          entry.completion = {
            outcome: m.data.interrupted ? "interrupted" : "completed",
            completed_at: ev.ts,
          };
          if (typeof m.data.content === "string" && m.data.content.trim().length > 0) {
            const currentText = entry.sentences.map((s) => s.text).join(" ").trim();
            if (currentText !== m.data.content.trim()) {
              entry.sentences = [{ text: m.data.content, ts: ev.ts }];
            }
          }
          if (Array.isArray(m.data.emotions) && m.data.emotions.length > 0) {
            entry.emotion = m.data.emotions[m.data.emotions.length - 1];
          }
        }
        break;
      }
      case "user_input": {
        if (!userById.has(m.data.input_id)) {
          const entry: InputEntry = {
            kind: "user",
            input_id: m.data.input_id,
            seq: m.data.seq,
            ts: ev.ts,
            text: m.data.text,
            channel: m.data.channel,
          };
          userById.set(m.data.input_id, entry);
          entries.push(entry);
        }
        break;
      }
    }
  }

  return entries;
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

export function selectReconnectSinceSeq(events: WsEvent[], lastSeq: number): number {
  const entries = selectTranscript(events);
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
