//! Docker backend — container isolation with per-allocation filesystem affinity.
//! Files persist across calls made with the same Supervisor handle.
//!
//! Lifecycle note: one Supervisor may serve handles for multiple sandbox
//! allocations. Allocation containers are never reused because they contain
//! allocation files; hosted mode destroys released containers and replenishes
//! the clean warm pool.
//! `mode`:
//!   single_user → create on handle acquisition and destroy on release.
//!   hosted      → maintain up to `pool_size` clean containers so acquisition
//!                 can avoid container-creation latency.
//!
//! Every container is labeled so orphans from a hard crash can be reaped:
//!   `kaguya.sandbox=1`                    — all Kaguya sandbox containers
//!   `kaguya.sandbox.supervisor_run=<uuid>` — this Supervisor process only
//! Graceful `shutdown()` sweeps this run's label; `make sandbox-clean`
//! reaps the global label after a crash.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::{SandboxConfig, SandboxModeKind};

use super::{
    configure_process_group, run_spawned, script_name, ExecRequest, ExecResult, SandboxBackend,
};

const LABEL_ALL: &str = "kaguya.sandbox=1";

pub struct DockerBackend {
    docker_cli: PathBuf,
    image: String,
    mode: SandboxModeKind,
    pool_size: usize,
    mem_mb: u64,
    pids: u64,
    cpus: f64,
    network: bool,
    /// Unique label value for this Supervisor process lifetime.
    supervisor_run_id: String,
    state: Mutex<DockerState>,
}

#[derive(Default)]
struct DockerState {
    replenishing: usize,                  // clean containers currently being created
    warm: Vec<String>,                    // idle container ids
    allocations: HashMap<String, String>, // provider allocation → container id
}

impl DockerBackend {
    pub fn new(cfg: &SandboxConfig) -> anyhow::Result<Self> {
        let docker_cli = find_docker_cli().ok_or_else(|| {
            anyhow::anyhow!("docker backend selected but Docker CLI was not found")
        })?;
        let ok = std::process::Command::new(&docker_cli)
            .arg("version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            anyhow::bail!("docker backend selected but `docker` CLI / daemon unavailable");
        }
        Ok(Self {
            docker_cli,
            image: cfg.image.clone(),
            mode: cfg.mode,
            pool_size: cfg.pool_size,
            mem_mb: cfg.memory_limit_mb,
            pids: cfg.pids_limit,
            cpus: cfg.cpus,
            network: cfg.network,
            supervisor_run_id: Uuid::new_v4().to_string(),
            state: Mutex::new(DockerState::default()),
        })
    }

    async fn create_container(&self) -> Result<String, String> {
        let mut args: Vec<String> = vec![
            "run".into(),
            "-d".into(),
            "--rm".into(),
            "-w".into(),
            "/home/sandbox".into(),
            "-u".into(),
            "1000:1000".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            format!("--label={LABEL_ALL}"),
            format!(
                "--label=kaguya.sandbox.supervisor_run={}",
                self.supervisor_run_id
            ),
            format!("--memory={}m", self.mem_mb),
            format!("--memory-swap={}m", self.mem_mb), // == memory ⇒ swap disabled
            format!("--pids-limit={}", self.pids),
            format!("--cpus={}", self.cpus),
        ];
        if !self.network {
            args.push("--network=none".into());
        }
        args.push(self.image.clone());
        args.push("sleep".into());
        args.push("infinity".into());

        let out = Command::new(&self.docker_cli)
            .args(&args)
            .output()
            .await
            .map_err(|e| format!("docker run: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "docker run: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if id.is_empty() {
            return Err("docker run returned empty id".into());
        }
        debug!("sandbox container up: {}", &id[..id.len().min(12)]);
        Ok(id)
    }

    async fn destroy(docker_cli: &Path, id: &str) {
        let _ = Command::new(docker_cli)
            .args(["rm", "-f", id])
            .output()
            .await;
    }

    /// Force-remove containers lost between `docker run` and state insertion.
    async fn reap_supervisor_run(&self) {
        let filter = format!(
            "label=kaguya.sandbox.supervisor_run={}",
            self.supervisor_run_id
        );
        let out = Command::new(&self.docker_cli)
            .args(["ps", "-aq", "--filter", &filter])
            .output()
            .await;
        if let Ok(out) = out {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                Self::destroy(&self.docker_cli, id).await;
            }
        }
    }

    async fn container_for(&self, allocation: &str) -> Result<String, String> {
        {
            let st = self.state.lock().await;
            if let Some(id) = st.allocations.get(allocation) {
                return Ok(id.clone());
            }
        }
        // Acquire: pop warm (hosted) else create (lazy / pool exhausted).
        let pooled = {
            let mut st = self.state.lock().await;
            st.warm.pop()
        };
        let id = match pooled {
            Some(id) => id,
            None => self.create_container().await?,
        };
        let mut st = self.state.lock().await;
        if let Some(existing) = st.allocations.get(allocation) {
            // Lost a race; drop the extra container.
            let existing = existing.clone();
            drop(st);
            Self::destroy(&self.docker_cli, &id).await;
            return Ok(existing);
        }
        st.allocations.insert(allocation.to_string(), id.clone());
        Ok(id)
    }
}

#[async_trait]
impl SandboxBackend for DockerBackend {
    async fn acquire(&self, allocation: &str) -> Result<(), String> {
        self.container_for(allocation).await.map(|_| ())
    }

    async fn execute(&self, allocation: &str, req: ExecRequest) -> ExecResult {
        let id = match self.container_for(allocation).await {
            Ok(i) => i,
            Err(e) => return ExecResult::backend_error(e),
        };

        // The Docker CLI is not the remote process. Keep its input open as a
        // control channel; the in-container runner owns a per-invocation group.
        let mut cmd = Command::new(&self.docker_cli);
        configure_process_group(&mut cmd);
        cmd.args([
            "exec",
            "-i",
            &id,
            "python3",
            "-I",
            "-c",
            include_str!("docker_runner.py"),
            req.language.unix_interp(),
            &script_name(req.language.ext()),
            &req.timeout.as_secs().to_string(),
        ])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        if req.cancel.is_cancelled() {
            return ExecResult::cancelled();
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return ExecResult::backend_error(format!("docker exec spawn: {e}")),
        };
        let mut control = child.stdin.take().expect("piped docker control");
        let frame = format!("{}\n", serde_json::json!([req.code, req.stdin]));
        let backstop = req.timeout + Duration::from_secs(5);
        let run = run_spawned(
            child,
            None,
            backstop,
            req.max_output_bytes,
            tokio_util::sync::CancellationToken::new(),
            || {},
        );
        tokio::pin!(run);
        let mut result = tokio::select! {
            result = &mut run => result,
            _ = async {
                use tokio::io::AsyncWriteExt;
                tokio::select! {
                    biased;
                    _ = req.cancel.cancelled() => (),
                    sent = control.write_all(frame.as_bytes()) => {
                        if sent.is_ok() { req.cancel.cancelled().await; }
                    }
                }
                drop(control); // EOF cancels even when an upload was interrupted.
            } => run.await,
        };
        if result.exit_code == 125 && req.cancel.is_cancelled() {
            result.cancelled = true;
            result.exit_code = -1;
        } else if result.exit_code == 124 {
            result.timed_out = true;
        } else if result.timed_out {
            result.backend_error = Some("docker runner did not acknowledge termination".into());
        }
        result
    }

    async fn cleanup(&self, allocation: &str) {
        let id = {
            let mut st = self.state.lock().await;
            st.allocations.remove(allocation)
        };
        if let Some(id) = id {
            Self::destroy(&self.docker_cli, &id).await;
        }

        // Never return a used container to the pool: it contains allocation
        // files. Reserve a replacement slot under the lock, then create the
        // clean container without holding the lock.
        let replenish = {
            let mut st = self.state.lock().await;
            let needed = self.mode == SandboxModeKind::Hosted
                && st.warm.len() + st.replenishing < self.pool_size;
            if needed {
                st.replenishing += 1;
            }
            needed
        };
        if replenish {
            let created = self.create_container().await;
            let mut st = self.state.lock().await;
            st.replenishing -= 1;
            match created {
                Ok(id) => st.warm.push(id),
                Err(error) => warn!("warm-pool replenishment failed: {error}"),
            }
        }
    }

    async fn prewarm(&self) {
        if self.mode != SandboxModeKind::Hosted {
            return; // single_user is lazy — nothing to prewarm
        }
        for _ in 0..self.pool_size {
            match self.create_container().await {
                Ok(id) => self.state.lock().await.warm.push(id),
                Err(e) => {
                    warn!("prewarm container failed: {e}");
                    break;
                }
            }
        }
        info!(
            "docker sandbox warm pool ready: {} containers",
            self.state.lock().await.warm.len()
        );
    }

    async fn shutdown(&self) {
        let (warm, allocations) = {
            let mut st = self.state.lock().await;
            (
                std::mem::take(&mut st.warm),
                std::mem::take(&mut st.allocations),
            )
        };
        for id in warm {
            Self::destroy(&self.docker_cli, &id).await;
        }
        for (_, id) in allocations {
            Self::destroy(&self.docker_cli, &id).await;
        }
        // Catch any container we created but lost track of.
        self.reap_supervisor_run().await;
    }

    fn name(&self) -> &'static str {
        "docker"
    }
}

fn find_docker_cli() -> Option<PathBuf> {
    if command_exists("docker") {
        return Some(PathBuf::from("docker"));
    }
    #[cfg(windows)]
    {
        let default = PathBuf::from(r"C:\Program Files\Docker\Docker\resources\bin\docker.exe");
        if default.exists() {
            return Some(default);
        }
    }
    None
}

fn command_exists(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}
