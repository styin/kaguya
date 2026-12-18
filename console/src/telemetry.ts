import type { SessionInitEvent, TranscriptEntry } from "./types";

export type RuntimeEvent = {
  id: number;
  timestamp: string;
  source: string;
  kind: string;
  instance_id: string;
  session_id: string;
  input_id?: string;
  generation_id?: string;
  request_id?: string;
  task_id?: string;
  allocation_id?: string;
  fields: Record<string, unknown>;
};

export type Metrics = {
  instance_id: string;
  session_id: string;
  total_events: number;
  rag: { retrievals: number; hits: number; last_duration_ms: number | null };
  talker: { last_first_output_ms: number | null; last_first_sentence_ms: number | null };
  sandbox: { executions: number; failures: number; timeouts: number; cancellations: number; last_backend: string | null };
  process: { samples: number; last_total_cpu_percent: number; last_total_rss_bytes: number };
};

export function parseMetrics(value: Metrics): Metrics {
  const { rag, talker, sandbox, process } = value;
  if (typeof value.instance_id !== "string" || typeof value.session_id !== "string" ||
      !rag || !talker || !sandbox || !process ||
      ![value.total_events, rag.hits, rag.retrievals, sandbox.executions, sandbox.failures,
        sandbox.timeouts, sandbox.cancellations, process.samples, process.last_total_rss_bytes,
        process.last_total_cpu_percent].every(Number.isFinite) ||
      ![rag.last_duration_ms, talker.last_first_output_ms, talker.last_first_sentence_ms]
        .every(v => v === null || Number.isFinite(v)) ||
      !(sandbox.last_backend === null || typeof sandbox.last_backend === "string")) {
    throw Error("Unexpected metrics snapshot");
  }
  return value;
}

export function parseEvent(data: string): RuntimeEvent {
  const e = JSON.parse(data);
  if (!e || !Number.isSafeInteger(e.id) || e.id < 1 ||
      ![e.timestamp, e.source, e.kind, e.instance_id, e.session_id].every(v => typeof v === "string") ||
      ![e.input_id, e.generation_id, e.task_id, e.request_id, e.allocation_id]
        .every(v => v === undefined || typeof v === "string")) throw Error("Invalid telemetry envelope");
  return { ...e, fields: e.fields ?? {} };
}

export function matchesEntry(event: RuntimeEvent, entry: TranscriptEntry | null) {
  if (!entry) return true;
  if (entry.kind === "user") return event.input_id === entry.input_id;
  return event.generation_id === entry.generation_id ||
    entry.triggered_by.some(t => t.id === event.input_id || t.id === event.request_id || t.id === event.task_id);
}

// The two producers can arrive in either order. Link within this scope's
// retained diagnostic window only, never by timestamp or list position.
export function relatedEvents(events: RuntimeEvent[], entry: TranscriptEntry | null) {
  if (!entry) return events;
  const requests = new Set(events.filter(e => matchesEntry(e, entry) && e.request_id)
    .map(e => e.request_id));
  return events.filter(e => matchesEntry(e, entry) || (e.request_id && requests.has(e.request_id)));
}

export function appendEvent(events: RuntimeEvent[], next: RuntimeEvent, cap: number,
  scope?: SessionInitEvent["data"]) {
  if (scope && (next.instance_id !== scope.instance_id || next.session_id !== scope.session_id)) return events;
  if (events.length && events[events.length - 1].id >= next.id) return events;
  return [...events.slice(Math.max(0, events.length - cap + 1)), next];
}

export function metricLabels({ rag, talker, sandbox, process }: Metrics) {
  const ms = (v: number | null) => v === null ? "—" : v + " ms";
  return [
    ["RAG hit rate", rag.retrievals ? (100 * rag.hits / rag.retrievals).toFixed(1) + "% · " + rag.hits + "/" + rag.retrievals : "—"],
    ["Last retrieval", ms(rag.last_duration_ms)],
    ["First output", ms(talker.last_first_output_ms)],
    ["First sentence", ms(talker.last_first_sentence_ms)],
    ["CPU · RSS", process.samples ? process.last_total_cpu_percent.toFixed(1) + "% · " +
      (process.last_total_rss_bytes / (1024 * 1024)).toFixed(1) + " MiB" : "—"],
    ["Executions", (sandbox.last_backend ?? "—") + " · " + sandbox.executions],
    ["Failed · timeout · cancelled", [sandbox.failures, sandbox.timeouts, sandbox.cancellations].join(" · ")],
  ];
}
