import type { TranscriptEntry } from "../../types";
import { generationDurationMs } from "../../store";

/**
 * Entry detail view: full sentence list with per-sentence relative
 * timestamps, plus generation identity, outcome, triggers, and duration.
 * Tool / Reasoner sections are intentionally absent until R7.
 */
export function EntryDetail({ entry }: { entry: TranscriptEntry }) {
  if (entry.kind === "user") {
    return (
      <div className="inspector">
        <div className="inspector-card">
          <div className="entry-detail-header">
            <span className="entry-detail-id">user · {entry.channel} · {entry.input_id}</span>
            <span className="entry-detail-meta">{formatAbs(entry.ts)}</span>
          </div>
          <div className="live-body">{entry.text}</div>
        </div>
      </div>
    );
  }

  const duration = generationDurationMs(entry);
  const statusLabel = entry.completion?.outcome ?? "in flight";
  const durationLabel = duration === null ? null : `${(duration / 1000).toFixed(2)}s`;

  return (
    <div className="inspector">
      <div className="inspector-card">
        <div className="entry-detail-header">
          <span className="entry-detail-id">{entry.generation_id}</span>
          <span className="entry-detail-meta">
            {entry.completion === null
              ? "in flight"
              : durationLabel === null
                ? `${statusLabel} · —`
                : `${statusLabel} · ${durationLabel}`}
          </span>
        </div>
        {entry.triggered_by.length > 0 && (
          <>
            <div className="inspector-section-label">Triggered By</div>
            <div className="sentence-list">
              {entry.triggered_by.map((t) => (
                <div className="sentence-row" key={t.id}>
                  <span className="sentence-ts">{t.kind}</span>
                  <span className="mono">{t.id}</span>
                </div>
              ))}
            </div>
          </>
        )}
        <div className="inspector-section-label">Sentences</div>
        <div className="sentence-list">
          {entry.sentences.length === 0 ? (
            <div className="inspector-empty">no sentences yet</div>
          ) : (
            entry.sentences.map((s, i) => (
              <div className="sentence-row" key={i}>
                <span className="sentence-ts">+{((s.ts - entry.started_at) / 1000).toFixed(2)}s</span>
                <span>{s.text}</span>
              </div>
            ))
          )}
        </div>
      </div>
    </div>
  );
}

function formatAbs(ms: number): string {
  return new Date(ms).toLocaleTimeString("en-US", { hour12: false });
}
