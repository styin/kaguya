// Ingress: browser → Gateway
export type TextMessage = { type: "text"; content: string };
export type ControlMessage = { type: "control"; command: "stop" | "shutdown" };
export type IngressMessage = TextMessage | ControlMessage;

// Egress: Gateway → browser
export type SessionInitEvent = {
  event_type: "session_init";
  data: { instance_id: string; session_id: string };
};
export type SentenceEvent = { event_type: "sentence"; data: { generation_id: string; text: string } };
export type EmotionEvent = { event_type: "emotion"; data: { generation_id: string; emotion: string } };
export type ResponseStartedEvent = {
  event_type: "response_started";
  data: { generation_id: string };
};
export type ResponseCompleteEvent = {
  event_type: "response_complete";
  data: { generation_id: string; interrupted: boolean };
};
// Echo of voice transcripts so the UI can render them as user messages.
// Typed prompts are added locally by the input form and are NOT echoed.
export type UserInputEvent = {
  event_type: "user_input";
  data: { text: string };
};

export type EgressMessage =
  | SessionInitEvent
  | SentenceEvent
  | EmotionEvent
  | ResponseStartedEvent
  | ResponseCompleteEvent
  | UserInputEvent;

// ─── Event log envelope ──────────────────────────────────────────────
//
// Direction is named relative to the browser (where this code runs):
//   `ws_in`  — browser RECEIVES
//   `ws_out` — browser SENDS
//
// Semantic UI state derives from the WS event log via pure selectors in `store.ts`.
// Microphone audio bypasses the event log.

export type WsEvent =
  | { kind: "ws_in";     ts: number; msg: EgressMessage }
  | { kind: "ws_out";    ts: number; msg: IngressMessage };

// ─── Transcript projection (derived) ─────────────────────────────────
//
// Computed by `selectTranscript()` over the event log; never stored directly.
// Each `response_started` opens a generation entry; `sentence`/`emotion`
// append; `response_complete` closes it. User input entries come from
// `user_input` (voice) or `ws_out` text sends (typed prompts).

export type Sentence = { text: string; ts: number };

export type GenerationEntry = {
  kind: "assistant";
  generation_id: string;
  started_at: number;
  complete_at: number | null;
  interrupted: boolean;
  sentences: Sentence[];
  emotion?: string;
};

export type InputEntry = {
  kind: "user";
  ts: number;
  text: string;
  source: "voice" | "typed";
};

export type TranscriptEntry = GenerationEntry | InputEntry;

// ─── Supervisor HTTP types ───────────────────────────────────────────
//
// Mirror of the Rust supervisor HTTP shapes.

export type ProcessStatus = "stopped" | "starting" | "running" | "errored";
export type RuntimeReadiness = "starting" | "ready" | "degraded" | "stopped";
export type RestartPolicy = "never" | "on_failure" | "keep_alive";

export interface RuntimeChildInfo {
  name: string;
  label: string;
  kind: "process" | "connection";
  status: ProcessStatus;
  readiness?: RuntimeReadiness;
  pid?: number | null;
  exit_code?: number | null;
}

export interface ProcessInfo {
  name: string;
  label: string;
  managed: boolean;
  status: ProcessStatus;
  group?: string;
  conflicts?: string[];
  blocked_by?: string[];
  pid?: number;
  uptime_secs?: number;
  exit_code?: number | null;
  restart_policy?: RestartPolicy;
  restart_count?: number;
  restart_exhausted?: boolean;
  children?: RuntimeChildInfo[];
}

export interface RuntimeConnectionSnapshot {
  name: string;
  readiness: RuntimeReadiness;
}

export interface RuntimeLifecycleSnapshot {
  task_count: number;
  connections: RuntimeConnectionSnapshot[];
}

export interface RuntimeStatusSnapshot {
  instance_id: string;
  session_id: string;
  lifecycle: RuntimeLifecycleSnapshot;
}

export interface AppStatusSnapshot {
  state: "stopped" | "running" | "degraded" | "stopping";
  processes: ProcessInfo[];
  gateway?: RuntimeStatusSnapshot | null;
}

export interface LogEntry {
  id: number;
  timestamp: string;
  source: string;
  stream: "stdout" | "stderr";
  line: string;
}
