import { useMemo } from "react";
import { entryKey, selectStreamingGeneration, selectTranscript, useStore } from "../../store";
import { LiveMonitor } from "./LiveMonitor";
import { EntryDetail } from "./EntryDetail";
import "./inspector.css";

export function Inspector() {
  const events = useStore((s) => s.events);
  const selectedEntryId = useStore((s) => s.selectedEntryId);

  const entries = useMemo(() => selectTranscript(events), [events]);
  const streaming = useMemo(() => selectStreamingGeneration(entries), [entries]);
  const latest = useMemo(() => {
    for (let i = entries.length - 1; i >= 0; i--) {
      const e = entries[i];
      if (e.kind === "assistant" && e.completion !== null) return e;
    }
    return null;
  }, [entries]);

  const selected = useMemo(
    () => (selectedEntryId === null ? null : entries.find((e) => entryKey(e) === selectedEntryId) ?? null),
    [entries, selectedEntryId],
  );

  return selected
    ? <EntryDetail entry={selected} />
    : <LiveMonitor streaming={streaming} latest={latest} />;
}
