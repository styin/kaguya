import type { GenerationEntry } from "../../types";
import { entryBody } from "../TranscriptPanel/TranscriptRow";

/**
 * Live monitor: streaming-generation card. Renders the in-flight or most-recent
 * assistant generation. While streaming, the body text pulses and a skel-row
 * appears below to indicate more sentences are inbound.
 */
export function LiveMonitor({
  streaming,
  latest,
}: {
  streaming: GenerationEntry | null;
  latest: GenerationEntry | null;
}) {
  const entry = streaming ?? latest;
  const isStreaming = streaming !== null;

  return (
    <div className="inspector">
      <div className="inspector-card">
        <div className="live-card-header">
          <span className={"live-pin " + (isStreaming ? "streaming" : "latest")}>
            {isStreaming ? "streaming" : "latest"}
          </span>
        </div>
        {entry ? (
          <>
            <div className={"live-body" + (isStreaming ? " streaming" : "")}>
              {entryBody(entry) || (isStreaming ? "…" : "")}
            </div>
            {isStreaming && <div className="skel-row" style={{ width: "60%" }} />}
          </>
        ) : (
          <div className="inspector-empty">no responses yet</div>
        )}
      </div>
    </div>
  );
}
