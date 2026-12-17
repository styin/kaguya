//! Supervisor-owned pluggable code-execution sandbox provider.
//!
//! The Gateway's Tool Manager requests an opaque handle from the Supervisor,
//! then uses that handle for execution. Backend construction, prewarming,
//! resource ownership, and teardown never cross into the Gateway process.
//!
//! The execution mechanism is swappable behind `SandboxBackend`. Backend choice
//! and resource limits are config-driven (`[sandbox]` in
//! `config/kaguya.runtime.toml`).

#[cfg(unix)]
mod bubblewrap;
mod docker;
#[cfg(all(windows, feature = "sandbox-jobobject"))]
mod job_object;
mod native;

use std::collections::HashMap;
#[cfg(windows)]
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::{SandboxBackendKind, SandboxConfig, SandboxModeKind};
use crate::telemetry::{TelemetryCorrelation, TelemetryHub};
use kaguya_protocol::session_scope::SessionScope;

const SANDBOX_CLEANUP_GRACE: Duration = Duration::from_secs(2);

// ──────────────────────────────────────────
// Shared types
// ──────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Python,
    Node,
    Bash,
}

impl Language {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "python" => Some(Self::Python),
            "node" => Some(Self::Node),
            "bash" => Some(Self::Bash),
            _ => None,
        }
    }
    pub fn ext(&self) -> &'static str {
        match self {
            Self::Python => "py",
            Self::Node => "js",
            Self::Bash => "sh",
        }
    }
    /// Interpreter inside Linux containers / bubblewrap.
    pub fn unix_interp(&self) -> &'static str {
        match self {
            Self::Python => "python3",
            Self::Node => "node",
            Self::Bash => "bash",
        }
    }
    /// Candidate host interpreters, tried in order (platform-aware).
    pub fn native_candidates(&self) -> &'static [&'static str] {
        match self {
            Self::Python => {
                #[cfg(windows)]
                {
                    &["python", "python3"]
                }
                #[cfg(not(windows))]
                {
                    &["python3", "python"]
                }
            }
            Self::Node => &["node"],
            Self::Bash => &["bash", "sh"],
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub language: Language,
    pub code: String,
    pub stdin: Option<String>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub cancel: CancellationToken,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecArguments {
    language: String,
    code: String,
    stdin: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated: bool,
    pub backend_error: Option<String>,
}

impl ExecResult {
    fn cancelled() -> Self {
        Self {
            cancelled: true,
            exit_code: -1,
            ..Default::default()
        }
    }
    pub fn backend_error(msg: impl Into<String>) -> Self {
        Self {
            exit_code: -1,
            backend_error: Some(msg.into()),
            ..Default::default()
        }
    }
    /// JSON handed back to the LLM as the tool result content.
    pub fn to_tool_json(&self) -> String {
        serde_json::json!({
            "stdout": self.stdout,
            "stderr": self.stderr,
            "exit_code": self.exit_code,
            "timed_out": self.timed_out,
            "cancelled": self.cancelled,
            "truncated": self.truncated,
            "error": self.backend_error,
        })
        .to_string()
    }
}

// ──────────────────────────────────────────
// The pluggable contract
// ──────────────────────────────────────────

#[async_trait]
pub trait SandboxBackend: Send + Sync {
    /// Provision or attach the allocation before an opaque handle is returned.
    async fn acquire(&self, allocation: &str) -> Result<(), String>;
    /// Run code in the allocation's sandbox. Same `allocation` ⇒ shared filesystem
    /// state for that allocation only.
    async fn execute(&self, allocation: &str, req: ExecRequest) -> ExecResult;
    /// Tear down an allocation's resources on release.
    async fn cleanup(&self, allocation: &str);
    /// Pre-warm resources at startup (hosted Docker warm pool). Default no-op.
    async fn prewarm(&self) {}
    /// Global teardown at Supervisor shutdown. Default no-op.
    async fn shutdown(&self) {}
    fn name(&self) -> &'static str;
}

// ──────────────────────────────────────────
// Backend manager (owned only by the Supervisor)
// ──────────────────────────────────────────

pub struct SandboxManager {
    backend: Box<dyn SandboxBackend>,
    enabled: bool,
    default_timeout: Duration,
    max_output_bytes: usize,
    allowed: Vec<Language>,
}

impl SandboxManager {
    pub fn from_config(cfg: &SandboxConfig) -> anyhow::Result<Self> {
        if !cfg.enabled {
            return Ok(Self::disabled());
        }
        let allowed: Vec<Language> = cfg
            .allowed_languages
            .iter()
            .map(|language| {
                Language::parse(language).ok_or_else(|| {
                    anyhow::anyhow!("unsupported sandbox allowed_languages entry: {language}")
                })
            })
            .collect::<anyhow::Result<_>>()?;

        let backend: Box<dyn SandboxBackend> = match cfg.backend {
            SandboxBackendKind::Native => Box::new(native::NativeBackend::new()),
            SandboxBackendKind::Docker => Box::new(docker::DockerBackend::new(cfg)?),
            SandboxBackendKind::Bubblewrap => {
                #[cfg(unix)]
                {
                    Box::new(bubblewrap::BubblewrapBackend::new()?) as Box<dyn SandboxBackend>
                }
                #[cfg(not(unix))]
                {
                    anyhow::bail!("bubblewrap backend requires a unix host");
                }
            }
            SandboxBackendKind::JobObject => {
                #[cfg(all(windows, feature = "sandbox-jobobject"))]
                {
                    Box::new(job_object::JobObjectBackend::new(cfg)?) as Box<dyn SandboxBackend>
                }
                #[cfg(not(all(windows, feature = "sandbox-jobobject")))]
                {
                    anyhow::bail!(
                        "job_object backend requires Windows + `--features sandbox-jobobject`"
                    );
                }
            }
        };

        // Surface unsafe hosting combinations without silently changing the
        // configured backend. Native executes model-authored code on the host,
        // so a multi-tenant deployment must isolate each Supervisor externally.
        if cfg.backend == SandboxBackendKind::Native && cfg.mode == SandboxModeKind::Hosted {
            warn!(
                "Sandbox: backend=native + mode=hosted runs model-authored code with NO \
                 host isolation. Only safe if each Supervisor is confined per tenant \
                 (one container/VM per allocation). For shared multi-tenant hosts, use \
                 backend=docker."
            );
        }
        info!(
            "Sandbox: backend={} mode={:?} enabled={}",
            backend.name(),
            cfg.mode,
            cfg.enabled
        );

        Ok(Self {
            backend,
            enabled: cfg.enabled,
            default_timeout: Duration::from_secs(cfg.default_timeout_secs.max(1)),
            max_output_bytes: cfg.max_output_bytes,
            allowed,
        })
    }

    /// Disabled facade used when configuration turns the provider off.
    /// Backend methods remain gated by `enabled`.
    pub fn disabled() -> Self {
        Self {
            backend: Box::new(native::NativeBackend::new()),
            enabled: false,
            default_timeout: Duration::from_secs(30),
            max_output_bytes: 16 * 1024,
            allowed: vec![],
        }
    }

    pub async fn prewarm(&self) {
        if self.enabled {
            self.backend.prewarm().await;
        }
    }

    pub async fn acquire(&self, allocation: &str) -> anyhow::Result<()> {
        if !self.enabled {
            anyhow::bail!("sandbox is disabled");
        }
        debug!(
            %allocation,
            backend = self.backend.name(),
            "acquiring sandbox backend allocation"
        );
        self.backend
            .acquire(allocation)
            .await
            .map_err(anyhow::Error::msg)
    }

    pub async fn cleanup(&self, allocation: &str) {
        if self.enabled {
            debug!(
                %allocation,
                backend = self.backend.name(),
                "cleaning up sandbox backend allocation"
            );
            self.backend.cleanup(allocation).await;
        }
    }

    pub async fn shutdown(&self) {
        if self.enabled {
            self.backend.shutdown().await;
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    /// Parse Tool Manager arguments and execute through the selected backend.
    pub async fn exec_result_from_json(&self, allocation: &str, args_json: &str) -> ExecResult {
        self.exec_result_with_cancel(allocation, args_json, CancellationToken::new())
            .await
    }

    pub async fn exec_result_with_cancel(
        &self,
        allocation: &str,
        args_json: &str,
        cancel: CancellationToken,
    ) -> ExecResult {
        if cancel.is_cancelled() {
            return ExecResult::cancelled();
        }
        if !self.enabled {
            return ExecResult::backend_error("sandbox is disabled");
        }
        let args: ExecArguments = match serde_json::from_str(args_json) {
            Ok(v) => v,
            Err(e) => return ExecResult::backend_error(format!("bad args JSON: {e}")),
        };
        let lang_s = &args.language;
        let language = match Language::parse(lang_s) {
            Some(l) => l,
            None => return ExecResult::backend_error(format!("unsupported language: {lang_s}")),
        };
        if !self.allowed.is_empty() && !self.allowed.contains(&language) {
            return ExecResult::backend_error(format!("language not allowed: {lang_s}"));
        }
        let req = ExecRequest {
            language,
            code: args.code,
            stdin: args.stdin,
            timeout: self.default_timeout,
            max_output_bytes: self.max_output_bytes,
            cancel,
        };
        self.backend.execute(allocation, req).await
    }

    /// Parse Tool Manager arguments, execute through the selected backend, and
    /// return the canonical JSON payload placed on the P3 result path.
    pub async fn exec_from_json(&self, allocation: &str, args_json: &str) -> String {
        self.exec_result_from_json(allocation, args_json)
            .await
            .to_tool_json()
    }
}

/// Supervisor-facing handle registry around the backend manager.
///
/// Handles are deliberately opaque to the Gateway. This keeps backend/allocation
/// identity and cleanup authority inside the runtime owner. The HTTP boundary
/// checks each request's scope; the provider serves the Supervisor's one scope.
#[derive(Clone)]
pub struct SandboxProvider {
    manager: Arc<SandboxManager>,
    /// Serialize allocation publication and teardown, never execution or STOP.
    lifecycle: Arc<Mutex<()>>,
    handles: Arc<Mutex<HashMap<String, Arc<Allocation>>>>,
    telemetry: Option<(TelemetryHub, SessionScope)>,
}

struct Allocation {
    id: String,
    state: Mutex<AllocationState>,
}

#[derive(Default)]
struct AllocationState {
    closed: bool,
    // Keep request tombstones for this allocation's lifetime. A late execute
    // must not undo an earlier cancel or repeat a completed side effect.
    requests: HashMap<String, RequestState>,
}

#[derive(Clone)]
enum RequestState {
    Running(Execution),
    Cancelled,
    Finished,
    Unconfirmed,
}

#[derive(Clone)]
struct Execution {
    cancel: CancellationToken,
    done: watch::Receiver<Option<bool>>,
}

impl Execution {
    async fn stopped(mut self) -> bool {
        matches!(
            self.done.wait_for(Option::is_some).await.as_deref(),
            Ok(Some(true))
        )
    }
}

impl Allocation {
    async fn stop(&self) {
        let executions = {
            let mut state = self.state.lock().await;
            state.closed = true;
            state
                .requests
                .values()
                .filter_map(|request| match request {
                    RequestState::Running(run) => Some(run.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for execution in &executions {
            execution.cancel.cancel();
        }
        for execution in executions {
            if !execution.stopped().await {
                warn!(allocation_id = %self.id, "sandbox termination not confirmed during teardown");
            }
        }
    }
}

impl SandboxProvider {
    pub fn new(manager: SandboxManager) -> Self {
        Self {
            manager: Arc::new(manager),
            lifecycle: Arc::new(Mutex::new(())),
            handles: Arc::new(Mutex::new(HashMap::new())),
            telemetry: None,
        }
    }

    /// Emit execution events correlated with the scope this Supervisor serves.
    pub fn with_telemetry(mut self, telemetry: TelemetryHub, scope: SessionScope) -> Self {
        self.telemetry = Some((telemetry, scope));
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.manager.is_enabled()
    }

    pub fn backend_name(&self) -> &'static str {
        self.manager.backend_name()
    }

    pub async fn prewarm(&self) {
        self.manager.prewarm().await;
    }

    pub async fn acquire(&self, allocation_id: &str) -> anyhow::Result<String> {
        let _lifecycle = self.lifecycle.lock().await;
        if !self.is_enabled() {
            anyhow::bail!("sandbox provider is disabled");
        }
        let allocation_uuid = Uuid::parse_str(allocation_id)
            .map_err(|_| anyhow::anyhow!("sandbox allocation_id must be a UUID"))?;
        if allocation_uuid.is_nil() || allocation_uuid.to_string() != allocation_id {
            anyhow::bail!("sandbox allocation_id must be a non-nil canonical UUID");
        }

        if let Some((handle, _)) = self
            .handles
            .lock()
            .await
            .iter()
            .find(|(_, existing)| existing.id == allocation_id)
        {
            debug!(%allocation_id, %handle, "reusing sandbox handle");
            return Ok(handle.clone());
        }

        self.manager.acquire(allocation_id).await?;

        let mut handles = self.handles.lock().await;
        let handle = Uuid::new_v4().to_string();
        handles.insert(
            handle.clone(),
            Arc::new(Allocation {
                id: allocation_id.to_string(),
                state: Mutex::new(AllocationState::default()),
            }),
        );
        info!(
            %allocation_id,
            %handle,
            backend = self.backend_name(),
            "acquired sandbox handle"
        );
        Ok(handle)
    }

    pub async fn execute(&self, handle: &str, request_id: &str, args_json: &str) -> String {
        if request_id.trim().is_empty() {
            return ExecResult::backend_error("sandbox request_id must not be empty")
                .to_tool_json();
        }
        let Some(allocation) = self.handles.lock().await.get(handle).cloned() else {
            return ExecResult::backend_error("unknown or released sandbox handle").to_tool_json();
        };
        let (finish, done) = watch::channel(None);
        let cancel = CancellationToken::new();
        {
            let mut state = allocation.state.lock().await;
            if state.closed {
                return ExecResult::backend_error("sandbox allocation is closing").to_tool_json();
            }
            if let Some(existing) = state.requests.get(request_id) {
                return if matches!(existing, RequestState::Cancelled) {
                    ExecResult::cancelled().to_tool_json()
                } else {
                    ExecResult::backend_error("duplicate sandbox request_id").to_tool_json()
                };
            }
            state.requests.insert(
                request_id.to_string(),
                RequestState::Running(Execution {
                    cancel: cancel.clone(),
                    done,
                }),
            );
        }
        // The Supervisor owns execution even if the HTTP waiter disconnects.
        let provider = self.clone();
        let request_id = request_id.to_string();
        let args_json = args_json.to_string();
        tokio::spawn(async move {
            let result = provider
                .run_execution(&allocation.id, &request_id, &args_json, cancel)
                .await;
            let confirmed = result.backend_error.is_none();
            let terminal = if !confirmed {
                RequestState::Unconfirmed
            } else if result.cancelled {
                RequestState::Cancelled
            } else {
                RequestState::Finished
            };
            allocation
                .state
                .lock()
                .await
                .requests
                .insert(request_id, terminal);
            finish.send_replace(Some(confirmed));
            result.to_tool_json()
        })
        .await
        .unwrap_or_else(|error| {
            ExecResult::backend_error(format!("execution worker failed: {error}")).to_tool_json()
        })
    }

    async fn run_execution(
        &self,
        allocation_id: &str,
        request_id: &str,
        args_json: &str,
        cancel: CancellationToken,
    ) -> ExecResult {
        debug!(
            %allocation_id,
            %request_id,
            backend = self.backend_name(),
            "executing sandbox request"
        );
        let started = std::time::Instant::now();
        let result = self
            .manager
            .exec_result_with_cancel(allocation_id, args_json, cancel)
            .await;
        if let Some((telemetry, scope)) = &self.telemetry {
            let mut correlation = TelemetryCorrelation::for_scope(*scope);
            correlation.allocation_id = Some(allocation_id.to_string());
            correlation.request_id = Some(request_id.to_string());
            telemetry.emit(
                "supervisor",
                "sandbox.exec.completed",
                correlation,
                serde_json::json!({
                    "backend": self.backend_name(),
                    "duration_ms": started.elapsed().as_millis() as u64,
                    "exit_code": result.exit_code,
                    "timed_out": result.timed_out,
                    "cancelled": result.cancelled,
                    "truncated": result.truncated,
                    "stdout_bytes": result.stdout.len(),
                    "stderr_bytes": result.stderr.len(),
                    "error": result.backend_error.as_ref().map(|_| "backend_error"),
                }),
            );
        }
        result
    }

    /// Acknowledge only after an active execution has stopped. Unknown request
    /// IDs become cancellation tombstones, covering cancel-before-execute races.
    pub async fn cancel(&self, handle: &str, request_id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !request_id.trim().is_empty(),
            "sandbox request_id must not be empty"
        );
        let allocation = self
            .handles
            .lock()
            .await
            .get(handle)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown or released sandbox handle"))?;
        let execution = {
            let mut state = allocation.state.lock().await;
            anyhow::ensure!(!state.closed, "sandbox allocation is closing");
            match state
                .requests
                .entry(request_id.to_string())
                .or_insert(RequestState::Cancelled)
            {
                RequestState::Running(run) => run.clone(),
                RequestState::Finished | RequestState::Cancelled => return Ok(()),
                RequestState::Unconfirmed => anyhow::bail!("execution termination unconfirmed"),
            }
        };
        execution.cancel.cancel();
        anyhow::ensure!(
            execution.stopped().await,
            "execution termination unconfirmed"
        );
        Ok(())
    }

    pub async fn release(&self, handle: &str) -> anyhow::Result<()> {
        let provider = self.clone();
        let handle = handle.to_owned();
        tokio::spawn(async move { provider.release_inner(&handle).await }).await?
    }

    async fn release_inner(&self, handle: &str) -> anyhow::Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        let Some(allocation) = self.handles.lock().await.remove(handle) else {
            anyhow::bail!("unknown or released sandbox handle");
        };
        allocation.stop().await;
        let allocation_id = &allocation.id;
        self.manager.cleanup(allocation_id).await;
        info!(%allocation_id, %handle, "released sandbox handle");
        Ok(())
    }

    pub async fn cleanup_allocations(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        let allocations = {
            let mut handles = self.handles.lock().await;
            handles
                .drain()
                .map(|(_, allocation)| allocation)
                .collect::<Vec<_>>()
        };
        for allocation in allocations {
            allocation.stop().await;
            self.manager.cleanup(&allocation.id).await;
        }
    }

    pub async fn shutdown(&self) {
        self.cleanup_allocations().await;
        self.manager.shutdown().await;
    }
}

// ──────────────────────────────────────────
// Shared execution primitives (used by native / bubblewrap / docker)
// ──────────────────────────────────────────

pub(crate) fn sanitize_allocation(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Unique hidden runner-script filename for a single execution. Concurrent
/// `sandbox_exec` calls in the same allocation share a scratch dir, so a fixed
/// name would race; only this transient script is per-exec — files the user's
/// code creates still persist across calls.
pub(crate) fn script_name(ext: &str) -> String {
    format!(".kaguya-run-{}.{}", Uuid::new_v4(), ext)
}

/// Read a pipe to EOF, retaining at most `cap` bytes. Keeps draining past the
/// cap so the child never blocks on a full pipe.
pub(crate) async fn read_capped<R: AsyncReadExt + Unpin>(r: &mut R, cap: usize) -> (String, bool) {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match r.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}

/// Drive an already-spawned child: feed `program_stdin` (or close to EOF),
/// concurrently capture stdout/stderr, enforce `timeout`, tree-kill on expiry.
pub(crate) async fn run_spawned(
    mut child: Child,
    program_stdin: Option<String>,
    timeout: Duration,
    cap: usize,
    cancel: CancellationToken,
    on_exit: impl FnOnce(),
) -> ExecResult {
    let stdin = child.stdin.take();
    let stdin_task = tokio::spawn(async move {
        if let (Some(input), Some(mut stdin)) = (program_stdin, stdin) {
            let _ = stdin.write_all(input.as_bytes()).await;
        } // dropped → EOF
    });

    let mut so = child.stdout.take();
    let mut se = child.stderr.take();
    let out_task = tokio::spawn(async move {
        match so {
            Some(ref mut s) => read_capped(s, cap).await,
            None => (String::new(), false),
        }
    });
    let err_task = tokio::spawn(async move {
        match se {
            Some(ref mut s) => read_capped(s, cap).await,
            None => (String::new(), false),
        }
    });

    let mut timed_out = false;
    let mut backend_error = None;
    let mut cancelled = false;
    let wait_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => { cancelled = true; None },
        result = tokio::time::timeout(timeout, child.wait()) => Some(result),
    };
    let exit_code = match wait_result {
        None => {
            kill_tree(&mut child).await;
            if !matches!(
                tokio::time::timeout(SANDBOX_CLEANUP_GRACE, child.wait()).await,
                Ok(Ok(_))
            ) {
                backend_error = Some("sandbox child termination unconfirmed".into());
                cancelled = false;
            }
            -1
        }
        Some(Ok(Ok(status))) => status.code().unwrap_or(-1),
        Some(Ok(Err(e))) => {
            backend_error = Some(format!("wait failed: {e}"));
            kill_tree(&mut child).await;
            -1
        }
        Some(Err(_)) => {
            timed_out = true;
            kill_tree(&mut child).await;
            let _ = tokio::time::timeout(SANDBOX_CLEANUP_GRACE, child.wait()).await;
            -1
        }
    };
    stdin_task.abort();
    let _ = stdin_task.await;
    // Resource owners can close a job before draining pipes held by descendants.
    on_exit();

    let (out, ot) = collect_reader_task(out_task).await;
    let (err, et) = collect_reader_task(err_task).await;
    ExecResult {
        stdout: out,
        stderr: err,
        exit_code,
        timed_out,
        cancelled,
        truncated: ot || et,
        backend_error,
    }
}

async fn collect_reader_task(mut task: JoinHandle<(String, bool)>) -> (String, bool) {
    match tokio::time::timeout(SANDBOX_CLEANUP_GRACE, &mut task).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => (String::new(), false),
        Err(_) => {
            task.abort();
            (String::new(), true)
        }
    }
}

/// Place a child in a fresh Unix process group so timeout cleanup can signal
/// every descendant that inherited the group. No-op on Windows.
pub(crate) fn configure_process_group(_cmd: &mut Command) {
    #[cfg(unix)]
    {
        _cmd.process_group(0);
    }
}

/// Kill the child and (best-effort) its descendants.
pub(crate) async fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        if let Some(pid) = child.id() {
            // taskkill /T walks the parent-child tree by PID — no process
            // group needed, dependency-free.
            let mut command = Command::new("taskkill");
            command
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if matches!(
                tokio::time::timeout(SANDBOX_CLEANUP_GRACE, command.status()).await,
                Ok(Ok(status)) if status.success()
            ) {
                return;
            }
        }
    }
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            let pgid = pid as libc::pid_t;
            let rc = unsafe { libc::kill(-pgid, libc::SIGKILL) };
            if rc == 0 {
                return;
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return;
            }
            warn!(pid, %error, "failed to signal sandbox process group; falling back to child kill");
        }
    }
    let _ = child.start_kill();
}
