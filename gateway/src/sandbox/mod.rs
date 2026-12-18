//! Client for the Supervisor-owned Sandbox Provider.
//!
//! The Gateway keeps only Tool Manager concerns: advertise `sandbox_exec`,
//! request opaque handles, forward execution, and release allocations.
//! Backend choice and lifecycle remain in Supervisor.

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use kaguya_protocol::proto;
use kaguya_protocol::session_scope::SessionScope;

pub struct SandboxClient {
    base_url: String,
    http: reqwest::Client,
    enabled: bool,
    backend: Option<String>,
    scope: SessionScope,
    allocation: Mutex<Option<AllocationLease>>,
}

struct AllocationLease {
    allocation_id: String,
    handle: String,
}

#[derive(serde::Deserialize)]
struct StatusResponse {
    enabled: bool,
    backend: String,
    instance_id: String,
    session_id: String,
}

#[derive(serde::Serialize)]
struct AcquireRequest<'a> {
    instance_id: &'a str,
    session_id: &'a str,
    allocation_id: &'a str,
}

#[derive(serde::Deserialize)]
struct AcquireResponse {
    handle: Option<String>,
    error: Option<String>,
}

#[derive(serde::Serialize)]
struct ExecuteRequest<'a> {
    instance_id: &'a str,
    session_id: &'a str,
    request_id: &'a str,
    args_json: &'a str,
}

#[derive(serde::Serialize)]
struct ReleaseRequest<'a> {
    instance_id: &'a str,
    session_id: &'a str,
}

#[derive(serde::Deserialize)]
struct ReleaseResponse {
    ok: bool,
    error: Option<String>,
}

#[derive(serde::Deserialize)]
struct ExecuteResponse {
    content: String,
}

const STATUS_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

impl SandboxClient {
    /// Connect to the Supervisor's provider. An unreachable Supervisor
    /// disables the tool; a Supervisor serving another scope or returning
    /// an HTTP/schema error fails closed.
    pub async fn connect(base_url: impl Into<String>, scope: SessionScope) -> anyhow::Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let http = reqwest::Client::new();
        let response = match http
            .get(format!("{base_url}/api/sandbox/status"))
            .timeout(STATUS_REQUEST_TIMEOUT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                warn!(%error, %base_url, "Supervisor sandbox unavailable; tool disabled");
                return Ok(Self::disabled(scope));
            }
        };
        let status = response
            .error_for_status()?
            .json::<StatusResponse>()
            .await?;
        let supervisor_scope = SessionScope::parse(&status.instance_id, &status.session_id)?;
        if supervisor_scope != scope {
            anyhow::bail!("Supervisor serves a different instance/session");
        }
        info!(backend = %status.backend, "connected to Supervisor Sandbox Provider");
        Ok(Self {
            base_url,
            http,
            enabled: status.enabled,
            backend: Some(status.backend),
            scope,
            allocation: Mutex::new(None),
        })
    }

    pub fn disabled(scope: SessionScope) -> Self {
        Self {
            base_url: String::new(),
            http: reqwest::Client::new(),
            enabled: false,
            backend: None,
            scope,
            allocation: Mutex::new(None),
        }
    }

    pub fn backend(&self) -> Option<&str> {
        self.backend.as_deref()
    }

    pub fn tool_definition(&self) -> Option<proto::ToolDefinition> {
        self.enabled.then(|| proto::ToolDefinition {
            name: "sandbox_exec".into(),
            description: "Execute code through the Supervisor-managed runtime provider and \
                          return {stdout, stderr, exit_code}. Files persist across calls in \
                          the active allocation. Optional 'stdin' is fed to the program. \
                          Languages: python, node, bash."
                .into(),
            args_schema: r#"{"type":"object","properties":{"language":{"type":"string","enum":["python","node","bash"]},"code":{"type":"string"},"stdin":{"type":"string"}},"required":["language","code"],"additionalProperties":false}"#
                .into(),
        })
    }

    pub async fn exec_from_json(&self, request_id: &str, args_json: &str) -> String {
        self.exec_cancellable(request_id, args_json, CancellationToken::new())
            .await
    }

    pub async fn exec_cancellable(
        &self,
        request_id: &str,
        args_json: &str,
        cancel: CancellationToken,
    ) -> String {
        if !self.enabled {
            return error_json("sandbox provider is unavailable");
        }

        if cancel.is_cancelled() {
            return cancelled_json();
        }
        // Finish acquiring the lease even on STOP so it can be released.
        let handle = match self.ensure_handle().await {
            Ok(handle) => handle,
            Err(error) => return error_json(error),
        };
        debug!(
            request_id = %request_id,
            handle = %handle,
            backend = self.backend.as_deref().unwrap_or("unknown"),
            "forwarding sandbox execution to Supervisor"
        );
        let execute = self
            .http
            .post(format!("{}/api/sandbox/{handle}/execute", self.base_url))
            .json(&ExecuteRequest {
                instance_id: &self.scope.instance_id().to_string(),
                session_id: &self.scope.session_id().to_string(),
                request_id,
                args_json,
            })
            .send();
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if let Err(error) = self.cancel_execution(&handle, request_id).await {
                    warn!(%request_id, %error, "Supervisor did not confirm sandbox cancellation");
                    return error_json(error.to_string());
                }
                return cancelled_json();
            }
            response = execute => response,
        };

        match response {
            Ok(response) => match response.error_for_status() {
                Ok(response) => match response.json::<ExecuteResponse>().await {
                    Ok(response) => response.content,
                    Err(error) => error_json(format!("invalid Supervisor response: {error}")),
                },
                Err(error) => error_json(format!("Supervisor rejected execution: {error}")),
            },
            Err(error) => error_json(format!("Supervisor execution request failed: {error}")),
        }
    }

    async fn cancel_execution(&self, handle: &str, request_id: &str) -> anyhow::Result<()> {
        let reply = self
            .http
            .post(format!("{}/api/sandbox/{handle}/cancel", self.base_url))
            .timeout(STATUS_REQUEST_TIMEOUT)
            .json(&serde_json::json!({
                "instance_id": self.scope.instance_id().to_string(),
                "session_id": self.scope.session_id().to_string(),
                "request_id": request_id,
            }))
            .send()
            .await?
            .error_for_status()?
            .json::<ReleaseResponse>()
            .await?;
        anyhow::ensure!(
            reply.ok,
            "{}",
            reply
                .error
                .unwrap_or_else(|| "cancellation rejected".into())
        );
        Ok(())
    }

    pub async fn release(&self) {
        let mut current = self.allocation.lock().await;
        let Some(lease) = current.as_ref() else {
            return;
        };
        let result: Result<ReleaseResponse, String> = async {
            self.http
                .delete(format!("{}/api/sandbox/{}", self.base_url, lease.handle))
                .json(&ReleaseRequest {
                    instance_id: &self.scope.instance_id().to_string(),
                    session_id: &self.scope.session_id().to_string(),
                })
                .send()
                .await
                .map_err(|error| error.to_string())?
                .error_for_status()
                .map_err(|error| error.to_string())?
                .json::<ReleaseResponse>()
                .await
                .map_err(|error| error.to_string())
        }
        .await;
        match result {
            Ok(response) if response.ok => {
                info!(handle = %lease.handle, allocation_id = %lease.allocation_id, "released Supervisor sandbox handle");
                *current = None;
            }
            Ok(response) => {
                warn!(handle = %lease.handle, allocation_id = %lease.allocation_id, error = ?response.error, "Supervisor rejected sandbox release");
            }
            Err(error) => {
                warn!(%error, handle = %lease.handle, allocation_id = %lease.allocation_id, "failed to release Supervisor sandbox handle");
            }
        }
    }

    async fn ensure_handle(&self) -> Result<String, String> {
        let mut current = self.allocation.lock().await;
        if let Some(lease) = current.as_ref() {
            debug!(allocation_id = %lease.allocation_id, handle = %lease.handle, "reusing Supervisor sandbox handle");
            return Ok(lease.handle.clone());
        }
        let allocation_id = uuid::Uuid::new_v4().to_string();

        let response = self
            .http
            .post(format!("{}/api/sandbox/acquire", self.base_url))
            .json(&AcquireRequest {
                instance_id: &self.scope.instance_id().to_string(),
                session_id: &self.scope.session_id().to_string(),
                allocation_id: &allocation_id,
            })
            .send()
            .await
            .map_err(|error| format!("failed to acquire sandbox: {error}"))?
            .error_for_status()
            .map_err(|error| format!("Supervisor rejected sandbox acquisition: {error}"))?
            .json::<AcquireResponse>()
            .await
            .map_err(|error| format!("invalid Supervisor response: {error}"))?;

        let handle = response.handle.ok_or_else(|| {
            response
                .error
                .unwrap_or_else(|| "sandbox unavailable".into())
        })?;

        *current = Some(AllocationLease {
            allocation_id: allocation_id.clone(),
            handle: handle.clone(),
        });
        info!(
            %allocation_id,
            %handle,
            backend = self.backend.as_deref().unwrap_or("unknown"),
            "acquired Supervisor sandbox handle"
        );
        Ok(handle)
    }
}

fn cancelled_json() -> String {
    serde_json::json!({"stdout":"","stderr":"","exit_code":-1,"timed_out":false,
        "cancelled":true,"truncated":false,"error":null})
    .to_string()
}

fn error_json(error: impl Into<String>) -> String {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use kaguya_supervisor::app::SupervisorApp;
    use kaguya_supervisor::config::{ResolvedRuntimeConfig, RuntimeConfig, SandboxConfig};
    use kaguya_supervisor::server;

    use super::*;

    fn test_scope() -> SessionScope {
        SessionScope::parse(
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
        )
        .unwrap()
    }

    fn test_supervisor(scope: SessionScope) -> SupervisorApp {
        SupervisorApp::new(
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
        .unwrap()
    }

    #[tokio::test]
    async fn connect_rejects_another_scope_and_degrades_when_unreachable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            server::serve_on(test_supervisor(test_scope()), listener)
                .await
                .unwrap();
        });
        let error = SandboxClient::connect(format!("http://{addr}"), test_scope())
            .await
            .err()
            .expect("a Supervisor serving another scope is fatal");
        assert!(error.to_string().contains("different instance/session"));
        server_task.abort();

        let unreachable = SandboxClient::connect("http://127.0.0.1:1", test_scope())
            .await
            .unwrap();
        assert!(unreachable.tool_definition().is_none());
    }

    #[tokio::test]
    async fn concurrent_acquisitions_preserve_shared_handle_and_files() {
        let scope = test_scope();
        let app = test_supervisor(scope);
        let router = server::router(app.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = SandboxClient::connect(format!("http://{addr}"), scope)
            .await
            .unwrap();
        let first_request = uuid::Uuid::new_v4().to_string();
        let second_request = uuid::Uuid::new_v4().to_string();
        let outputs = tokio::time::timeout(Duration::from_secs(10), async {
            let (first, second) = tokio::join!(
                client.exec_from_json(
                    &first_request,
                    r#"{"language":"python","code":"open('first.txt','w').write('first')"}"#,
                ),
                client.exec_from_json(
                    &second_request,
                    r#"{"language":"python","code":"open('second.txt','w').write('second')"}"#,
                ),
            );
            let third = client.exec_from_json(
                "third-request",
                r#"{"language":"python","code":"print(open('first.txt').read() + ':' + open('second.txt').read())"}"#,
            ).await;
            [first, second, third]
        }).await;
        server_task.abort();
        app.shutdown_app().await.unwrap();

        let outputs = outputs.expect("concurrent acquisition must complete");
        for output in &outputs {
            let value: serde_json::Value = serde_json::from_str(output).unwrap();
            assert_eq!(value["exit_code"], 0, "{output}");
            assert!(value["error"].is_null(), "{output}");
        }
        let third: serde_json::Value = serde_json::from_str(&outputs[2]).unwrap();
        assert_eq!(third["stdout"].as_str().unwrap().trim(), "first:second");
    }

    #[tokio::test]
    async fn client_uses_supervisor_handle_contract_end_to_end() {
        let scope = test_scope();
        let app = test_supervisor(scope);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            server::serve_on(app, listener).await.unwrap();
        });

        let client = SandboxClient::connect(format!("http://{addr}"), scope)
            .await
            .unwrap();
        assert_eq!(client.backend(), Some("native"));
        assert!(client.tool_definition().is_some());

        let output = client
            .exec_from_json(
                "gateway-client-contract",
                r#"{"language":"python","code":"print('gateway-client')"}"#,
            )
            .await;
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["exit_code"], 0, "{output}");
        assert!(value["stdout"].as_str().unwrap().contains("gateway-client"));

        client.release().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn release_reacquires_allocation_without_replacing_session() {
        let scope = test_scope();
        let app = test_supervisor(scope);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            server::serve_on(app, listener).await.unwrap();
        });

        let client = SandboxClient::connect(format!("http://{addr}"), scope)
            .await
            .unwrap();

        let write = client
            .exec_from_json(
                "session-a",
                r#"{"language":"python","code":"open('secret.txt','w').write('from-a')"}"#,
            )
            .await;
        let write_value: serde_json::Value = serde_json::from_str(&write).unwrap();
        assert_eq!(write_value["exit_code"], 0, "{write}");
        let old_allocation_id = client
            .allocation
            .lock()
            .await
            .as_ref()
            .unwrap()
            .allocation_id
            .clone();
        client.release().await;

        let read_other = client
            .exec_from_json(
                "second-request",
                r#"{"language":"python","code":"import pathlib; print(pathlib.Path('secret.txt').exists())"}"#,
            )
            .await;
        let read_other_value: serde_json::Value = serde_json::from_str(&read_other).unwrap();
        assert_eq!(read_other_value["exit_code"], 0, "{read_other}");
        let new_allocation_id = client
            .allocation
            .lock()
            .await
            .as_ref()
            .unwrap()
            .allocation_id
            .clone();
        assert_ne!(old_allocation_id, new_allocation_id);
        assert!(
            read_other_value["stdout"]
                .as_str()
                .unwrap()
                .contains("False"),
            "{read_other}"
        );

        client.release().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn connect_fails_closed_on_http_error_or_malformed_status_json() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn serve_once(response: &'static str) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
            });
            format!("http://{addr}")
        }

        let scope = test_scope();
        let err_500_url = serve_once(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail",
        )
        .await;
        assert!(
            SandboxClient::connect(err_500_url, scope).await.is_err(),
            "reachable Supervisor returning 500 must fail closed"
        );

        let bad_json_url = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"bad\":true}",
        )
        .await;
        assert!(
            SandboxClient::connect(bad_json_url, scope).await.is_err(),
            "reachable Supervisor returning malformed status JSON must fail closed"
        );
    }
}
