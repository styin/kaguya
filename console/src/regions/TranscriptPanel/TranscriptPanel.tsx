import { useMemo } from "react";
import {
  actions,
  entryBody,
  entryKey,
  selectTranscript,
  useStore,
} from "../../store";
import { TimelineStrip } from "./TimelineStrip";
import { TranscriptRow } from "./TranscriptRow";
import "./transcriptpanel.css";

export function TranscriptPanel() {
  const events = useStore((s) => s.events);
  const selectedEntryId = useStore((s) => s.selectedEntryId);
  const searchQuery = useStore((s) => s.searchQuery);

  const entries = useMemo(() => selectTranscript(events), [events]);

  const filtered = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return entries;
    return entries.filter((e) => entryBody(e).toLowerCase().includes(q));
  }, [entries, searchQuery]);

  const reversed = useMemo(() => filtered.slice().reverse(), [filtered]);

  const counts = useMemo(() => {
    let user = 0;
    let assistant = 0;
    for (const e of entries) (e.kind === "user" ? user++ : assistant++);
    return { user, assistant, total: entries.length };
  }, [entries]);

  return (
    <section className="transcriptpanel">
      <div className="timeline-wrap">
        <TimelineStrip
          entries={entries}
          onSelect={actions.setSelectedEntryId}
          selectedKey={selectedEntryId}
        />
      </div>
      <div className="transcript-toolbar">
        <span className="transcript-toolbar-label">Transcript</span>
        <input
          className="transcript-search"
          value={searchQuery}
          onChange={(e) => actions.setSearchQuery(e.target.value)}
          placeholder="Search transcript…"
        />
        <span className="transcript-summary">
          <b>{counts.total}</b> entries · <b>{counts.assistant}</b> assistant · <b>{counts.user}</b> user
        </span>
      </div>
      <div className="transcript-list">
        {reversed.map((e) => (
          <TranscriptRow
            key={entryKey(e)}
            entry={e}
            selectedKey={selectedEntryId}
            onSelect={actions.setSelectedEntryId}
          />
        ))}
      </div>
    </section>
  );
}
