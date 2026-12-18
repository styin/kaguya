//! Tool Registry and Dispatcher
//!
//! Tool requests originate in Talker and are coordinated by Gateway.
//! Filesystem tools execute locally; `sandbox_exec` is delegated to the
//! Supervisor-owned provider. Every result returns through the same P3 path.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

use crate::core::types::InputEvent;
use crate::lifecycle::TaskSpawner;
use crate::sandbox::SandboxClient;
use kaguya_protocol::proto;

struct ToolMeta {
    name: String,
    description: String,
    args_schema: String,
}

pub struct ToolRegistry {
    tools: Vec<ToolMeta>,
    workspace_root: PathBuf,
    tasks: TaskSpawner,
    sandbox: Option<Arc<SandboxClient>>,
    cancel: Arc<Mutex<CancellationToken>>,
}

impl ToolRegistry {
    pub fn new(
        workspace_root: PathBuf,
        tasks: TaskSpawner,
        sandbox: Option<Arc<SandboxClient>>,
    ) -> Self {
        let mut tools = vec![
            ToolMeta {
                name: "list_files".into(),
                description: "List files in directory".into(),
                args_schema: r#"{"type":"object","properties":{"path":{"type":"string"}}}"#.into(),
            },
            ToolMeta {
                name: "read_file".into(),
                description: "Read file contents".into(),
                args_schema: r#"{"type":"object","properties":{"path":{"type":"string"}}}"#.into(),
            },
            ToolMeta {
                name: "write_file".into(),
                description: "Write to file".into(),
                args_schema: r#"{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}}}"#.into(),
            },
            // Direct shell execution is intentionally not registered.
            // `sandbox_exec` is the canonical supervised execution path.
        ];

        // Advertise `sandbox_exec` only after Supervisor reports that its
        // provider is enabled.
        if let Some(sb) = &sandbox {
            if let Some(def) = sb.tool_definition() {
                tools.push(ToolMeta {
                    name: def.name,
                    description: def.description,
                    args_schema: def.args_schema,
                });
            }
        }

        Self {
            tools,
            workspace_root,
            tasks,
            sandbox,
            cancel: Arc::new(Mutex::new(CancellationToken::new())),
        }
    }

    /// Cancel all currently in-flight tool dispatches without affecting future dispatches.
    pub fn cancel_all(&self) {
        let mut guard = self.cancel.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::mem::replace(&mut *guard, CancellationToken::new());
        previous.cancel();
    }

    pub fn definitions(&self) -> Vec<proto::ToolDefinition> {
        self.tools
            .iter()
            .map(|t| proto::ToolDefinition {
                name: t.name.clone(),
                description: t.description.clone(),
                args_schema: t.args_schema.clone(),
            })
            .collect()
    }

    pub fn has(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name == name)
    }

    /// Comma-separated list of registered tool names, for error messages.
    pub fn name_list(&self) -> String {
        self.tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn dispatch(
        &self,
        request_id: String,
        tool_name: String,
        args_json: String,
        p3_tx: mpsc::Sender<InputEvent>,
    ) {
        let child = self
            .cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .child_token();

        // ── Sandbox route ──
        // `sandbox_exec` runs through a Supervisor-owned provider handle.
        // Files persist across calls in the active allocation; the normal P3
        // ToolResult path remains unchanged.
        if tool_name == "sandbox_exec" {
            let sandbox = self.sandbox.clone();
            info!(
                request_id = %request_id,
                tool = "sandbox_exec",
                "dispatching sandbox tool"
            );
            self.tasks
                .spawn(format!("tool_dispatch:{tool_name}"), async move {
                    let content = match sandbox {
                        Some(sb) => {
                            sb.exec_cancellable(&request_id, &args_json, child.clone())
                                .await
                        }
                        None => sandbox_error_json("sandbox disabled"),
                    };
                    tokio::select! {
                        biased;
                        _ = child.cancelled() => {},
                        _ = p3_tx.send(InputEvent::ToolResult { request_id, tool_name, content }) => {},
                    }
                });
            return;
        }

        // ── Filesystem tools ──
        info!(
            request_id = %request_id,
            tool = %tool_name,
            "dispatching local tool"
        );
        let root = self.workspace_root.clone();

        self.tasks
            .spawn(format!("tool_dispatch:{tool_name}"), async move {
                let result = tokio::select! {
                    biased;
                    _ = child.cancelled() => {
                        debug!(request_id = %request_id, tool = %tool_name, "local tool cancelled");
                        return;
                    }
                    result = async {
                        match tool_name.as_str() {
                            "list_files" => exec_list_files(&root, &args_json).await,
                            "read_file" => exec_read_file(&root, &args_json).await,
                            "write_file" => exec_write_file(&root, &args_json).await,
                            // DISABLED: see tool registration above
                            other => Err(format!("unknown tool: {other}")),
                        }
                    } => result,
                };
                if child.is_cancelled() {
                    return;
                }

                let content = match result {
                    Ok(o) => o,
                    Err(e) => {
                        error!(
                            request_id = %request_id,
                            tool = %tool_name,
                            err = %e,
                            "tool failed"
                        );
                        serde_json::json!({ "error": e }).to_string()
                    }
                };

                let _ = p3_tx
                    .send(InputEvent::ToolResult {
                        request_id,
                        tool_name,
                        content,
                    })
                    .await;
            });
    }
}

fn sandbox_error_json(error: impl Into<String>) -> String {
    serde_json::json!({
        "stdout": "",
        "stderr": "",
        "exit_code": -1,
        "timed_out": false,
        "cancelled": false,
        "truncated": false,
        "error": error.into(),
    })
    .to_string()
}

// ── helpers ──

fn parse_arg(json: &str, key: &str) -> Result<String, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("bad JSON: {e}"))?;
    v.get(key)
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| format!("missing: {key}"))
}

fn safe_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    for component in Path::new(rel).components() {
        match component {
            Component::ParentDir => return Err(format!("path contains '..': {rel}")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path must be relative to workspace: {rel}"));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    let candidate = root.join(rel);
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut existing = candidate.as_path();
    loop {
        match existing.canonicalize() {
            Ok(canon) => {
                if !canon.starts_with(&root_canon) {
                    return Err(format!("path escapes workspace: {rel}"));
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = existing.parent() else {
                    return Err(format!("path escapes workspace: {rel}"));
                };
                existing = parent;
            }
            Err(err) => return Err(format!("failed to resolve path {rel}: {err}")),
        }
    }
    Ok(candidate)
}

async fn exec_list_files(root: &Path, args: &str) -> Result<String, String> {
    let rel = parse_arg(args, "path").unwrap_or_else(|_| ".".into());
    let dir = safe_path(root, &rel)?;
    let mut rd = tokio::fs::read_dir(&dir).await.map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    while let Some(entry) = rd.next_entry().await.map_err(|e| e.to_string())? {
        let is_dir = entry
            .file_type()
            .await
            .map(|ft| ft.is_dir())
            .unwrap_or(false);
        files.push(serde_json::json!({
            "name": entry.file_name().to_string_lossy(),
            "is_dir": is_dir,
        }));
    }
    Ok(serde_json::json!({ "files": files }).to_string())
}

async fn exec_read_file(root: &Path, args: &str) -> Result<String, String> {
    let rel = parse_arg(args, "path")?;
    let path = safe_path(root, &rel)?;
    let content = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| e.to_string())?;
    let trunc = if content.len() > 8192 {
        let mut end = 8192;
        while !content.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...[truncated, {} bytes]", &content[..end], content.len())
    } else {
        content
    };
    Ok(serde_json::json!({ "content": trunc }).to_string())
}

async fn exec_write_file(root: &Path, args: &str) -> Result<String, String> {
    let rel = parse_arg(args, "path")?;
    let content = parse_arg(args, "content")?;
    let path = safe_path(root, &rel)?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    tokio::fs::write(&path, &content)
        .await
        .map_err(|e| e.to_string())?;
    Ok(
        serde_json::json!({ "written": path.display().to_string(), "bytes": content.len() })
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kaguya_supervisor::app::SupervisorApp;
    use kaguya_supervisor::config::{ResolvedRuntimeConfig, RuntimeConfig, SandboxConfig};
    use kaguya_supervisor::server;

    use super::*;
    use crate::lifecycle::LifecycleSupervisor;
    use kaguya_protocol::session_scope::SessionScope;

    fn test_scope() -> SessionScope {
        SessionScope::parse(
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn read_file_truncates_utf8_at_a_character_boundary() {
        let root = std::env::temp_dir().join(format!("kaguya-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("unicode.txt"), "界".repeat(3000)).unwrap();
        let result = exec_read_file(&root, r#"{"path":"unicode.txt"}"#)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_str(&result).unwrap();
        let content = result["content"].as_str().unwrap();
        assert!(content.starts_with(&"界".repeat(2730)));
        assert!(content.ends_with("...[truncated, 9000 bytes]"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sandbox_tool_dispatch_completes_full_supervisor_chain() {
        let scope = test_scope();
        let supervisor = SupervisorApp::new(
            ResolvedRuntimeConfig {
                config: RuntimeConfig {
                    profile: Some("test".into()),
                    supervisor_addr: "127.0.0.1:0".into(),
                    llm: None,
                    sandbox: SandboxConfig::default(),
                    processes: BTreeMap::new(),
                },
                base_dir: ".".into(),
            },
            scope,
        )
        .unwrap();
        let mut events = supervisor.telemetry().subscribe();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            server::serve_on(supervisor, listener).await.unwrap();
        });

        let sandbox = Arc::new(
            SandboxClient::connect(format!("http://{addr}"), scope)
                .await
                .unwrap(),
        );
        let lifecycle = LifecycleSupervisor::new();
        let tools = ToolRegistry::new(
            std::env::temp_dir(),
            lifecycle.spawner(),
            Some(Arc::clone(&sandbox)),
        );
        let (result_tx, mut result_rx) = mpsc::channel(1);

        tools.dispatch(
            "full-chain-request".into(),
            "sandbox_exec".into(),
            r#"{"language":"python","code":"print(21 * 2)"}"#.into(),
            result_tx,
        );

        let result = result_rx.recv().await.expect("P3 ToolResult");
        let InputEvent::ToolResult {
            request_id,
            tool_name,
            content,
            ..
        } = result
        else {
            panic!("expected ToolResult");
        };
        assert_eq!(request_id, "full-chain-request");
        assert_eq!(tool_name, "sandbox_exec");
        println!("full-chain P3 ToolResult: {content}");
        let output: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(output["exit_code"], 0, "{content}");
        assert!(
            output["stdout"].as_str().unwrap().contains("42"),
            "{content}"
        );

        let (cancel_tx, mut cancel_rx) = mpsc::channel(1);
        tools.dispatch("stop-me".into(), "sandbox_exec".into(),
            r#"{"language":"python","code":"import time; open('running','w').close(); time.sleep(30)"}"#.into(), cancel_tx);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let result = sandbox.exec_from_json(&uuid::Uuid::new_v4().to_string(),
                    r#"{"language":"python","code":"import os; print(os.path.exists('running'))"}"#).await;
                if result.contains("True") { break; }
            }
            tools.cancel_all();
            while let Ok(event) = events.recv().await {
                if event.request_id.as_deref() == Some("stop-me") && event.kind == "sandbox.exec.completed" {
                    assert_eq!(event.fields["cancelled"], true);
                    assert_eq!(event.fields["timed_out"], false);
                    assert!(cancel_rx.recv().await.is_none(), "STOP must suppress P3 continuation");
                    return;
                }
            }
            panic!("missing terminal sandbox telemetry");
        }).await.expect("STOP did not reach Supervisor");
        sandbox.release().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn sandbox_dispatch_without_client_returns_canonical_error_shape() {
        let lifecycle = LifecycleSupervisor::new();
        let tools = ToolRegistry::new(std::env::temp_dir(), lifecycle.spawner(), None);
        let (result_tx, mut result_rx) = mpsc::channel(1);

        tools.dispatch(
            "request".into(),
            "sandbox_exec".into(),
            r#"{"language":"python","code":"print(1)"}"#.into(),
            result_tx,
        );

        let result = result_rx.recv().await.expect("P3 ToolResult");
        let InputEvent::ToolResult { content, .. } = result else {
            panic!("expected ToolResult");
        };
        let output: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(output["stdout"], "");
        assert_eq!(output["stderr"], "");
        assert_eq!(output["exit_code"], -1);
        assert_eq!(output["timed_out"], false);
        assert_eq!(output["truncated"], false);
        assert_eq!(output["error"], "sandbox disabled");
    }

    #[tokio::test]
    async fn safe_path_rejects_uncreated_absolute_and_parent_escapes_and_allows_nested_writes() {
        let root = std::env::temp_dir().join(format!("kaguya-safe-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_new = outside.join("escaped.txt");
        let write_abs = serde_json::json!({
            "path": outside_new.to_string_lossy(),
            "content": "nope"
        })
        .to_string();
        assert!(exec_write_file(&workspace, &write_abs).await.is_err());
        assert!(!outside_new.exists());

        assert!(safe_path(&workspace, "../outside/escaped.txt").is_err());

        let nested_args = serde_json::json!({
            "path": "sub/dir/note.txt",
            "content": "inside"
        })
        .to_string();
        exec_write_file(&workspace, &nested_args).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.join("sub/dir/note.txt")).unwrap(),
            "inside"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }
}
