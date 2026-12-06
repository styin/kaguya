// Ingress: browser → Gateway
export type TextMessage = { type: "text"; content: string; client_msg_id?: string };
export type ControlMessage = { type: "control"; command: "stop" | "shutdown" };
export type IngressMessage = TextMessage | ControlMessage;

export type TriggerRef = { id: string; kind: string };
export type UserInputChannel = "voice" | "typed";
export type GenerationOutcome = "completed" | "interrupted" | "failed" | "abandoned";

// Egress: Gateway → browser
export type SessionInitEvent = {
  event_type: "session_init";
  data: { instance_id: string; session_id: string };
};
export type SentenceEvent = {
  event_type: "sentence";
  data: { generation_id: string; text: string };
};
export type EmotionEvent = {
  event_type: "emotion";
  data: { generation_id: string; emotion: string };
};
export type ResponseStartedEvent = {
  event_type: "response_started";
  data: { seq: number; generation_id: string; triggered_by: TriggerRef[] };
};
export type ResponseCompleteEvent = {
  event_type: "response_complete";
  data: {
    seq: number;
    generation_id: string;
    outcome: GenerationOutcome;
    content?: string | null;
    emotions?: string[];
  };
};
export type UserInputEvent = {
  event_type: "user_input";
  data: { seq: number; input_id: string; text: string; channel: UserInputChannel };
};
export type ReplayUserInputEntry = {
  kind: "user_input";
  seq: number;
  input_id: string;
  text: string;
  channel: UserInputChannel;
  created_at_ms: number;
};
export type ReplayGenerationEntry = {
  kind: "generation";
  seq: number;
  generation_id: string;
  triggered_by: TriggerRef[];
  content: string | null;
  emotions: string[];
  outcome: GenerationOutcome | null;
  created_at_ms: number;
  completed_at_ms: number | null;
};
export type ReplayEntry = ReplayUserInputEntry | ReplayGenerationEntry;
export type TranscriptReplayEvent = {
  event_type: "transcript_replay";
  data: { up_to_seq: number; entries: ReplayEntry[] };
};

export type EgressMessage =
  | SessionInitEvent
  | TranscriptReplayEvent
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
  | { kind: "ws_in";  ts: number; msg: EgressMessage }
  | { kind: "ws_out"; ts: number; msg: IngressMessage };

// ─── Transcript projection (derived) ─────────────────────────────────
//
// Computed by `selectTranscript()` over server-authoritative `ws_in` events
// (`transcript_replay`, `user_input`, `response_started`, `sentence`,
// `emotion`, `response_complete`); `ws_out` text messages do not fabricate
// unpersisted user rows.

export type Sentence = { text: string; ts: number };

export type GenerationCompletion = {
  outcome: GenerationOutcome;
  completed_at: number | null;
};

export type GenerationEntry = {
  kind: "assistant";
  seq: number;
  generation_id: string;
  triggered_by: TriggerRef[];
  started_at: number;
  completion: GenerationCompletion | null;
  sentences: Sentence[];
  emotion?: string;
};

export type InputEntry = {
  kind: "user";
  input_id: string;
  seq: number;
  ts: number;
  text: string;
  channel: UserInputChannel;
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
