import { useEffect, useState } from "react";
import { actions, useStore } from "../../store";
import { sendControl } from "../../control";
import type { AppStatusSnapshot, ProcessInfo } from "../../types";
import { AudioStrip } from "./AudioStrip";
import { ProcessCard } from "./ProcessCard";
import "./leftrail.css";

const POLL_MS = 1000;

export function LeftRail() {
  const micActive = useStore((s) => s.micActive);
  const { processes, stale } = useProcesses();
  const controlError = useStore(s => s.controlError);

  return (
    <div className="leftrail">
      <div className="leftrail-label">Audio</div>
      <div className="audio-card">
        <AudioStrip detail={micActive ? "live" : "idle"} />
      </div>

      <div className="mic-toggle">
        <button
          type="button"
          className={"mic-toggle-btn" + (micActive ? " active" : "")}
          onClick={() => actions.setMicActive(!micActive)}
        >
          {micActive ? (
            <>
              <span className="mic-live-dot" />
              open mic live
            </>
          ) : (
            "turn mic on"
          )}
        </button>
      </div>

      <div className="leftrail-label">
        <span>Processes</span>
        <span className="leftrail-count">{processes.length}</span>
      </div>
      <div className="process-list">
        {stale && <div role="status">Supervisor unavailable. Process status may be stale.</div>}
        {controlError && <div role="alert">{controlError}</div>}
        {processes.map((p) => (
          <ProcessCard key={p.name} info={p} onAction={processAction} />
        ))}
      </div>
    </div>
  );
}

function useProcesses() {
  const [list, setList] = useState<ProcessInfo[]>([]);
  const [stale, setStale] = useState(false);

  useEffect(() => {
    let alive = true;

    async function poll() {
      try {
        const app = await fetchAppStatus();
        if (alive) {
          setList(app.processes);
          setStale(false);
        }
      } catch {
        if (alive) setStale(true);
      }
      if (alive) id = window.setTimeout(poll, POLL_MS);
    }

    let id: number;
    void poll();
    return () => {
      alive = false;
      clearTimeout(id);
    };
  }, []);

  return { processes: list, stale };
}

async function fetchAppStatus(): Promise<AppStatusSnapshot> {
  const res = await fetch("/api/app/status", { signal: AbortSignal.timeout(POLL_MS) });
  if (!res.ok) throw new Error("app status unavailable");
  return res.json();
}

function processAction(name: string, action: "start" | "stop" | "restart"): void {
  void sendControl(`/api/process/${encodeURIComponent(name)}/${action}`, `${action} ${name}`);
}
