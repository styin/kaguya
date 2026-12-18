# Instance lifecycle and deployment selection (R1a, reconciled for R1d)

The runtime TOML is the deployment entry point. `kaguya-supervisor` is the single
resolver authority for deployment selection, profile resolution, path resolution,
capability flags, and coordinated endpoints. It passes explicit versioned startup
payloads (`schema_version = 1`) to Gateway and Talker via `--startup-config <path|->`
and keeps `init-instance` and `fork-instance` instance writes inside Gateway behind
Supervisor wrappers. R1a supports one active session per instance; durable SQLite
history landed in R1c.

## Deployment selection

`kaguya-supervisor` applies this selection precedence (`resolve-plan`, `validate-config`,
`show-config`, `init-instance`, `fork-instance`, and `run`):

1. `--runtime-config PATH` / `--profile NAME`.
2. `KAGUYA_RUNTIME_CONFIG` / `KAGUYA_RUNTIME_PROFILE` (matched case-insensitively on Windows).
3. Runtime-file discovery / the selected runtime file's `profile`.

Discovery checks `config/kaguya.runtime.toml`, then
`../config/kaguya.runtime.toml`, then `kaguya.runtime.toml`, relative to the
launcher's cwd. An explicit missing/invalid root or empty selector fails; it
never falls back to another deployment. A selected named profile must exist.
Named profiles replace the process map; they do not deep-merge it. A root with
top-level `processes` can omit profile selection.

The root schema includes:

```toml
profile = "app"
gateway_settings = "../gateway/gateway.toml"
supervisor_addr = "127.0.0.1:3001"

[paths]
mode = "portable"
portable_root = "../gateway/data"

[instance]
# Set after explicit initialization:
# manifest = "instances/<InstanceId>/instance.toml"

[llm]
base_url = "http://localhost:1234"
health_path = "/v1/models"
```

`gateway_settings` and `portable_root` resolve relative to the runtime file;
absolute values are also supported. `instance.manifest` must be relative to
the data root, select `instances/<InstanceId>/instance.toml`, and contain
no parent traversal. The directory component must be a canonical non-nil UUID,
and loading the manifest requires it to equal the declared `instance_id`.
Gateway initialization templates (`[init_templates]`) and `[files].workspace_root`
resolve relative to the selected Gateway settings file.

`supervisor/src/deployment.rs` and `supervisor/src/config.rs` own all deployment
selection and topology validation; `shared/deployment.rs` and Console's Node
TOML parser have been removed. Supervisor resolves the deployment once at startup
and pins the snapshot for its lifetime so child restarts replay the same scope,
endpoints, and startup payloads. Managed children inherit a stripped environment
with all `KAGUYA_*` variables removed (case-insensitively on Windows), receive
only explicit non-reserved per-process `env` entries (`String` or `{ env = "VAR_NAME" }`),
and receive their typed JSON startup payload (`schema_version = 1`) over `stdin`
(`--startup-config -`). Talker disables `.env` autoload. Single-service developer
debugging passes `--startup-config <path>` generated via
`kaguya-supervisor resolve-plan --service <gateway|voice_stack>`.
Console consumes `kaguya-supervisor resolve-plan` for Supervisor origin, Vite proxy
targets, and session scope, and routes per-process controls through Supervisor.

`[paths]` is modeled as a typed `PathMode` enum (`Portable { data_root }` in R1d;
explicit `mode = "platform"` is rejected fail-closed until R8).
Windows drive-relative/root-relative paths fail instead of depending on a
process's current drive. An existing data root must be a directory; a
missing root is valid for initialization.

## One instance-local authority

```text
gateway/data/
`-- instances/
    `-- <InstanceId>/
        |-- instance.toml
        |-- SOUL.md
        |-- IDENTITY.md
        `-- kaguya.db
```

The selected manifest's parent is the exact instance root: no second
`instances/<id>` suffix is appended. `instance.toml` contains only
`schema_version = 1`, `instance_id`, and `default_session_id`; both IDs are
different, non-nil, canonical UUID strings. Generation uses UUIDv4. The manifest
is the sole identity authority. Changing it does not rename the instance directory; this
does not add live session switching, and running services still enforce their
existing pair binding.

`gateway/src/instance.rs` keeps the compact lifecycle boundary:
`InstanceIdentity`, `InstancePaths`, `InstanceLease`, `init_instance()`,
`fork_instance()`, and `load_required()`. Instance identity survives restore
to another host and does not identify the physical machine. `IDENTITY.md`,
`identity_md`, and the voice `IdentityConfig` describe mutable persona identity
content, not InstanceId. The manifest remains a storage/lifecycle concern.

Each Rust process holds its instance/session pair as one `SessionScope` from
the `kaguya-protocol` crate (`protocol/`), which also owns the generated
protobuf code. It is validated once, where the pair enters the process: from
the manifest or startup config at launch, or from a gRPC `SessionRef` or HTTP request. Inside the
process the type carries that guarantee, so components do not re-validate or
compare copies of it. Validation requires canonical, non-nil, distinct UUIDs.
Clients convert the scope to the generated `SessionRef` only when they write a
wire message. Deployment resolution lives exclusively in `kaguya-supervisor`.

## Explicit creation and print-only selection handoff

Copy the runtime template beside itself as a local deployment such as
`config/kaguya.local.toml` so its relative references keep their meanings. A
copy in another location needs deliberately rebased references. The checked-in
template initially has no selected instance.

From the repository root:

```sh
cargo run --manifest-path supervisor/Cargo.toml -- init-instance --runtime-config config/kaguya.local.toml
```

Initialization requires an unselected deployment. `kaguya-supervisor init-instance`
resolves the data root and Gateway settings path and invokes
`kaguya-gateway init-instance --data-root ... --settings ...`. Gateway validates readable
persona sources (`[init_templates]`) before creating directories, generates IDs and a new UUID directory,
copies persona templates, then publishes and reads back the local manifest.
Startup creates an empty instance-owned SQLite database (`kaguya.db`). Initialization never
borrows or snapshots a previous database, and there is no external database
source setting. Templates are preserved. Use `fork-instance` when an independent
copy of a selected instance and its existing data is intended.

`init-instance --dry-run` checks the same preconditions (no instance selected,
readable persona sources, a portable root that is absent or a directory), prints
the resolved selection, instances directory and initialization sources with
`"dry_run": true`, and creates nothing. It prints no IDs, because IDs are
generated only at creation. A dry run shows eligibility; it cannot promise that
creation will succeed.

Output is JSON containing `instance_id`, `default_session_id`, absolute
`manifest` and `instance_directory`, `manifest_reference`, and
`selection_changed: false`. Put the printed reference into that local root:

```toml
[instance]
manifest = "instances/<printed InstanceId>/instance.toml"
```

Neither initialization nor forking edits the deployment file. Normal startup
requires a valid selected manifest and readable instance persona; it never
mints an identity to recover from an invalid or missing selection.

`fork-instance` requires a selected, valid source instance and acquires its
leases before copying. It creates new instance/session IDs and a separate
UUID directory containing a snapshot of the existing persona/RAG data. The
source manifest, data, and deployment selection remain intact. Select the
new printed reference explicitly and restart bound services to activate it.
A restore that retains the manifest retains both IDs.

`init-instance` and `fork-instance` stage all identity/persona files (`instance.toml`,
`SOUL.md`, `IDENTITY.md`, and for `fork-instance` a `VACUUM INTO` snapshot of
`kaguya.db`) inside a sibling same-volume `.staging-<instance_id>-<nonce>`
directory guarded by an exclusive `.init.lock`, call `sync_all()` on every written
file before close, verify manifest and SQLite readback inside staging, sync the
directory on Unix, remove `.init.lock`, and atomically publish via `fs::rename`
(plus parent `instances/` directory `fsync` on Unix). Both mutating commands
clean up unlocked leftover `.staging-*` directories on entry; read-only
diagnostics (`show-config`, `validate-config`, `init-instance --dry-run`) never
modify or delete staging directories, auto-repair `<uuid>` directories, or mint
replacement IDs. Full backup/export and consistent whole-instance snapshots
remain R8 follow-ups.

## Active locks, scope, and process boundaries

Gateway holds an instance-ID OS lock in a per-user directory,
`kaguya/instance-locks` under the platform's local data directory (created
with mode `0700` on Unix), plus a `.owner.lock` in the data directory. These
handles live in `InstanceLease` for the Gateway lifetime. They reject duplicate
local restored instances for the same user and concurrent use of one data
directory. The lock directory deliberately does not follow `TMPDIR`, which
differs between launch contexts. Lock-file presence alone is not an active
claim; the OS lock is. Runtime lock files are separate from portable identity
data. Distributed duplicate-instance coordination is not implemented.

Kaguya runs one session per instance. Multiple sessions may come later, so the
scope stays on the wire as an extension point, without defensive checks inside
a process:

| Where | What happens |
| --- | --- |
| Process startup | Supervisor validates the manifest into `SessionScope` and sends `schema_version = 1` startup JSON via `--startup-config -`; Gateway verifies the manifest matches the startup scope before taking `InstanceLease`, and voice reads `scope` into `InstanceSessionBinding` |
| Messages that open a request or stream | Carry `SessionRef`: `ListenerInit`, `GenerationStart`, `PrefillRequest`, `UpdatePersonaRequest`, `ControlRequest`, `TaskRequest`, `InterruptRequest`, `TelemetrySubscribe`; plus the raw-audio header |
| Later messages on a stream | Carry no scope; the first message set it (`BargeInSignal`, `TaskContext`) |
| Receiving process | Checks the scope once against its configured pair before any effect |
| Inside a process | No scope fields on internal events or calls; clients stamp the scope on what they send |

Supervisor reads and validates its pair before launch, passes it to
`SupervisorApp::from_deployment`, and serves exactly that scope. Its HTTP adapters keep
flat `instance_id` / `session_id` fields and check them in each sandbox and
telemetry handler (`require_scope`). `/api/sandbox/status` reports the served
pair; Gateway compares it at startup and stops on a mismatch. An unreachable
Supervisor only disables the sandbox tool. The Python `InstanceSessionBinding`
in `talker/binding.py` is constructed from `VoiceStartupConfig` before voice services accept traffic and
is shared by Talker, Listener gRPC and audio ingress. Missing or invalid startup
configs stop startup; no first caller can claim a process.

A scope mismatch has one signal and one outcome. Voice services answer
`FAILED_PRECONDITION`; Gateway treats it as fatal from both `UpdatePersona` and
Listener initialization and shuts down through P0. `INVALID_ARGUMENT` means a
malformed Gateway request: it is logged and the connection is marked degraded,
not reported as a binding failure. The audio socket closes silently on a
mismatched header; the Listener gRPC stream on the same process rejects the
mismatch first.

`GenerationStart` carries shared `PromptContext` plus exactly one typed trigger:
user input, tool result (`request_id`), Reasoner result/progress/failure (`task_id`), or
silence. Active tasks are typed rather than JSON inside the prompt context.
`UpdatePersonaRequest` remains a separate scoped RPC on startup, reconnect and
persona changes; persona is not resent with every generation. Every
`TalkerOutput` carries the accepted `GenerationStart.generation_id` in its outer
envelope. Gateway validates that field against the stream's expected generation
and forwards the generated protobuf directly. Console associates events with
that generation rather than whichever response is currently open. Filtering
stale output by generation is the generation-correctness step before R1c.
Talker acknowledges only the first barge-in of a `Converse`.

For canonical UUID strings, `SessionRef` has an 80-byte protobuf payload
(82 bytes when embedded as a small-numbered message field). It is sent at
stream setup or in scoped unary/control messages, not in every output or audio
frame.

`TalkerOutput.generation_id` is a separate per-output field: a 36-character UUID
uses 38 protobuf bytes. It accompanies every semantic output, including barge-in
acknowledgments, but does not add bytes to audio frames. The canonical protobuf
schema owns field numbering and message shapes.
The Listener request carries only `ListenerInit`; Gateway half-closes it, and
Listener keeps the subscription. `ListenerControl`/`ListenerReset` stay declared
as an extension point and answer `UNIMPLEMENTED`. Gateway likewise retains
`ApprovalSignal` in its control schema and answers approvals with
`UNIMPLEMENTED` after scope validation and before P0 dispatch. Audio uses the
separate raw socket. All components must use the regenerated schema together.

The raw audio connection sends its header once:

```text
connection: [ KAGUYA1: 7 bytes ][ Instance UUID: 16 ][ Session UUID: 16 ]
            <-------------------- 39 bytes ------------------------>
frames:     [ length: 4 bytes ][ raw audio bytes ] ...
```

The header is computed once per Gateway audio forwarder and compared with the
configured pair on each new connection before audio acceptance. There is no
additional per-frame protobuf work or new handshake round trip. These byte
counts describe the encoding; no latency/throughput benchmark is claimed.

Sandbox `AllocationId`, opaque handle, tool request ID, and durable session
remain separate. Release permits a fresh allocation under the same session.
Docker's `supervisor_run_id` stays ephemeral and uses the
`kaguya.sandbox.supervisor_run` ownership label. Full workspace/task/policy binding and failure reconciliation
remain R5. A sandbox backend that is explicitly enabled but fails to initialize
stops the Supervisor; the Docker backend requires a running daemon.

## Read-only validation and redacted diagnostics

Supervisor supports `resolve-plan`, `validate-config`, `show-config`, and
`init-instance --dry-run` with the same selection flags. `resolve-plan`,
`validate-config`, and `show-config` require a selected, initialized instance;
before initialization, use `init-instance --dry-run`. For example:

```sh
cargo run --manifest-path supervisor/Cargo.toml -- init-instance --dry-run --runtime-config config/kaguya.local.toml
cargo run --manifest-path supervisor/Cargo.toml -- show-config --runtime-config config/kaguya.local.toml
cargo run --manifest-path supervisor/Cargo.toml -- validate-config --runtime-config config/kaguya.local.toml
cargo run --manifest-path supervisor/Cargo.toml -- resolve-plan --runtime-config config/kaguya.local.toml
```

`validate-config`, `show-config`, `resolve-plan`, and `--dry-run` do not create instance/lock
directories, acquire leases, open SQLite databases, bind ports, or launch
managed services (`kaguya-supervisor init-instance --dry-run` delegates read-only
settings/template checks to `kaguya-gateway init-instance --dry-run`). Gateway also
exposes `kaguya-gateway validate-config --startup-config <path|->` to verify its typed
component settings and startup payload.

The Supervisor diagnostics output uses an allowlist and omits process
environment values (including resolved `{ env = "VAR_NAME" }` secrets),
launch commands, and raw endpoint URLs. Configuration errors give the line
and column, and name the key for unknown, missing or duplicate keys; errors
that could quote a configured value report only their kind. Endpoint errors
name the endpoint, never its address.

Console supports `npm run dev -- --runtime-config PATH --profile NAME` and
forwards other Vite arguments. Its launcher invokes `kaguya-supervisor resolve-plan`
with zero TOML parsing in Node and configures Vite proxies and Supervisor startup
from the resolved plan.

## Launch trust and launch descriptors

Deployment configuration contains trusted executable instructions. Processes use
structured `[processes.<name>.command]` descriptors (`program`, `args`, `shell = false`
by default, with optional `unix` / `windows` overrides and an explicit `shell = true`
opt-in). Editing deployment files can change executed code.

The canonical implementation plan records validation and outstanding
macOS/deployment/live-voice acceptance. See [R1a through R1d](implementation-plan-v0.1.0.md#r1--session-identity-and-persistence)
for the accepted work split and durability gates.
