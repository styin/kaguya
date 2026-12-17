import { useEffect, useState } from "react";
import { config } from "../../config";
import { useStore } from "../../store";
import { appendEvent, relatedEvents, metricLabels, parseEvent, parseMetrics } from "../../telemetry";
import type { Metrics, RuntimeEvent } from "../../telemetry";
import type { TranscriptEntry } from "../../types";

export function RuntimeMonitor({ selected }: { selected: TranscriptEntry | null }) {
  const scope = useStore(s => s.session?.identity);
  const [events, setEvents] = useState<RuntimeEvent[]>([]);
  const [status, setStatus] = useState("Connecting");
  const [gap, setGap] = useState(false);
  const [snapshot, setSnapshot] = useState<Metrics | null>(null);
  const [stale, setStale] = useState(false);
  const [query, setQuery] = useState("");
  const instanceId = scope?.instance_id;
  const sessionId = scope?.session_id;

  useEffect(() => {
    const expected = instanceId && sessionId ? { instance_id: instanceId, session_id: sessionId } : undefined;
    setEvents([]);
    setSnapshot(null);
    setQuery("");
    setStatus("Connecting");
    const stream = new EventSource("/api/telemetry/stream");
    stream.onopen = () => setStatus("Live");
    stream.onerror = () => setStatus("Reconnecting");
    stream.addEventListener("reset", () => {
      setGap(false);
      setEvents([]);
    });
    stream.addEventListener("gap", () => setGap(true));
    stream.onmessage = message => {
      try {
        const event = parseEvent(message.data);
        setEvents(prev => appendEvent(prev, event, config.telemetryBufferCap, expected));
      } catch { setGap(true); }
    };
    const lifetime = new AbortController();
    let timer: number;
    async function refresh() {
      try {
        const response = await fetch("/api/metrics/snapshot", {
          signal: AbortSignal.any([lifetime.signal, AbortSignal.timeout(config.metricsPollMs)]),
          cache: "no-store",
        });
        if (!response.ok) throw Error("Unavailable");
        const data = parseMetrics(await response.json());
        if (expected && (data.instance_id !== expected.instance_id || data.session_id !== expected.session_id)) {
          if (!lifetime.signal.aborted) setSnapshot(null);
          throw Error("Supervisor scope mismatch");
        }
        if (!lifetime.signal.aborted) {
          setSnapshot(data);
          setStale(false);
        }
      } catch {
        if (!lifetime.signal.aborted) setStale(true);
      }
      if (!lifetime.signal.aborted) timer = window.setTimeout(refresh, config.metricsPollMs);
    }
    void refresh();
    return () => {
      stream.close();
      lifetime.abort();
      clearTimeout(timer);
    };
  }, [instanceId, sessionId]);

  const filter = query.trim().toLowerCase();
  const visible = relatedEvents(events, selected).filter(e =>
    [e.source, e.kind, e.input_id, e.generation_id, e.task_id, e.request_id, e.allocation_id]
      .some(v => v?.toLowerCase().includes(filter))).reverse();
  return <section className="inspector runtime-monitor" aria-label="Supervisor runtime">
    <div className="inspector-card">
      <div className="runtime-heading">
        <strong>Runtime</strong>
        <span className={"live-pin " + (status === "Live" ? "streaming" : "latest")}>{status}</span>
      </div>
      <div className="inspector-section-label">Supervisor · since startup</div>
      {stale && <div role="status">Metrics unavailable{snapshot ? " · showing last snapshot" : ""}</div>}
      {snapshot ? <dl>{metricLabels(snapshot).map(([name, value]) =>
        <div key={name}><dt>{name}</dt><dd>{value}</dd></div>)}</dl>
        : !stale && <div className="inspector-empty">Waiting for metrics…</div>}
    </div>
    <div className="inspector-card">
      <div className="runtime-heading">
        <strong>{selected ? "Related events" : "Recent events"}</strong>
        <span>{visible.length}</span>
      </div>
      <input type="search" placeholder="Source, event or ID" aria-label="Filter telemetry"
        value={query} onChange={e => setQuery(e.target.value)} />
      {gap && <div role="status">Some events could not be replayed.</div>}
      {!visible.length && <div className="inspector-empty">No matching events in recent history</div>}
      {visible.map(event => <RuntimeRow key={event.id} event={event} />)}
    </div>
  </section>;
}

function RuntimeRow({ event: e }: { event: RuntimeEvent }) {
  const ids = ["instance_id", "session_id", "input_id", "generation_id", "task_id", "request_id", "allocation_id"] as const;
  // Do not render arbitrary payloads, tool inputs, handles or error text.
  const fields = ["duration_ms", "fused_hits", "top_score", "backend", "exit_code", "timed_out",
    "cancelled", "truncated", "registered", "cpu_percent", "rss_bytes", "process"];
  return <details>
    <summary>{e.kind}<small>{e.source} · <time dateTime={e.timestamp}>{new Date(e.timestamp).toLocaleTimeString()}</time></small></summary>
    <div>{e.timestamp}</div>
    {ids.map(k => e[k] && <div key={k}>{k}: {e[k]}</div>)}
    {fields.map(k => ["number", "boolean", "string"].includes(typeof e.fields[k]) &&
      <div key={k}>{k}: {String(e.fields[k])}</div>)}
  </details>;
}
