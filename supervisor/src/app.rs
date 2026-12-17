//! Application-level process orchestration.
//!
//! [`SupervisorApp`] is the top-level owner of the Kaguya process graph. It
//! starts, monitors, and restarts managed processes according to their
//! [`RestartPolicy`], polls external process health endpoints, and exposes a
//! status API consumed by the dev console.
//!
//! Key behaviours:
//! - Eager processes are launched in dependency order on [`start_app`](SupervisorApp::start_app).
//! - A sliding-window restart limit (`max_restarts` / `restart_window_secs`)
//!   prevents infinite crash loops — exhausted processes enter `Errored` and
//!   stop restarting until manually started again.
//! - Gateway shutdown uses a two-phase drain: gRPC graceful shutdown request,
//!   then SIGTERM after a timeout.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sysinfo::{Pid, ProcessesToUpdate, System};
use tokio::sync::{mpsc, Mutex};

use crate::config::{
    derive_http_and_ws_targets, display_name, EnvValueSpec, LaunchMode, ProcessSpec,
    ResolvedCommand, ResolvedDeployment, ResolvedRuntimeConfig, RestartPolicy, RuntimeConfig,
};
use crate::gateway;
use crate::logs::LogStore;
use crate::process::{
    start_managed_process, stop_managed_process, ManagedProcess, ManagedProcessLogLine,
    ManagedProcessSnapshot, ManagedProcessStatus,
};
use crate::sandbox::{SandboxManager, SandboxProvider};
use crate::telemetry::{TelemetryCorrelation, TelemetryHub};
use kaguya_protocol::session_scope::SessionScope;
use std::path::PathBuf;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const GATEWAY_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const MONITOR_INTERVAL: Duration = Duration::from_millis(250);
const RESOURCE_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const RESTART_BASE_DELAY: Duration = Duration::from_millis(500);
const RESTART_MAX_DELAY: Duration = Duration::from_secs(5);
const STATUS_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
static RESOURCE_SAMPLE_ID: AtomicU64 = AtomicU64::new(1);

/// Top-level process orchestrator.
///
/// Owns the full process graph and exposes start/stop/restart operations for
/// individual processes and the application as a whole. Cloneable — shared
/// between the HTTP server and the monitor loop.
#[derive(Clone)]
pub struct SupervisorApp {
    inner: std::sync::Arc<Mutex<SupervisorInner>>,
    logs: LogStore,
    log_tx: mpsc::UnboundedSender<ManagedProcessLogLine>,
    http: reqwest::Client,
    sandbox: SandboxProvider,
    telemetry: TelemetryHub,
    scope: SessionScope,
}

struct SupervisorInner {
    config: RuntimeConfig,
    base_dir: PathBuf,
    gateway_http_target: Option<String>,
    processes: BTreeMap<String, RuntimeProcessState>,
    restart_disabled: bool,
}

struct RuntimeProcessState {
    spec: ProcessSpec,
    launch_command: Option<ResolvedCommand>,
    env: BTreeMap<String, String>,
    stdin_payload: Option<Vec<u8>>,
    process: Option<ManagedProcess>,
    started_at: Option<Instant>,
    manual_stopped: bool,
    next_restart_at: Option<Instant>,
    last_exit_code: Option<i32>,
    external_status: Option<ProcessStatus>,
    last_health_check: Option<Instant>,
    restart_timestamps: Vec<Instant>,
    restart_exhausted: bool,
}

struct ProcessResourceTarget {
    name: String,
    label: String,
    pid: u32,
    status: ProcessStatus,
    uptime_secs: Option<u64>,
    restart_count: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppLifecycleState {
    Stopped,
    Running,
    Degraded,
    Stopping,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppStatusResponse {
    pub state: AppLifecycleState,
    pub processes: Vec<ProcessInfo>,
    pub gateway: Option<GatewayStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessInfo {
    pub name: String,
    pub label: String,
    pub managed: bool,
    pub status: ProcessStatus,
    pub pid: Option<u32>,
    pub uptime_secs: Option<u64>,
    pub exit_code: Option<i32>,
    pub restart_policy: RestartPolicy,
    pub restart_count: u64,
    pub restart_exhausted: bool,
    pub blocked_by: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<RuntimeChildInfo>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessStatus {
    Stopped,
    Starting,
    Running,
    Errored,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeChildInfo {
    pub name: String,
    pub label: String,
    pub kind: String,
    pub status: ProcessStatus,
    pub readiness: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GatewayStatus {
    pub lifecycle: GatewayLifecycleStatus,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GatewayLifecycleStatus {
    pub task_count: usize,
    pub connections: Vec<GatewayConnectionStatus>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GatewayConnectionStatus {
    pub name: String,
    pub readiness: String,
}

impl SupervisorApp {
    fn from_parts(
        config: RuntimeConfig,
        base_dir: PathBuf,
        gateway_http_target: Option<String>,
        processes: BTreeMap<String, RuntimeProcessState>,
        scope: SessionScope,
    ) -> anyhow::Result<Self> {
        let manager = SandboxManager::from_config(&config.sandbox)?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(STATUS_REQUEST_TIMEOUT)
            .build()?;
        let logs = LogStore::new();
        let telemetry = TelemetryHub::new();
        let (log_tx, mut log_rx) = mpsc::unbounded_channel::<ManagedProcessLogLine>();
        let log_store = logs.clone();
        tokio::spawn(async move {
            while let Some(line) = log_rx.recv().await {
                log_store.push_process_log(line);
            }
        });
        let sandbox = SandboxProvider::new(manager).with_telemetry(telemetry.clone(), scope);

        Ok(Self {
            inner: std::sync::Arc::new(Mutex::new(SupervisorInner {
                config,
                base_dir,
                gateway_http_target,
                processes,
                restart_disabled: false,
            })),
            logs,
            log_tx,
            http,
            sandbox,
            telemetry,
            scope,
        })
    }

    /// Construct from a pinned [`ResolvedDeployment`] snapshot. Child restarts reuse
    /// the pinned startup payloads and commands without re-reading disk configuration.
    pub fn from_deployment(resolved: ResolvedDeployment) -> anyhow::Result<Self> {
        let processes = resolved
            .processes
            .into_iter()
            .map(|(id, proc_entry)| {
                (
                    id,
                    RuntimeProcessState {
                        spec: proc_entry.spec,
                        launch_command: proc_entry.launch_command,
                        env: proc_entry.env,
                        stdin_payload: proc_entry.stdin_payload,
                        process: None,
                        started_at: None,
                        manual_stopped: false,
                        next_restart_at: None,
                        last_exit_code: None,
                        external_status: None,
                        last_health_check: None,
                        restart_timestamps: Vec::new(),
                        restart_exhausted: false,
                    },
                )
            })
            .collect();
        Self::from_parts(
            resolved.config,
            resolved.base_dir,
            resolved.gateway_http_target,
            processes,
            resolved.scope,
        )
    }

    /// Construct directly from a [`ResolvedRuntimeConfig`] and [`SessionScope`] (used in tests).
    pub fn new(resolved: ResolvedRuntimeConfig, scope: SessionScope) -> anyhow::Result<Self> {
        let gateway_http_target = resolved
            .config
            .processes
            .get("gateway")
            .filter(|spec| spec.enabled)
            .and_then(|spec| spec.endpoints.get("websocket"))
            .map(|endpoint| derive_http_and_ws_targets(endpoint).map(|(http, _)| http))
            .transpose()?;
        let processes = resolved
            .config
            .processes
            .iter()
            .map(|(id, spec)| {
                let env = spec
                    .env
                    .iter()
                    .filter_map(|(k, v)| match v {
                        EnvValueSpec::Literal(val) => Some((k.clone(), val.clone())),
                        EnvValueSpec::EnvRef(_) => None,
                    })
                    .collect();
                (
                    id.clone(),
                    RuntimeProcessState {
                        spec: spec.clone(),
                        launch_command: None,
                        env,
                        stdin_payload: None,
                        process: None,
                        started_at: None,
                        manual_stopped: false,
                        next_restart_at: None,
                        last_exit_code: None,
                        external_status: None,
                        last_health_check: None,
                        restart_timestamps: Vec::new(),
                        restart_exhausted: false,
                    },
                )
            })
            .collect();
        Self::from_parts(
            resolved.config,
            resolved.base_dir,
            gateway_http_target,
            processes,
            scope,
        )
    }

    pub fn scope(&self) -> SessionScope {
        self.scope
    }

    /// Check a request's instance/session pair at the HTTP boundary.
    pub fn require_scope(&self, instance_id: &str, session_id: &str) -> anyhow::Result<()> {
        if SessionScope::parse(instance_id, session_id)? != self.scope {
            anyhow::bail!("Supervisor serves a different instance/session");
        }
        Ok(())
    }

    pub fn logs(&self) -> LogStore {
        self.logs.clone()
    }

    pub fn telemetry(&self) -> TelemetryHub {
        self.telemetry.clone()
    }

    pub fn start_monitor(&self) {
        let app = self.clone();
        tokio::spawn(async move {
            loop {
                app.enforce_restart_policy().await;
                tokio::time::sleep(MONITOR_INTERVAL).await;
            }
        });
        let app = self.clone();
        tokio::spawn(async move {
            let mut system = System::new();
            loop {
                app.emit_process_resource_samples(&mut system).await;
                tokio::time::sleep(RESOURCE_SAMPLE_INTERVAL).await;
            }
        });
    }

    pub async fn start_app(&self) -> anyhow::Result<()> {
        let names = {
            let inner = self.inner.lock().await;
            inner
                .processes
                .iter()
                .filter(|(_, state)| state.spec.is_eager_managed())
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        };

        for name in names {
            self.start_process(&name).await?;
        }
        Ok(())
    }

    pub async fn shutdown_app(&self) -> anyhow::Result<()> {
        {
            let mut inner = self.inner.lock().await;
            inner.restart_disabled = true;
        }
        self.logs.push(
            "supervisor",
            "stdout",
            "[supervisor] app shutdown requested",
        );

        self.request_gateway_drain().await;

        let names = {
            let inner = self.inner.lock().await;
            inner.processes.keys().cloned().collect::<Vec<_>>()
        };

        for name in names {
            let _ = self.stop_process(&name).await;
        }
        self.sandbox.shutdown().await;
        Ok(())
    }

    pub fn sandbox_enabled(&self) -> bool {
        self.sandbox.is_enabled()
    }

    pub fn sandbox_backend(&self) -> &'static str {
        self.sandbox.backend_name()
    }

    pub async fn prewarm_sandbox(&self) {
        self.sandbox.prewarm().await;
    }

    pub async fn acquire_sandbox(&self, allocation_id: &str) -> anyhow::Result<String> {
        self.sandbox.acquire(allocation_id).await
    }

    pub async fn execute_in_sandbox(
        &self,
        handle: &str,
        request_id: &str,
        args_json: &str,
    ) -> String {
        self.sandbox.execute(handle, request_id, args_json).await
    }

    pub async fn release_sandbox(&self, handle: &str) -> anyhow::Result<()> {
        self.sandbox.release(handle).await
    }

    pub async fn cancel_sandbox_execution(
        &self,
        handle: &str,
        request_id: &str,
    ) -> anyhow::Result<()> {
        self.sandbox.cancel(handle, request_id).await
    }

    pub async fn start_process(&self, name: &str) -> anyhow::Result<()> {
        // A crashed Gateway cannot release its opaque handles. Clear stale
        // session resources before every initial start or restart.
        if name == "gateway" {
            self.sandbox.cleanup_allocations().await;
        }
        let mut inner = self.inner.lock().await;
        inner.restart_disabled = false;
        let base_dir = inner.base_dir.clone();
        let Some(state) = inner.processes.get_mut(name) else {
            anyhow::bail!("unknown process: {name}");
        };
        if !state.spec.enabled {
            anyhow::bail!("process disabled: {name}");
        }
        if state.spec.launch == LaunchMode::External {
            anyhow::bail!("process is external: {name}");
        }

        if let Some(process) = &mut state.process {
            let snapshot = process.refresh_snapshot();
            if snapshot.status == ManagedProcessStatus::Running {
                anyhow::bail!("{name} already running");
            }
        }

        let spec = state
            .spec
            .process_spec(
                name,
                &base_dir,
                state.launch_command.clone(),
                Some(state.env.clone()),
                state.stdin_payload.clone(),
            )?
            .with_log_sink(Some(self.log_tx.clone()));
        let process = start_managed_process(spec)?;
        let pid = process.pid();
        state.process = Some(process);
        state.started_at = Some(Instant::now());
        state.manual_stopped = false;
        state.next_restart_at = None;
        state.last_exit_code = None;
        state.restart_exhausted = false;
        state.restart_timestamps.clear();
        self.logs
            .push(name, "stdout", format!("[supervisor] started PID {pid:?}"));
        Ok(())
    }

    pub async fn stop_process(&self, name: &str) -> anyhow::Result<()> {
        let process = {
            let mut inner = self.inner.lock().await;
            let Some(state) = inner.processes.get_mut(name) else {
                anyhow::bail!("unknown process: {name}");
            };
            state.manual_stopped = true;
            state.next_restart_at = None;
            state.started_at = None;
            state.process.take()
        };

        if let Some(process) = process {
            self.logs
                .push(name, "stdout", "[supervisor] stopping process");
            stop_managed_process(process, SHUTDOWN_GRACE).await;
        }
        Ok(())
    }

    pub async fn restart_process(&self, name: &str) -> anyhow::Result<()> {
        self.stop_process(name).await?;
        self.start_process(name).await
    }

    pub async fn status(&self) -> AppStatusResponse {
        let gateway = self.fetch_gateway_status().await;
        let external_health = self.external_health().await;
        let mut inner = self.inner.lock().await;
        let mut processes = Vec::new();
        let statuses = collect_process_statuses(&mut inner.processes, &external_health);

        for (name, state) in inner.processes.iter_mut() {
            processes.push(process_info(
                name,
                state,
                gateway.as_ref(),
                external_health.get(name).copied(),
                &statuses,
            ));
        }

        AppStatusResponse {
            state: app_state(&processes, inner.restart_disabled),
            processes,
            gateway,
        }
    }

    pub async fn process_status(&self) -> Vec<ProcessInfo> {
        self.status().await.processes
    }

    async fn enforce_restart_policy(&self) {
        let mut inner = self.inner.lock().await;
        if inner.restart_disabled {
            return;
        }

        let now = Instant::now();
        for (name, state) in inner.processes.iter_mut() {
            let Some(process) = &mut state.process else {
                continue;
            };

            let snapshot = process.refresh_snapshot();
            if snapshot.status == ManagedProcessStatus::Running {
                state.next_restart_at = None;
                continue;
            }

            state.last_exit_code = snapshot.exit_code;
            if state.manual_stopped
                || state.restart_exhausted
                || !should_restart(state.spec.restart, &snapshot)
            {
                continue;
            }

            let next_restart_at = state
                .next_restart_at
                .get_or_insert_with(|| now + restart_delay(snapshot.restart_count));
            if now < *next_restart_at {
                continue;
            }

            if let Some(max_restarts) = state.spec.max_restarts {
                let window = Duration::from_secs(state.spec.restart_window_secs.unwrap_or(300));
                state
                    .restart_timestamps
                    .retain(|t| now.duration_since(*t) < window);
                state.restart_timestamps.push(now);
                if state.restart_timestamps.len() as u32 > max_restarts {
                    state.restart_exhausted = true;
                    self.logs.push(
                        name,
                        "stderr",
                        format!(
                            "[supervisor] restart exhaustion: {} restarts in {}s, suppressing further restarts",
                            state.restart_timestamps.len(),
                            window.as_secs(),
                        ),
                    );
                    continue;
                }
            }

            process.apply_restart_policy();
            let restarted = process.refresh_snapshot();
            if restarted.status == ManagedProcessStatus::Running {
                state.started_at = Some(now);
                state.next_restart_at = None;
                self.logs.push(
                    name,
                    "stderr",
                    format!(
                        "[supervisor] restarted process count={}",
                        restarted.restart_count
                    ),
                );
            } else {
                state.next_restart_at = Some(now + restart_delay(restarted.restart_count));
            }
        }
    }

    async fn emit_process_resource_samples(&self, system: &mut System) {
        let targets = self.process_resource_targets().await;
        if targets.is_empty() {
            return;
        }
        let pids = targets
            .iter()
            .map(|target| Pid::from_u32(target.pid))
            .collect::<Vec<_>>();
        system.refresh_processes(ProcessesToUpdate::Some(&pids), true);
        let sample_id = RESOURCE_SAMPLE_ID.fetch_add(1, Ordering::SeqCst);
        let mut samples = Vec::new();
        for target in targets {
            let Some(process) = system.process(Pid::from_u32(target.pid)) else {
                continue;
            };
            samples.push(serde_json::json!({
                "sample_id": sample_id,
                "process": target.name,
                "label": target.label,
                "pid": target.pid,
                "status": target.status,
                "uptime_secs": target.uptime_secs,
                "restart_count": target.restart_count,
                "cpu_percent": process.cpu_usage() as f64,
                "rss_bytes": process.memory(),
                "virtual_memory_bytes": process.virtual_memory(),
            }));
        }
        for fields in samples {
            self.telemetry.emit(
                "supervisor",
                "process.resource.sample",
                TelemetryCorrelation::for_scope(self.scope),
                fields,
            );
        }
    }

    async fn process_resource_targets(&self) -> Vec<ProcessResourceTarget> {
        let mut inner = self.inner.lock().await;
        let mut targets = Vec::new();
        for (name, state) in inner.processes.iter_mut() {
            let Some(process) = &mut state.process else {
                continue;
            };
            let snapshot = process.refresh_snapshot();
            if snapshot.status != ManagedProcessStatus::Running {
                continue;
            }
            let Some(pid) = snapshot.pid else {
                continue;
            };
            targets.push(ProcessResourceTarget {
                name: name.clone(),
                label: state.spec.label(name),
                pid,
                status: ProcessStatus::Running,
                uptime_secs: state.started_at.map(|started| started.elapsed().as_secs()),
                restart_count: snapshot.restart_count,
            });
        }
        targets
    }

    async fn request_gateway_drain(&self) {
        let endpoint = {
            let mut inner = self.inner.lock().await;
            let Some(gateway_state) = inner.processes.get_mut("gateway") else {
                return;
            };
            let Some(process) = gateway_state.process.as_mut() else {
                return;
            };
            if process.refresh_snapshot().status != ManagedProcessStatus::Running {
                return;
            }
            inner.config.gateway_grpc_endpoint().map(str::to_string)
        };
        let Some(endpoint) = endpoint else {
            return;
        };

        match gateway::request_gateway_shutdown(&endpoint, self.scope, GATEWAY_DRAIN_TIMEOUT).await
        {
            Ok(()) => self.logs.push(
                "gateway",
                "stdout",
                "[supervisor] requested Gateway graceful shutdown",
            ),
            Err(e) => self.logs.push(
                "gateway",
                "stderr",
                format!("[supervisor] Gateway graceful shutdown unavailable: {e}"),
            ),
        }

        let mut gateway_process = {
            let mut inner = self.inner.lock().await;
            let Some(state) = inner.processes.get_mut("gateway") else {
                return;
            };
            state.process.take()
        };

        if let Some(process) = &mut gateway_process {
            if let Ok(Some(status)) = process.wait_for_exit(GATEWAY_DRAIN_TIMEOUT).await {
                let mut inner = self.inner.lock().await;
                if let Some(state) = inner.processes.get_mut("gateway") {
                    state.last_exit_code = status.code();
                }
                return;
            }
        }

        if let Some(process) = gateway_process {
            stop_managed_process(process, SHUTDOWN_GRACE).await;
        }
    }

    async fn fetch_gateway_status(&self) -> Option<GatewayStatus> {
        let endpoint = {
            let inner = self.inner.lock().await;
            inner.gateway_http_target.clone()
        }?;

        let url = format!("{}/runtime/status", endpoint.trim_end_matches('/'));
        let response = self.http.get(url).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<GatewayStatus>().await.ok()
    }

    async fn external_health(&self) -> BTreeMap<String, ProcessStatus> {
        let mut statuses = BTreeMap::new();
        let checks = {
            let mut inner = self.inner.lock().await;
            let now = Instant::now();
            inner
                .processes
                .iter_mut()
                .filter_map(|(name, state)| {
                    if state.spec.launch != LaunchMode::External {
                        return None;
                    }
                    if let Some(status) = state.external_status {
                        statuses.insert(name.clone(), status);
                    }
                    let url = state.spec.health_url.clone()?;
                    let due = state
                        .last_health_check
                        .map(|last| now.duration_since(last) >= state.spec.poll_interval())
                        .unwrap_or(true);
                    if !due {
                        return None;
                    }
                    state.last_health_check = Some(now);
                    Some((name.clone(), url))
                })
                .collect::<Vec<_>>()
        };

        let mut updates = BTreeMap::new();
        for (name, url) in checks {
            let status =
                match tokio::time::timeout(Duration::from_secs(3), self.http.get(url).send()).await
                {
                    Ok(Ok(response)) if response.status().is_success() => ProcessStatus::Running,
                    Ok(Ok(_)) => ProcessStatus::Errored,
                    _ => ProcessStatus::Stopped,
                };
            updates.insert(name, status);
        }

        if !updates.is_empty() {
            let mut inner = self.inner.lock().await;
            for (name, status) in &updates {
                if let Some(state) = inner.processes.get_mut(name) {
                    state.external_status = Some(*status);
                }
                statuses.insert(name.clone(), *status);
            }
        }
        statuses
    }
}

fn process_info(
    name: &str,
    state: &mut RuntimeProcessState,
    gateway: Option<&GatewayStatus>,
    external_status: Option<ProcessStatus>,
    statuses: &BTreeMap<String, ProcessStatus>,
) -> ProcessInfo {
    let managed = state.spec.launch != LaunchMode::External;
    let mut status = ProcessStatus::Stopped;
    let mut pid = None;
    let mut exit_code = state.last_exit_code;
    let mut restart_count = 0;

    if let Some(process) = &mut state.process {
        let snapshot = process.refresh_snapshot();
        pid = snapshot.pid;
        exit_code = snapshot.exit_code.or(exit_code);
        restart_count = snapshot.restart_count;
        status = match snapshot.status {
            ManagedProcessStatus::Running => ProcessStatus::Running,
            ManagedProcessStatus::Exited => ProcessStatus::Stopped,
            ManagedProcessStatus::Failed => ProcessStatus::Errored,
        };
    } else if state.spec.launch == LaunchMode::External {
        status = external_status.unwrap_or(ProcessStatus::Stopped);
    }

    if state.restart_exhausted && status != ProcessStatus::Running {
        status = ProcessStatus::Errored;
    }

    ProcessInfo {
        name: name.to_string(),
        label: state.spec.label(name),
        managed,
        status,
        pid,
        uptime_secs: state
            .started_at
            .filter(|_| status == ProcessStatus::Running)
            .map(|started| started.elapsed().as_secs()),
        exit_code,
        restart_policy: state.spec.restart,
        restart_count,
        restart_exhausted: state.restart_exhausted,
        blocked_by: blocked_dependencies(&state.spec, statuses),
        children: capability_children(&state.spec, gateway, status),
    }
}

fn collect_process_statuses(
    processes: &mut BTreeMap<String, RuntimeProcessState>,
    external_health: &BTreeMap<String, ProcessStatus>,
) -> BTreeMap<String, ProcessStatus> {
    processes
        .iter_mut()
        .map(|(name, state)| {
            let status = observed_process_status(state, external_health.get(name).copied());
            (name.clone(), status)
        })
        .collect()
}

fn observed_process_status(
    state: &mut RuntimeProcessState,
    external_status: Option<ProcessStatus>,
) -> ProcessStatus {
    if let Some(process) = &mut state.process {
        let snapshot = process.refresh_snapshot();
        state.last_exit_code = snapshot.exit_code.or(state.last_exit_code);
        return match snapshot.status {
            ManagedProcessStatus::Running => ProcessStatus::Running,
            ManagedProcessStatus::Exited => ProcessStatus::Stopped,
            ManagedProcessStatus::Failed => ProcessStatus::Errored,
        };
    }

    if state.spec.launch == LaunchMode::External {
        return external_status.unwrap_or(ProcessStatus::Stopped);
    }

    ProcessStatus::Stopped
}

fn blocked_dependencies(
    spec: &ProcessSpec,
    statuses: &BTreeMap<String, ProcessStatus>,
) -> Vec<String> {
    spec.depends_on
        .iter()
        .filter(|dependency| statuses.get(dependency.as_str()) != Some(&ProcessStatus::Running))
        .cloned()
        .collect()
}

fn capability_children(
    spec: &ProcessSpec,
    gateway: Option<&GatewayStatus>,
    parent_status: ProcessStatus,
) -> Vec<RuntimeChildInfo> {
    let Some(gateway) = gateway else {
        return Vec::new();
    };
    gateway
        .lifecycle
        .connections
        .iter()
        .filter(|connection| {
            spec.provides
                .iter()
                .any(|capability| capability == &connection.name)
        })
        .map(|connection| RuntimeChildInfo {
            name: connection.name.clone(),
            label: display_name(&connection.name),
            kind: "connection".to_string(),
            status: if parent_status == ProcessStatus::Running {
                process_status_from_readiness(&connection.readiness)
            } else {
                ProcessStatus::Stopped
            },
            readiness: Some(if parent_status == ProcessStatus::Running {
                connection.readiness.clone()
            } else {
                "stopped".to_string()
            }),
        })
        .collect()
}

fn process_status_from_readiness(readiness: &str) -> ProcessStatus {
    match readiness {
        "ready" => ProcessStatus::Running,
        "starting" => ProcessStatus::Starting,
        "degraded" => ProcessStatus::Errored,
        _ => ProcessStatus::Stopped,
    }
}

fn app_state(processes: &[ProcessInfo], stopping: bool) -> AppLifecycleState {
    if stopping
        && processes
            .iter()
            .any(|process| process.managed && process.status == ProcessStatus::Running)
    {
        return AppLifecycleState::Stopping;
    }
    if processes
        .iter()
        .any(|process| process.managed && process.status == ProcessStatus::Errored)
    {
        return AppLifecycleState::Degraded;
    }
    if processes
        .iter()
        .any(|process| process.managed && process.status == ProcessStatus::Running)
    {
        return AppLifecycleState::Running;
    }
    AppLifecycleState::Stopped
}

fn should_restart(policy: RestartPolicy, snapshot: &ManagedProcessSnapshot) -> bool {
    match policy {
        RestartPolicy::Never => false,
        RestartPolicy::OnFailure => snapshot.status == ManagedProcessStatus::Failed,
        RestartPolicy::KeepAlive => snapshot.status != ManagedProcessStatus::Running,
    }
}

fn restart_delay(restart_count: u64) -> Duration {
    let multiplier = 2_u32.saturating_pow(restart_count.min(4) as u32);
    (RESTART_BASE_DELAY * multiplier).min(RESTART_MAX_DELAY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Criticality, SandboxConfig};
    use axum::{routing::get, Router};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn test_scope() -> SessionScope {
        SessionScope::parse(
            "01234567-89ab-4cde-8fab-0123456789ab",
            "fedcba98-7654-4321-8fed-cba987654321",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn request_scope_must_match_the_served_scope() {
        let app = test_app_with_processes(BTreeMap::new());
        let scope = app.scope();
        let (instance, session) = (
            scope.instance_id().to_string(),
            scope.session_id().to_string(),
        );
        assert!(app.require_scope(&instance, &session).is_ok());
        assert!(app
            .require_scope(&instance, &uuid::Uuid::new_v4().to_string())
            .is_err());
        assert!(app.require_scope("invalid", &session).is_err());
    }

    #[tokio::test]
    async fn pinned_snapshot_restarts_with_initial_startup_payload() {
        use crate::config::resolve_deployment_from_selection;
        use crate::deployment::DeploymentSelection;
        let root =
            std::env::temp_dir().join(format!("kaguya-pinned-restart-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let instance_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let instance_dir = root.join("data/instances").join(&instance_id);
        std::fs::create_dir_all(&instance_dir).unwrap();
        std::fs::write(
            instance_dir.join("instance.toml"),
            format!(
                "schema_version = 1\ninstance_id = '{instance_id}'\ndefault_session_id = '{session_id}'\n"
            ),
        )
        .unwrap();
        std::fs::write(instance_dir.join("SOUL.md"), "soul").unwrap();
        std::fs::write(instance_dir.join("IDENTITY.md"), "identity").unwrap();
        std::fs::write(
            root.join("gateway.toml"),
            "[history]\nmax_recent_messages = 10\n",
        )
        .unwrap();
        let runtime = root.join("kaguya.runtime.toml");
        let cmd_toml = if cfg!(windows) {
            r#"
            program = "powershell"
            args = ["-NoProfile", "-Command", "$in=[Console]::In.ReadToEnd(); Write-Output $in; Start-Sleep -Seconds 5"]
            "#
        } else {
            r#"
            program = "sh"
            args = ["-c", "cat; sleep 5"]
            "#
        };
        std::fs::write(
            &runtime,
            format!(
                r#"
                profile = "app"
                gateway_settings = "gateway.toml"
                supervisor_addr = "127.0.0.1:3001"
                [paths]
                mode = "portable"
                portable_root = "data"
                [instance]
                manifest = "instances/{instance_id}/instance.toml"
                [sandbox]
                enabled = false
                [profiles.app.processes.gateway]
                launch = "eager"
                criticality = "required"
                [profiles.app.processes.gateway.command]
                {cmd_toml}
                [profiles.app.processes.gateway.bind]
                websocket = "127.0.0.1:18080"
                grpc = "0.0.0.0:15051"
                [profiles.app.processes.gateway.endpoints]
                websocket = "http://127.0.0.1:18080"
                grpc = "http://127.0.0.1:15051"
                "#
            ),
        )
        .unwrap();

        let selection = DeploymentSelection::load(&runtime, None).unwrap();
        let resolved = resolve_deployment_from_selection(selection, vec![]).unwrap();
        let app = SupervisorApp::from_deployment(resolved).unwrap();
        {
            let mut inner = app.inner.lock().await;
            let state = inner.processes.get_mut("gateway").unwrap();
            // Replace launch_command with a direct echo-stdin probe while preserving the pinned stdin_payload.
            state.launch_command = Some(if cfg!(windows) {
                ResolvedCommand {
                    program: "powershell".into(),
                    args: vec![
                        "-NoProfile".into(),
                        "-Command".into(),
                        "$in=[Console]::In.ReadToEnd(); Write-Output \"PINNED=$in\"".into(),
                    ],
                    shell: false,
                }
            } else {
                ResolvedCommand {
                    program: "sh".into(),
                    args: vec![
                        "-c".into(),
                        "in=$(cat); printf 'PINNED=%s\\n' \"$in\"".into(),
                    ],
                    shell: false,
                }
            });
        }

        // Mutate the runtime file on disk; Supervisor must still launch and restart with the pinned snapshot.
        std::fs::write(&runtime, "corrupted = true\n").unwrap();

        let wait_for_pinned = |expected: usize| {
            let app = app.clone();
            let instance_id = instance_id.clone();
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                let mut count = 0;
                while tokio::time::Instant::now() < deadline {
                    count = app
                        .logs()
                        .since(0)
                        .iter()
                        .filter(|entry| {
                            entry.line.contains("PINNED=") && entry.line.contains(&instance_id)
                        })
                        .count();
                    if count >= expected {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                count
            }
        };

        app.start_process("gateway").await.unwrap();
        let first_count = wait_for_pinned(1).await;
        assert!(
            first_count >= 1,
            "expected pinned stdin payload on initial start, saw {first_count}"
        );

        app.restart_process("gateway").await.unwrap();
        let pinned_count = wait_for_pinned(2).await;
        let _ = app.stop_process("gateway").await;
        assert!(
            pinned_count >= 2,
            "expected pinned stdin payload on both starts, saw {pinned_count}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn resource_samples_carry_scope_correlation() {
        let command = if cfg!(windows) {
            ResolvedCommand {
                program: "powershell".into(),
                args: vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep -Seconds 5".into(),
                ],
                shell: false,
            }
        } else {
            ResolvedCommand {
                program: "sleep".into(),
                args: vec!["5".into()],
                shell: false,
            }
        };
        let app = test_app(test_spec(Some(command), RestartPolicy::Never));
        let scope = app.scope();

        app.start_process("test")
            .await
            .expect("process should start");
        let mut system = System::new();
        app.emit_process_resource_samples(&mut system).await;
        app.stop_process("test").await.expect("process should stop");

        let events = app.telemetry().since(0);
        let sample = events
            .iter()
            .find(|event| event.kind == "process.resource.sample")
            .expect("process.resource.sample should be emitted");
        assert_eq!(
            sample.instance_id.as_deref(),
            Some(scope.instance_id().to_string().as_str())
        );
        assert_eq!(
            sample.session_id.as_deref(),
            Some(scope.session_id().to_string().as_str())
        );
    }

    fn cmd(program: &str, args: &[&str]) -> ResolvedCommand {
        ResolvedCommand {
            program: program.into(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            shell: false,
        }
    }

    fn test_spec(command: Option<ResolvedCommand>, restart: RestartPolicy) -> ProcessSpec {
        use crate::config::CommandDescriptor;
        ProcessSpec {
            enabled: true,
            label: None,
            launch: LaunchMode::Eager,
            criticality: Criticality::Required,
            restart,
            command: command.map(|c| CommandDescriptor {
                program: Some(c.program),
                args: c.args,
                shell: c.shell,
                unix: None,
                windows: None,
            }),
            cwd: None,
            env: BTreeMap::new(),
            bind: BTreeMap::new(),
            provides: vec![],
            capabilities: BTreeMap::new(),
            depends_on: vec![],
            endpoints: BTreeMap::new(),
            health_url: None,
            poll_interval_ms: None,
            max_restarts: None,
            restart_window_secs: None,
        }
    }

    fn test_app(spec: ProcessSpec) -> SupervisorApp {
        let mut processes = BTreeMap::new();
        processes.insert("test".to_string(), spec);
        test_app_with_processes(processes)
    }

    fn test_app_with_processes(processes: BTreeMap<String, ProcessSpec>) -> SupervisorApp {
        SupervisorApp::new(
            ResolvedRuntimeConfig {
                config: RuntimeConfig {
                    profile: Some("test".to_string()),
                    supervisor_addr: "127.0.0.1:0".to_string(),
                    llm: None,
                    sandbox: SandboxConfig {
                        enabled: false,
                        ..SandboxConfig::default()
                    },
                    processes,
                },
                base_dir: ".".into(),
            },
            test_scope(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn gateway_status_fetches_when_websocket_endpoint_uses_ws_scheme() {
        let router = Router::new().route(
            "/runtime/status",
            get(|| async {
                axum::Json(serde_json::json!({
                    "lifecycle": {
                        "task_count": 0,
                        "connections": [
                            { "name": "talker", "readiness": "ready" }
                        ]
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let mut spec = test_spec(None, RestartPolicy::Never);
        spec.endpoints
            .insert("websocket".into(), format!("ws://{address}"));
        let app = test_app_with_processes(BTreeMap::from([("gateway".into(), spec)]));

        let status = app.fetch_gateway_status().await;
        server.abort();
        let status = status.expect("ws:// gateway endpoint should normalize to http://");
        assert_eq!(status.lifecycle.connections.len(), 1);
        assert_eq!(status.lifecycle.connections[0].name, "talker");
        assert_eq!(status.lifecycle.connections[0].readiness, "ready");
    }

    #[tokio::test]
    async fn gateway_status_returns_when_endpoint_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let _hold = socket;
            std::future::pending::<()>().await;
        });
        let mut spec = test_spec(None, RestartPolicy::Never);
        spec.endpoints
            .insert("websocket".into(), format!("http://{address}"));
        let app = test_app_with_processes(BTreeMap::from([("gateway".into(), spec)]));

        let result = tokio::time::timeout(
            STATUS_REQUEST_TIMEOUT + Duration::from_secs(2),
            app.fetch_gateway_status(),
        )
        .await;
        server.abort();
        assert!(result
            .expect("Gateway status must have a bounded request timeout")
            .is_none());
    }

    #[tokio::test]
    async fn manual_stop_suppresses_restart() {
        let command = if cfg!(windows) {
            cmd(
                "powershell",
                &["-NoProfile", "-Command", "Start-Sleep -Seconds 5"],
            )
        } else {
            cmd("sleep", &["5"])
        };
        let app = test_app(test_spec(Some(command), RestartPolicy::KeepAlive));

        app.start_process("test")
            .await
            .expect("process should start");
        app.stop_process("test").await.expect("process should stop");
        app.enforce_restart_policy().await;

        let status = app.process_status().await;
        assert_eq!(status[0].status, ProcessStatus::Stopped);
    }

    #[tokio::test]
    async fn failed_process_restarts_after_backoff() {
        let command = if cfg!(windows) {
            cmd("cmd", &["/C", "exit 7"])
        } else {
            cmd("sh", &["-c", "exit 7"])
        };
        let app = test_app(test_spec(Some(command), RestartPolicy::OnFailure));

        app.start_process("test")
            .await
            .expect("process should start");
        for _ in 0..40 {
            app.enforce_restart_policy().await;
            if app.process_status().await[0].restart_count > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        panic!("process should restart after backoff");
    }

    #[tokio::test]
    async fn child_logs_are_captured() {
        let command = if cfg!(windows) {
            cmd("cmd", &["/C", "echo hello"])
        } else {
            cmd("printf", &["hello"])
        };
        let app = test_app(test_spec(Some(command), RestartPolicy::Never));

        app.start_process("test")
            .await
            .expect("process should start");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let logs = app.logs().since(0);
            if logs.iter().any(|entry| entry.line.contains("hello")) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "child log should be captured"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn external_process_health_polling_reports_running() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let addr = listener.local_addr().expect("local addr should exist");
        tokio::spawn(async move {
            let router = Router::new().route("/health", get(|| async { "OK" }));
            let _ = axum::serve(listener, router).await;
        });

        let mut spec = test_spec(None, RestartPolicy::Never);
        spec.launch = LaunchMode::External;
        spec.health_url = Some(format!("http://{addr}/health"));
        let app = test_app(spec);

        let status = app.process_status().await;

        assert_eq!(status[0].status, ProcessStatus::Running);
        assert!(!status[0].managed);
    }

    #[tokio::test]
    async fn process_snapshot_reports_dependency_blockers() {
        let gateway = test_spec(None, RestartPolicy::Never);
        let mut voice_stack = test_spec(None, RestartPolicy::Never);
        voice_stack.depends_on.push("gateway".to_string());
        let mut processes = BTreeMap::new();
        processes.insert("gateway".to_string(), gateway);
        processes.insert("voice_stack".to_string(), voice_stack);
        let app = test_app_with_processes(processes);

        let status = app.process_status().await;
        let voice_stack = status
            .iter()
            .find(|process| process.name == "voice_stack")
            .expect("voice stack should be reported");

        assert_eq!(voice_stack.blocked_by, vec!["gateway"]);
    }

    #[tokio::test]
    async fn external_health_uses_poll_interval_cache() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let addr = listener.local_addr().expect("local addr should exist");
        let request_count = Arc::new(AtomicUsize::new(0));
        let route_count = request_count.clone();
        tokio::spawn(async move {
            let router = Router::new().route(
                "/health",
                get(move || {
                    let route_count = route_count.clone();
                    async move {
                        route_count.fetch_add(1, Ordering::SeqCst);
                        "OK"
                    }
                }),
            );
            let _ = axum::serve(listener, router).await;
        });

        let mut spec = test_spec(None, RestartPolicy::Never);
        spec.launch = LaunchMode::External;
        spec.health_url = Some(format!("http://{addr}/health"));
        spec.poll_interval_ms = Some(60_000);
        let app = test_app(spec);

        assert_eq!(app.process_status().await[0].status, ProcessStatus::Running);
        assert_eq!(app.process_status().await[0].status, ProcessStatus::Running);
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn shutdown_app_stops_children_when_gateway_drain_unavailable() {
        let sleep_command = if cfg!(windows) {
            cmd(
                "powershell",
                &["-NoProfile", "-Command", "Start-Sleep -Seconds 5"],
            )
        } else {
            cmd("sleep", &["5"])
        };
        let exit_command = if cfg!(windows) {
            cmd("cmd", &["/C", "exit 0"])
        } else {
            cmd("sh", &["-c", "exit 0"])
        };
        let mut gateway = test_spec(Some(exit_command), RestartPolicy::OnFailure);
        gateway
            .endpoints
            .insert("grpc".to_string(), "http://127.0.0.1:1".to_string());
        let voice_stack = test_spec(Some(sleep_command), RestartPolicy::KeepAlive);
        let mut processes = BTreeMap::new();
        processes.insert("gateway".to_string(), gateway);
        processes.insert("voice_stack".to_string(), voice_stack);
        let app = test_app_with_processes(processes);

        app.start_app().await.expect("app should start");
        app.shutdown_app().await.expect("app should shut down");

        let statuses = app.process_status().await;
        assert!(statuses
            .iter()
            .all(|process| process.status == ProcessStatus::Stopped));
    }

    #[tokio::test]
    async fn restart_exhaustion_enters_errored_state() {
        let command = if cfg!(windows) {
            cmd("cmd", &["/C", "exit 1"])
        } else {
            cmd("sh", &["-c", "exit 1"])
        };
        let mut spec = test_spec(Some(command), RestartPolicy::KeepAlive);
        spec.max_restarts = Some(1);
        spec.restart_window_secs = Some(300);
        let app = test_app(spec);

        app.start_process("test")
            .await
            .expect("process should start");

        for _ in 0..40 {
            app.enforce_restart_policy().await;
            let status = app.process_status().await;
            if status[0].restart_exhausted {
                assert_eq!(status[0].status, ProcessStatus::Errored);
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        panic!("process should reach restart exhaustion");
    }

    #[tokio::test]
    async fn manual_start_resets_restart_exhaustion() {
        let command = if cfg!(windows) {
            cmd("cmd", &["/C", "exit 1"])
        } else {
            cmd("sh", &["-c", "exit 1"])
        };
        let mut spec = test_spec(Some(command), RestartPolicy::KeepAlive);
        spec.max_restarts = Some(1);
        spec.restart_window_secs = Some(300);
        let app = test_app(spec);

        app.start_process("test")
            .await
            .expect("process should start");

        for _ in 0..40 {
            app.enforce_restart_policy().await;
            if app.process_status().await[0].restart_exhausted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        assert!(
            app.process_status().await[0].restart_exhausted,
            "should be exhausted before reset"
        );

        app.start_process("test")
            .await
            .expect("manual start should succeed");
        let status = app.process_status().await;
        assert!(!status[0].restart_exhausted);
    }
}
