# Kaguya Developer Console

Local React/Vite interface for the Gateway conversation endpoint and Rust
Supervisor controls. It displays transcripts, generation activity, microphone
input, process state and captured logs. Speech currently plays on the Talker
host; the browser has no TTS playback transport.

The [Endpoint specification](../docs/spec-endpoint-v0.1.0.md) defines the current
wire contract. The [implementation plan](../docs/implementation-plan-v0.1.0.md)
owns remaining work and acceptance gates.

## Running and Checking

Initialize and select an instance using the [deployment instructions](../docs/r1a-identity.md),
then run:

```sh
cd console
npm ci
npm run dev -- --runtime-config ../config/kaguya.local.toml --profile app
```

```sh
npm test
npm run build
```

Tests cover runtime selection, launch validation and generation projection.
The build type-checks browser and server TypeScript before bundling the UI.
Neither command starts a voice session or proves live browser acceptance.

## Deployment and Process Ownership

The launcher consumes `--runtime-config` and `--profile` before forwarding normal
Vite arguments. CLI selection overrides environment selection, then documented
root discovery and the file's selected profile. Invalid explicit inputs fail.

One selected root/profile supplies all process controls. Before starting,
Console invokes `kaguya-supervisor resolve-plan` (without parsing TOML in Node)
to obtain the Supervisor origin, Gateway HTTP/WS proxy targets, and validated
instance/session scope.

The Vite server starts Rust Supervisor with `KAGUYA_SUPERVISOR_AUTOSTART=false`
and strips inherited `KAGUYA_*` environment variables. `kaguya_app` controls the
whole app; individual process cards route start/stop/restart through Supervisor's
`/api/process/:name/*` API and single `/api/logs/stream` pipeline (use
`--profile dev_standalone` for `on_demand` single-process launches). Console does
not switch profiles implicitly.

Vite `/ws`, `/health`, and `/api/*` proxies are derived dynamically from
Supervisor's resolved plan. Structured `[...command]` descriptors in
`config/kaguya.runtime.toml` remain trusted executable configuration.

## State and UI

`src/store.ts` incrementally projects server replay and live rows into the current
session transcript. The bounded WebSocket debug ring is separate: its eviction
cannot erase hydrated rows or change reconnect cursors. `generation_id` identifies a Talker dispatch; sentence,
emotion and completion events update that generation only. Unknown IDs cannot
attach output to another open row. User rows come from persisted `user_input` events (`voice` or `typed`) echoed
by Gateway. Session bootstrap supplies the configured `instance_id` and
`session_id` separately from the capped log.

Microphone PCM streams directly to Gateway, outside the React event log. Its
live meter reads an `AnalyserNode` through an animation-frame loop. The UI does
not display TTS byte counts or playback latency without a producer for those
measurements.

| Region | Implemented behavior |
| --- | --- |
| TopBar | Version, session identity, WebSocket state/uptime, event counts, reconnect and app controls |
| LeftRail | Microphone meter/toggle and Supervisor-managed process cards |
| TranscriptPanel | User and Talker timeline, transcript search, generation status and sentence counts |
| Inspector | Live/latest response or selected entry, scoped Supervisor metrics and recent correlated events |
| LogsPanel | Supervisor SSE logs, source/level/regex filters, pause, clear, save and collapse |

Log levels are best effort. The Inspector reads `/api/telemetry/stream` and
`/api/metrics/snapshot`. Adjust `telemetryBufferCap` (200 recent events) and
`metricsPollMs` (3000 ms) in `src/config.ts`. Search by source, kind or ID;
select a transcript row for matching events. Metrics cover Supervisor uptime,
not the selected generation. First output is a semantic output, not token TTFT.
Process cards mark stale data and show rejected or unconfirmed control actions.
The Gateway owns session replay. Diagnostic windows are not durable history.

## Source Layout

- `server/dev.mjs`: launcher argument handling.
- `server/resolve-plan.mjs`: thin `kaguya-supervisor resolve-plan` consumer and child env builder.
- `server/plugin.ts`: Supervisor process management and `/api/*` proxy.
- `src/ws.ts`, `src/types.ts`, `src/store.ts`: wire client, HTTP/WS shapes and UI projections.
- `src/audio/`: microphone capture worklet and meter.
- `src/regions/`: TopBar, LeftRail, TranscriptPanel, Inspector and LogsPanel.
- `vite.config.ts`: development proxies and application version injection.

## Remaining Work

R1-R6 establish the state, policy and execution contracts that the R7 views will
consume. Remaining Console work includes browser-level recovery validation, task/workspace and
approval surfaces, Talker-to-browser speech transport, authoritative structured
logs, device selection and validated lifecycle error reporting. Debug
instrumentation can be added with a concrete requirement and a complete wire
contract. Tokens stay inside the inference service, and raw audio stays outside
protobuf.
