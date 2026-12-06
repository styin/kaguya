use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::config::ResolvedCommand;

pub const MANAGED_PROCESS_LOG_PREFIX: &str = "__KAGUYA_MANAGED_LOG__ ";
const MAX_LOG_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ManagedProcessSpec {
    name: String,
    command: ResolvedCommand,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
    stdin_payload: Option<Vec<u8>>,
    restart_policy: ManagedProcessRestartPolicy,
    log_sink: Option<mpsc::UnboundedSender<ManagedProcessLogLine>>,
}

impl ManagedProcessSpec {
    pub fn new(name: impl Into<String>, command: ResolvedCommand) -> Self {
        Self {
            name: name.into(),
            command,
            cwd: None,
            env: BTreeMap::new(),
            stdin_payload: None,
            restart_policy: ManagedProcessRestartPolicy::Never,
            log_sink: None,
        }
    }

    pub fn with_cwd(mut self, cwd: Option<PathBuf>) -> Self {
        self.cwd = cwd;
        self
    }

    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }

    pub fn with_stdin_payload(mut self, stdin_payload: Option<Vec<u8>>) -> Self {
        self.stdin_payload = stdin_payload;
        self
    }

    pub fn with_restart_policy(mut self, restart_policy: ManagedProcessRestartPolicy) -> Self {
        self.restart_policy = restart_policy;
        self
    }

    pub fn with_log_sink(
        mut self,
        log_sink: Option<mpsc::UnboundedSender<ManagedProcessLogLine>>,
    ) -> Self {
        self.log_sink = log_sink;
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn restart_policy(&self) -> ManagedProcessRestartPolicy {
        self.restart_policy
    }
}

pub struct ManagedProcess {
    spec: ManagedProcessSpec,
    child: Child,
    pid: Option<u32>,
    exit_status: Option<ExitStatus>,
    restart_count: u64,
    log_tasks: Vec<JoinHandle<()>>,
}

impl ManagedProcess {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn refresh_snapshot(&mut self) -> ManagedProcessSnapshot {
        self.poll_exit_status();

        ManagedProcessSnapshot {
            name: self.spec.name.clone(),
            pid: self.pid,
            status: self.status(),
            exit_code: self.exit_status.and_then(|status| status.code()),
            restart_policy: self.spec.restart_policy,
            restart_count: self.restart_count,
        }
    }

    pub fn apply_restart_policy(&mut self) {
        self.poll_exit_status();
        let Some(exit_status) = self.exit_status else {
            return;
        };
        if !self.should_restart(exit_status) {
            return;
        }

        self.abort_log_tasks();
        match spawn_managed_child(&self.spec) {
            Ok(started) => {
                self.child = started.child;
                self.pid = started.pid;
                self.log_tasks = started.log_tasks;
                self.exit_status = None;
                self.restart_count += 1;
                info!(
                    process = %self.spec.name,
                    restart_count = self.restart_count,
                    policy = ?self.spec.restart_policy,
                    "managed process restarted"
                );
            }
            Err(e) => {
                warn!(process = %self.spec.name, "failed restarting managed process: {e}");
            }
        }
    }

    pub async fn wait_for_exit(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<ExitStatus>> {
        let result = wait_for_process_exit(&mut self.child, timeout).await?;
        if let Some(status) = result {
            self.exit_status = Some(status);
        }
        Ok(result)
    }

    fn poll_exit_status(&mut self) {
        if self.exit_status.is_none() {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    info!(
                        process = %self.spec.name,
                        status = %status,
                        "managed process exited"
                    );
                    self.exit_status = Some(status);
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(process = %self.spec.name, "failed polling managed process status: {e}");
                }
            }
        }
    }

    fn status(&self) -> ManagedProcessStatus {
        match self.exit_status {
            None => ManagedProcessStatus::Running,
            Some(status) if status.success() => ManagedProcessStatus::Exited,
            Some(_) => ManagedProcessStatus::Failed,
        }
    }

    fn should_restart(&self, status: ExitStatus) -> bool {
        match self.spec.restart_policy {
            ManagedProcessRestartPolicy::Never => false,
            ManagedProcessRestartPolicy::OnFailure => !status.success(),
            ManagedProcessRestartPolicy::KeepAlive => true,
        }
    }

    fn abort_log_tasks(&mut self) {
        for task in self.log_tasks.drain(..) {
            task.abort();
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ManagedProcessLogLine {
    pub source: String,
    pub stream: String,
    pub line: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedProcessRestartPolicy {
    Never,
    OnFailure,
    KeepAlive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedProcessStatus {
    Running,
    Exited,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManagedProcessSnapshot {
    pub name: String,
    pub pid: Option<u32>,
    pub status: ManagedProcessStatus,
    pub exit_code: Option<i32>,
    pub restart_policy: ManagedProcessRestartPolicy,
    pub restart_count: u64,
}

pub fn start_managed_process(spec: ManagedProcessSpec) -> anyhow::Result<ManagedProcess> {
    let started = spawn_managed_child(&spec)?;
    Ok(ManagedProcess {
        spec,
        child: started.child,
        pid: started.pid,
        exit_status: None,
        restart_count: 0,
        log_tasks: started.log_tasks,
    })
}

struct StartedManagedProcess {
    child: Child,
    pid: Option<u32>,
    log_tasks: Vec<JoinHandle<()>>,
}

/// Apply stripped host environment (`KAGUYA_*` removed case-insensitively) plus explicit non-reserved env.
pub fn configure_clean_child_env(cmd: &mut Command, explicit_env: &BTreeMap<String, String>) {
    cmd.env_clear();
    for (key, value) in std::env::vars_os() {
        let key_str = key.to_string_lossy();
        if key_str.to_ascii_uppercase().starts_with("KAGUYA_") {
            continue;
        }
        if explicit_env.keys().any(|explicit| {
            if cfg!(windows) {
                explicit.eq_ignore_ascii_case(&key_str)
            } else {
                explicit == key_str.as_ref()
            }
        }) {
            continue;
        }
        cmd.env(key, value);
    }
    cmd.envs(explicit_env);
}

fn build_child_command(command: &ResolvedCommand) -> Command {
    if command.shell {
        if cfg!(windows) {
            let mut cmd = Command::new("cmd");
            cmd.arg("/C").arg(&command.program);
            cmd
        } else {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg(&command.program);
            cmd
        }
    } else {
        let mut cmd = Command::new(&command.program);
        cmd.args(&command.args);
        cmd
    }
}

fn spawn_managed_child(spec: &ManagedProcessSpec) -> anyhow::Result<StartedManagedProcess> {
    let mut child_command = build_child_command(&spec.command);
    if let Some(cwd) = &spec.cwd {
        child_command.current_dir(cwd);
    }
    configure_clean_child_env(&mut child_command, &spec.env);
    child_command
        .stdin(if spec.stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = child_command.spawn()?;
    if let Some(payload) = spec.stdin_payload.clone() {
        if let Some(mut stdin) = child.stdin.take() {
            let name = spec.name.clone();
            tokio::spawn(async move {
                if let Err(err) = stdin.write_all(&payload).await {
                    warn!(process = %name, "failed writing startup config to child stdin: {err}");
                }
                let _ = stdin.shutdown().await;
            });
        }
    }

    let mut log_tasks = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        log_tasks.push(spawn_process_log_forwarder(
            spec.name.clone(),
            "stdout",
            stdout,
            spec.log_sink.clone(),
        ));
    }
    if let Some(stderr) = child.stderr.take() {
        log_tasks.push(spawn_process_log_forwarder(
            spec.name.clone(),
            "stderr",
            stderr,
            spec.log_sink.clone(),
        ));
    }

    info!(
        process = %spec.name(),
        pid = ?child.id(),
        "managed process started"
    );

    let pid = child.id();
    Ok(StartedManagedProcess {
        child,
        pid,
        log_tasks,
    })
}

pub async fn stop_managed_process(mut process: ManagedProcess, shutdown_grace: Duration) {
    let name = process.spec.name.clone();
    if let Some(status) = process.exit_status {
        info!(process = %name, status = %status, "managed process already exited");
        abort_log_tasks(process.log_tasks).await;
        return;
    }

    let pid = process.pid;
    info!(process = %name, pid = ?pid, "stopping managed process");

    if let Some(pid) = pid {
        match tokio::time::timeout(shutdown_grace, terminate_process(pid)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                warn!(process = %name, pid = pid, "failed to request process termination: {e}");
            }
            Err(_) => {
                warn!(
                    process = %name,
                    pid = pid,
                    "process termination request timed out"
                );
            }
        }
    }

    match wait_for_process_exit(&mut process.child, shutdown_grace).await {
        Ok(Some(status)) => info!(process = %name, status = %status, "managed process exited"),
        Ok(None) => {
            warn!(
                process = %name,
                "managed process did not stop within grace period; force killing"
            );
            if let Some(pid) = process.child.id() {
                match tokio::time::timeout(shutdown_grace, force_kill_process(pid)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        warn!(process = %name, pid = pid, "failed to force kill process tree: {e}");
                    }
                    Err(_) => {
                        warn!(process = %name, pid = pid, "force kill process tree timed out");
                    }
                }
            }
            if let Err(e) = process.child.start_kill() {
                warn!(process = %name, "failed to signal managed process kill: {e}");
            }
            match wait_for_process_exit(&mut process.child, shutdown_grace).await {
                Ok(Some(status)) => {
                    info!(process = %name, status = %status, "managed process killed")
                }
                Ok(None) => {
                    warn!(process = %name, "managed process still alive after force kill")
                }
                Err(e) => warn!(process = %name, "failed waiting for killed process: {e}"),
            }
        }
        Err(e) => warn!(process = %name, "failed waiting for managed process: {e}"),
    }

    abort_log_tasks(process.log_tasks).await;
}

async fn abort_log_tasks(log_tasks: Vec<JoinHandle<()>>) {
    for task in log_tasks {
        task.abort();
        let _ = task.await;
    }
}

fn spawn_process_log_forwarder<R>(
    process: String,
    stream: &'static str,
    reader: R,
    log_sink: Option<mpsc::UnboundedSender<ManagedProcessLogLine>>,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        forward_log_stream(&process, stream, reader, &log_sink).await;
    })
}

async fn forward_log_stream<R>(
    process: &str,
    stream: &str,
    mut reader: R,
    log_sink: &Option<mpsc::UnboundedSender<ManagedProcessLogLine>>,
) where
    R: AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                flush_log_buffer(process, stream, &mut buf, true, log_sink);
                break;
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                flush_log_buffer(process, stream, &mut buf, false, log_sink);
            }
            Err(e) => {
                flush_log_buffer(process, stream, &mut buf, true, log_sink);
                warn!(
                    process = %process,
                    stream,
                    "failed reading managed process log stream: {e}"
                );
                break;
            }
        }
    }
}

fn flush_log_buffer(
    process: &str,
    stream: &str,
    buf: &mut Vec<u8>,
    eof: bool,
    log_sink: &Option<mpsc::UnboundedSender<ManagedProcessLogLine>>,
) {
    while let Some(pos) = buf.iter().position(|&b| b == b'\n' || b == b'\r') {
        if pos > 0 {
            let line = String::from_utf8_lossy(&buf[..pos]);
            emit_managed_process_log(process, stream, &line, log_sink);
        }
        let advance = if buf[pos] == b'\r' && buf.get(pos + 1) == Some(&b'\n') {
            pos + 2
        } else {
            pos + 1
        };
        buf.drain(..advance);
    }

    while buf.len() >= MAX_LOG_LINE_BYTES {
        let split = utf8_safe_prefix_len(buf, MAX_LOG_LINE_BYTES);
        let line = String::from_utf8_lossy(&buf[..split]);
        emit_managed_process_log(process, stream, &line, log_sink);
        buf.drain(..split);
    }

    if eof && !buf.is_empty() {
        let line = String::from_utf8_lossy(buf);
        emit_managed_process_log(process, stream, &line, log_sink);
        buf.clear();
    }
}

fn utf8_safe_prefix_len(bytes: &[u8], max_len: usize) -> usize {
    let mut end = bytes.len().min(max_len);
    let min_end = end.saturating_sub(3);
    while end > min_end && end < bytes.len() && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    end
}

fn emit_managed_process_log(
    process: &str,
    stream: &str,
    line: &str,
    log_sink: &Option<mpsc::UnboundedSender<ManagedProcessLogLine>>,
) {
    if let Some(log_sink) = log_sink {
        let _ = log_sink.send(ManagedProcessLogLine {
            source: process.to_string(),
            stream: stream.to_string(),
            line: line.to_string(),
        });
        return;
    }

    let payload = ManagedProcessLogLine {
        source: process.to_string(),
        stream: stream.to_string(),
        line: line.to_string(),
    };
    let Ok(encoded) = serde_json::to_string(&payload) else {
        warn!(process, stream, "failed encoding managed process log line");
        return;
    };
    let line = format!("{MANAGED_PROCESS_LOG_PREFIX}{encoded}");
    if stream == "stderr" {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{line}");
        let _ = stderr.flush();
    } else {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

async fn terminate_process(pid: u32) -> std::io::Result<()> {
    let pid = pid.to_string();
    if cfg!(windows) {
        Command::new("taskkill")
            .args(["/PID", &pid, "/T"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
    } else {
        Command::new("kill")
            .args(["-TERM", &pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
    }
    Ok(())
}

async fn force_kill_process(pid: u32) -> std::io::Result<()> {
    let pid = pid.to_string();
    if cfg!(windows) {
        Command::new("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
    } else {
        Command::new("kill")
            .args(["-KILL", &pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
    }
    Ok(())
}

async fn wait_for_process_exit(
    child: &mut Child,
    timeout: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(None);
        }

        tokio::time::sleep((deadline - now).min(Duration::from_millis(50))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleep_cmd(secs: u64) -> ResolvedCommand {
        if cfg!(windows) {
            ResolvedCommand {
                program: "powershell".into(),
                args: vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    format!("Start-Sleep -Seconds {secs}"),
                ],
                shell: false,
            }
        } else {
            ResolvedCommand {
                program: "sleep".into(),
                args: vec![secs.to_string()],
                shell: false,
            }
        }
    }

    fn exit_cmd(code: i32) -> ResolvedCommand {
        if cfg!(windows) {
            ResolvedCommand {
                program: "powershell".into(),
                args: vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    format!("exit {code}"),
                ],
                shell: false,
            }
        } else {
            ResolvedCommand {
                program: "sh".into(),
                args: vec!["-c".into(), format!("exit {code}")],
                shell: false,
            }
        }
    }

    #[tokio::test]
    async fn stop_managed_process_stops_child() {
        let process = start_managed_process(ManagedProcessSpec::new("test-process", sleep_cmd(2)))
            .expect("process should start");

        stop_managed_process(process, Duration::from_millis(500)).await;
    }

    #[tokio::test]
    async fn process_snapshot_reports_failed_exit_status() {
        let mut process =
            start_managed_process(ManagedProcessSpec::new("failing-process", exit_cmd(7)))
                .expect("process should start");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let snapshot = loop {
            let current = process.refresh_snapshot();
            if current.status == ManagedProcessStatus::Failed {
                break current;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "process should report failed status"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        assert_eq!(snapshot.name, "failing-process");
        assert_eq!(snapshot.status, ManagedProcessStatus::Failed);
        assert_eq!(snapshot.exit_code, Some(7));
        assert_eq!(snapshot.restart_policy, ManagedProcessRestartPolicy::Never);
        assert_eq!(snapshot.restart_count, 0);

        stop_managed_process(process, Duration::from_millis(500)).await;
    }

    /// BUG-SCOPING: On Windows, `terminate_process` uses `taskkill /T` (without `/F`).
    #[cfg(windows)]
    #[tokio::test]
    async fn terminate_should_not_force_kill_on_windows() {
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id().expect("child should have a PID");

        terminate_process(pid).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;

        let exited = child.try_wait().unwrap();
        assert!(
            exited.is_none(),
            "terminate_process force-killed the process; graceful termination should allow the process to shut down on its own"
        );

        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn restart_policy_restarts_failed_process() {
        let command = if cfg!(windows) {
            ResolvedCommand {
                program: "powershell".into(),
                args: vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep -Milliseconds 250; exit 7".into(),
                ],
                shell: false,
            }
        } else {
            ResolvedCommand {
                program: "sh".into(),
                args: vec!["-c".into(), "sleep 0.25; exit 7".into()],
                shell: false,
            }
        };

        let mut process = start_managed_process(
            ManagedProcessSpec::new("restart-process", command)
                .with_restart_policy(ManagedProcessRestartPolicy::OnFailure),
        )
        .expect("process should start");

        let mut restart_count = 0;
        for _ in 0..20 {
            process.apply_restart_policy();
            restart_count = process.refresh_snapshot().restart_count;
            if restart_count > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        assert!(restart_count > 0);

        stop_managed_process(process, Duration::from_millis(500)).await;
    }

    #[tokio::test]
    async fn child_strips_ambient_kaguya_env_and_receives_pinned_stdin_payload() {
        std::env::set_var("KAGUYA_AMBIENT_LEAK", "must-not-reach-child");
        let cmd = if cfg!(windows) {
            ResolvedCommand {
                program: "powershell".into(),
                args: vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "$in=[Console]::In.ReadToEnd(); Write-Output \"ENV=$env:KAGUYA_AMBIENT_LEAK|EXPLICIT=$env:CUSTOM_VAR|STDIN=$in\"".into(),
                ],
                shell: false,
            }
        } else {
            ResolvedCommand {
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    "in=$(cat); printf 'ENV=%s|EXPLICIT=%s|STDIN=%s' \"$KAGUYA_AMBIENT_LEAK\" \"$CUSTOM_VAR\" \"$in\"".into(),
                ],
                shell: false,
            }
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let spec = ManagedProcessSpec::new("stdin-env-test", cmd)
            .with_env(BTreeMap::from([("CUSTOM_VAR".into(), "ok".into())]))
            .with_stdin_payload(Some(br#"{"schema_version":1}"#.to_vec()))
            .with_log_sink(Some(tx));
        let process = start_managed_process(spec).unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut lines = Vec::new();
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(line)) =
                tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                lines.push(line.line);
                if lines.iter().any(|l| l.contains("STDIN=")) {
                    break;
                }
            }
        }
        stop_managed_process(process, Duration::from_millis(500)).await;
        std::env::remove_var("KAGUYA_AMBIENT_LEAK");

        let joined = lines.join("\n");
        assert!(
            joined.contains("ENV=|EXPLICIT=ok|STDIN={\"schema_version\":1}"),
            "got: {joined}"
        );
        assert!(!joined.contains("must-not-reach-child"));
    }

    #[tokio::test]
    async fn log_forwarder_splits_carriage_return_spinner_frames_immediately() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = spawn_process_log_forwarder("talker".into(), "stdout", reader, Some(tx));

        // Simulate RealtimeSTT writing CR-only spinner updates without a trailing newline.
        writer
            .write_all(b"\r\r- speak now\r\\ recording\r- transcribing\r")
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let mut received = Vec::new();
        for _ in 0..3 {
            let entry = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("CR-delimited frame should flush before newline or EOF")
                .expect("channel should remain open");
            received.push(entry.line);
        }
        assert_eq!(
            received,
            vec!["- speak now", "\\ recording", "- transcribing"]
        );

        // Verify CRLF split across writes and EOF flush without newline.
        writer.write_all(b"real line\r").await.unwrap();
        writer.write_all(b"\ntrailing").await.unwrap();
        drop(writer);
        task.await.unwrap();

        let mut rest = Vec::new();
        while let Some(entry) = rx.recv().await {
            rest.push(entry.line);
        }
        assert_eq!(rest, vec!["real line", "trailing"]);
    }
}
