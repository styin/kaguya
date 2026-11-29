import { useEffect, useState } from "react";
import { entryKey } from "../../store";
import type { TranscriptEntry } from "../../types";

// Visible window width in ms (right edge = NOW, left edge = NOW - WINDOW).
// Blocks beyond the left edge scroll off and are dropped.
const WINDOW_MS = 60_000;

const LANES = [
  { id: "user",     label: "User" },
  { id: "talker",   label: "Talker" },
] as const;

/**
 * Timeline strip — User and Talker activity atop the transcript panel.
 * Axis row labels NOW on the right, dropping back by quarters of the
 * visible window. Both lanes derive from the event log.
 */
export function TimelineStrip({
  entries,
  onSelect,
  selectedKey,
}: {
  entries: TranscriptEntry[];
  onSelect: (key: string | null) => void;
  selectedKey: string | null;
}) {
  const now = useNow();
  const totalSec = WINDOW_MS / 1000;

  return (
    <div className="net-tl">
      <div className="net-axis-row">
        <span className="lane-gutter" />
        <div className="net-axis">
          <span>−{totalSec.toFixed(0)}s</span>
          <span>−{(totalSec * 0.66).toFixed(0)}s</span>
          <span>−{(totalSec * 0.33).toFixed(0)}s</span>
          <span>now</span>
        </div>
      </div>
      <div className="net-lanes">
        {LANES.map((L) => (
          <div key={L.id} className="net-lane">
            <span className="lane-gutter">{L.label}</span>
            <div className="net-track">
              {L.id === "user" &&
                entries
                  .filter((e) => e.kind === "user")
                  .map((e) => {
                    if (e.kind !== "user") return null;
                    const key = entryKey(e);
                    return (
                      <Block
                        key={e.input_id}
                        kind="user"
                        startMs={e.ts}
                        endMs={e.ts + 600}
                        now={now}
                        selected={selectedKey === key}
                        onClick={() => onSelect(key)}
                      />
                    );
                  })}
              {L.id === "talker" &&
                entries
                  .filter((e) => e.kind === "assistant")
                  .map((e) => {
                    if (e.kind !== "assistant") return null;
                    const key = entryKey(e);
                    const outcome = e.completion?.outcome ?? null;
                    const blockKind =
                      outcome === null
                        ? "talker live"
                        : outcome === "completed"
                          ? "talker"
                          : "interrupted";
                    const endMs =
                      e.completion === null
                        ? now
                        : e.completion.completed_at ?? e.started_at;
                    return (
                      <Block
                        key={e.generation_id}
                        kind={blockKind}
                        startMs={e.started_at}
                        endMs={endMs}
                        now={now}
                        selected={selectedKey === key}
                        label={e.generation_id.slice(0, 8)}
                        onClick={() => onSelect(key)}
                      />
                    );
                  })}
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

function Block({
  kind,
  startMs,
  endMs,
  now,
  selected,
  label,
  onClick,
}: {
  kind: string;
  startMs: number;
  endMs: number;
  now: number;
  selected: boolean;
  label?: string;
  onClick: () => void;
}) {
  const rightPct = ((now - endMs) / WINDOW_MS) * 100;
  const widthPct = Math.max(0.6, ((endMs - startMs) / WINDOW_MS) * 100);
  if (rightPct >= 100) return null;
  const leftPct = Math.max(0, 100 - rightPct - widthPct);
  return (
    <div
      className={"net-block " + kind + (selected ? " selected" : "")}
      style={{ left: `${leftPct}%`, width: `${Math.min(widthPct, 100 - leftPct)}%` }}
      onClick={(e) => { e.stopPropagation(); onClick(); }}
      title={label ?? kind}
    >
      {widthPct > 10 && label ? <span className="bl">{label}</span> : null}
    </div>
  );
}

function useNow(): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, []);
  return now;
}
