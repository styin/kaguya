import type { TranscriptEntry } from "../../types";
import { generationDurationMs } from "../../store";

/**
 * Entry detail view: full sentence list with per-sentence relative
 * timestamps, plus generation identity and duration. Tool / Reasoner sections are intentionally absent — those
 * events aren't on the wire yet (see console/README.md → Future work).
 */
export function EntryDetail({ entry }: { entry: TranscriptEntry }) {
  if (entry.kind === "user") {
    return (
      <div className="inspector">
        <div className="inspector-card">
          <div className="entry-detail-header">
            <span className="entry-detail-id">user · {entry.source}</span>
            <span className="entry-detail-meta">{formatAbs(entry.ts)}</span>
          </div>
          <div className="live-body">{entry.text}</div>
        </div>
      </div>
    );
  }

  const duration = generationDurationMs(entry);

  return (
    <div className="inspector">
      <div className="inspector-card">
        <div className="entry-detail-header">
          <span className="entry-detail-id">{entry.generation_id}</span>
          <span className="entry-detail-meta">
            {duration === null ? "in flight" : `${(duration / 1000).toFixed(2)}s`}
          </span>
        </div>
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
