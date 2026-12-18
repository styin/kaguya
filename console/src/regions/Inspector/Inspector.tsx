import { useMemo } from "react";
import { entryKey, selectStreamingGeneration, useStore } from "../../store";
import { LiveMonitor } from "./LiveMonitor";
import { EntryDetail } from "./EntryDetail";
import { RuntimeMonitor } from "./RuntimeMonitor";
import "./inspector.css";

export function Inspector() {
  const entries = useStore((s) => s.transcript);
  const selectedEntryId = useStore((s) => s.selectedEntryId);
  const session = useStore(s => s.session?.identity);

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

  return <>
    {selected ? <EntryDetail entry={selected} /> : <LiveMonitor streaming={streaming} latest={latest} />}
    <RuntimeMonitor key={session?.instance_id + ":" + session?.session_id} selected={selected} />
  </>;
}
