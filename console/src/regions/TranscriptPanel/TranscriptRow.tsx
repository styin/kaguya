import { useEffect, useState } from "react";
import type { GenerationEntry, TranscriptEntry } from "../../types";
import { generationDurationMs } from "../../store";

export function entryKey(entry: TranscriptEntry): string {
  return entry.kind === "assistant"
    ? `assistant:${entry.generation_id}`
    : `user:${entry.input_id}`;
}

export function entryBody(entry: TranscriptEntry): string {
  return entry.kind === "assistant" ? entry.sentences.map((s) => s.text).join(" ") : entry.text;
}

export function TranscriptRow({
  entry,
  selectedKey,
  onSelect,
}: {
  entry: TranscriptEntry;
  selectedKey: string | null;
  onSelect: (key: string | null) => void;
}) {
  const k = entryKey(entry);
  const selected = selectedKey === k;
  const dimmed = selectedKey !== null && !selected;
  const isUser = entry.kind === "user";
  const streaming =
    entry.kind === "assistant" && entry.complete_at === null && entry.outcome === null;
  const interrupted = entry.kind === "assistant" && entry.interrupted;
  const ts = isUser ? entry.ts : entry.started_at;

  const cls =
    "entry-row" +
    (isUser ? " user" : "") +
    (selected ? " selected" : "") +
    (streaming ? " live" : "") +
    (dimmed ? " dim" : "");

  return (
    <div className={cls} onClick={() => onSelect(selected ? null : k)}>
      <div className="stripes">
        {streaming ? (
          <span className="stripe live" />
        ) : interrupted ? (
          <span className="stripe interrupted" />
        ) : (
          <span className="stripe quiet" />
        )}
      </div>
      <div className="entry-time">
        <div className="abs">{formatAbs(ts)}</div>
        <div className="rel"><RelativeTime ts={ts} /></div>
      </div>
      <div className="entry-body">
        <div className="entry-who">
          <span className="who-name">{isUser ? "User" : "Kaguya"}</span>
          {!isUser && (
            <span className="entry-id mono">{entry.generation_id.slice(0, 8)}</span>
          )}
          <span className="entry-tags">
            {streaming && <span className="tag live">live</span>}
            {interrupted && <span className="tag interrupted">interrupted</span>}
            {!isUser && entry.outcome === "abandoned" && (
              <span className="tag interrupted">abandoned</span>
            )}
            {!isUser && entry.outcome === "failed" && (
              <span className="tag interrupted">failed</span>
            )}
          </span>
        </div>
        <div className={"entry-text" + (isUser ? " user" : "") + (streaming ? " streaming" : "")}>
          {entryBody(entry) || (streaming ? "…" : "")}
          {streaming && <span className="ellipsis-fade">…</span>}
        </div>
        {!isUser && (
          <AssistantMeta
            entry={entry}
          />
        )}
        {isUser && (
          <div className="entry-meta-mini"><span>{entry.text.length} chars · {entry.channel}</span></div>
        )}
      </div>
    </div>
  );
}

function AssistantMeta({
  entry,
}: {
  entry: GenerationEntry;
}) {
  const dur = generationDurationMs(entry);
  const triggerSummary = entry.triggered_by.map((t) => t.kind).join(", ");
  return (
    <div className="entry-meta-mini">
      <span>dur <b>{dur === null ? "—" : `${(dur / 1000).toFixed(2)}s`}</b></span>
      <span>sent <b>{entry.sentences.length}{entry.complete_at === null ? "…" : ""}</b></span>
      {entry.emotion && <span>emo <b>{entry.emotion}</b></span>}
      {triggerSummary && <span>trig <b>{triggerSummary}</b></span>}
    </div>
  );
}

/** Self-ticking relative-time label (e.g. "2m 14s ago"). */
function RelativeTime({ ts }: { ts: number }) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, []);
  const secs = Math.floor((now - ts) / 1000);
  if (secs < 60) return <>−{secs}s</>;
  return <>−{Math.floor(secs / 60)}m {secs % 60}s</>;
}

function formatAbs(ms: number): string {
  const d = new Date(ms);
  const h = String(d.getHours()).padStart(2, "0");
  const m = String(d.getMinutes()).padStart(2, "0");
  const s = String(d.getSeconds()).padStart(2, "0");
  return `${h}:${m}:${s}`;
}
