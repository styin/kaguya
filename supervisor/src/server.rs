use std::convert::Infallible;
use std::net::SocketAddr;

use async_stream::stream;
use axum::{
    extract::{Path, Query, State},
    response::{
        sse::{Event, Sse},
        IntoResponse,
    },
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;

use crate::app::SupervisorApp;
use crate::telemetry::IncomingTelemetryEvent;

#[derive(Debug, Deserialize)]
struct LogsQuery {
    since: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TelemetryQuery {
    since: Option<u64>,
}

pub async fn serve(app: SupervisorApp, addr: SocketAddr) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    serve_on(app, listener).await
}

pub async fn serve_on(app: SupervisorApp, listener: tokio::net::TcpListener) -> anyhow::Result<()> {
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "Kaguya Supervisor listening");
    axum::serve(listener, router(app)).await?;
    Ok(())
}

pub fn router(app: SupervisorApp) -> Router {
    Router::new()
        .route("/api/app/status", get(app_status))
        .route("/api/app/start", post(app_start))
        .route("/api/app/shutdown", post(app_shutdown))
        .route("/api/process/status", get(process_status))
        .route("/api/process/:name/start", post(process_start))
        .route("/api/process/:name/stop", post(process_stop))
        .route("/api/process/:name/restart", post(process_restart))
        .route("/api/sandbox/status", get(sandbox_status))
        .route("/api/sandbox/acquire", post(sandbox_acquire))
        .route("/api/sandbox/:handle/execute", post(sandbox_execute))
        .route("/api/sandbox/:handle", delete(sandbox_release))
        .route("/api/logs", get(logs_since))
        .route("/api/logs/stream", get(logs_stream))
        .route(
            "/api/telemetry/events",
            get(telemetry_since).post(telemetry_ingest),
        )
        .route("/api/telemetry/stream", get(telemetry_stream))
        .route("/api/metrics/snapshot", get(metrics_snapshot))
        .with_state(app)
}

async fn app_status(State(app): State<SupervisorApp>) -> impl IntoResponse {
    Json(app.status().await)
}

async fn app_start(State(app): State<SupervisorApp>) -> impl IntoResponse {
    Json(action_result(app.start_app().await))
}

async fn app_shutdown(State(app): State<SupervisorApp>) -> impl IntoResponse {
    Json(action_result(app.shutdown_app().await))
}

async fn process_status(State(app): State<SupervisorApp>) -> impl IntoResponse {
    Json(app.process_status().await)
}

async fn process_start(
    State(app): State<SupervisorApp>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    Json(action_result(app.start_process(&name).await))
}

async fn process_stop(
    State(app): State<SupervisorApp>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    Json(action_result(app.stop_process(&name).await))
}

async fn process_restart(
    State(app): State<SupervisorApp>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    Json(action_result(app.restart_process(&name).await))
}

#[derive(serde::Serialize)]
struct SandboxStatus {
    enabled: bool,
    backend: String,
    instance_id: String,
    session_id: String,
}

async fn sandbox_status(State(app): State<SupervisorApp>) -> Json<SandboxStatus> {
    let scope = app.scope();
    Json(SandboxStatus {
        enabled: app.sandbox_enabled(),
        backend: app.sandbox_backend().to_string(),
        instance_id: scope.instance_id().to_string(),
        session_id: scope.session_id().to_string(),
    })
}

#[derive(Deserialize)]
struct SandboxAcquireRequest {
    instance_id: String,
    session_id: String,
    allocation_id: String,
}

#[derive(serde::Serialize)]
struct SandboxAcquireResponse {
    handle: Option<String>,
    error: Option<String>,
}

async fn sandbox_acquire(
    State(app): State<SupervisorApp>,
    Json(request): Json<SandboxAcquireRequest>,
) -> Json<SandboxAcquireResponse> {
    let acquired = match app.require_scope(&request.instance_id, &request.session_id) {
        Ok(()) => app.acquire_sandbox(&request.allocation_id).await,
        Err(error) => Err(error),
    };
    match acquired {
        Ok(handle) => Json(SandboxAcquireResponse {
            handle: Some(handle),
            error: None,
        }),
        Err(error) => Json(SandboxAcquireResponse {
            handle: None,
            error: Some(error.to_string()),
        }),
    }
}

#[derive(Deserialize)]
struct SandboxExecuteRequest {
    instance_id: String,
    session_id: String,
    request_id: String,
    args_json: String,
}

#[derive(serde::Serialize)]
struct SandboxExecuteResponse {
    content: String,
}

async fn sandbox_execute(
    State(app): State<SupervisorApp>,
    Path(handle): Path<String>,
    Json(request): Json<SandboxExecuteRequest>,
) -> Json<SandboxExecuteResponse> {
    let content = match app.require_scope(&request.instance_id, &request.session_id) {
        Ok(()) => {
            app.execute_in_sandbox(&handle, &request.request_id, &request.args_json)
                .await
        }
        Err(error) => serde_json::json!({
            "stdout": "", "stderr": "", "exit_code": -1,
            "timed_out": false, "truncated": false,
            "error": error.to_string(),
        })
        .to_string(),
    };
    Json(SandboxExecuteResponse { content })
}

#[derive(Deserialize)]
struct SandboxReleaseRequest {
    instance_id: String,
    session_id: String,
}

async fn sandbox_release(
    State(app): State<SupervisorApp>,
    Path(handle): Path<String>,
    Json(request): Json<SandboxReleaseRequest>,
) -> Json<ActionResult> {
    let released = match app.require_scope(&request.instance_id, &request.session_id) {
        Ok(()) => app.release_sandbox(&handle).await,
        Err(error) => Err(error),
    };
    Json(action_result(released))
}

async fn logs_since(
    State(app): State<SupervisorApp>,
    Query(query): Query<LogsQuery>,
) -> impl IntoResponse {
    Json(app.logs().since(query.since.unwrap_or(0)))
}

async fn logs_stream(
    State(app): State<SupervisorApp>,
) -> Sse<impl futures_core::Stream<Item = Result<Event, Infallible>>> {
    let logs = app.logs();
    let backlog = logs.since(0);
    let mut rx = logs.subscribe();

    let stream = stream! {
        for entry in backlog {
            if let Ok(data) = serde_json::to_string(&entry) {
                yield Ok(Event::default().data(data));
            }
        }

        loop {
            match rx.recv().await {
                Ok(entry) => {
                    if let Ok(data) = serde_json::to_string(&entry) {
                        yield Ok(Event::default().data(data));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    Sse::new(stream)
}

async fn telemetry_ingest(
    State(app): State<SupervisorApp>,
    Json(request): Json<IncomingTelemetryEvent>,
) -> Result<Json<crate::telemetry::TelemetryEvent>, (axum::http::StatusCode, Json<serde_json::Value>)>
{
    let (Some(instance_id), Some(session_id)) = (&request.instance_id, &request.session_id) else {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            Json(
                serde_json::json!({"error": "telemetry instance/session correlation is required"}),
            ),
        ));
    };
    if app.require_scope(instance_id, session_id).is_err() {
        return Err((
            axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "telemetry instance/session correlation mismatch"})),
        ));
    }
    Ok(Json(app.telemetry().emit_incoming(request).await))
}

async fn telemetry_since(
    State(app): State<SupervisorApp>,
    Query(query): Query<TelemetryQuery>,
) -> impl IntoResponse {
    Json(app.telemetry().since(query.since.unwrap_or(0)))
}

async fn telemetry_stream(
    State(app): State<SupervisorApp>,
) -> Sse<impl futures_core::Stream<Item = Result<Event, Infallible>>> {
    let telemetry = app.telemetry();
    let backlog = telemetry.since(0);
    let mut rx = telemetry.subscribe();

    let stream = stream! {
        for entry in backlog {
            if let Ok(data) = serde_json::to_string(&entry) {
                yield Ok(Event::default().data(data));
            }
        }

        loop {
            match rx.recv().await {
                Ok(entry) => {
                    if let Ok(data) = serde_json::to_string(&entry) {
                        yield Ok(Event::default().data(data));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    Sse::new(stream)
}

async fn metrics_snapshot(State(app): State<SupervisorApp>) -> impl IntoResponse {
    Json(app.telemetry().metrics())
}

#[derive(serde::Serialize)]
struct ActionResult {
    ok: bool,
    error: Option<String>,
}

fn action_result(result: anyhow::Result<()>) -> ActionResult {
    match result {
        Ok(()) => ActionResult {
            ok: true,
            error: None,
        },
        Err(error) => ActionResult {
            ok: false,
            error: Some(error.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::{ResolvedRuntimeConfig, RuntimeConfig, SandboxConfig};
    use kaguya_protocol::session_scope::SessionScope;

    fn test_app() -> SupervisorApp {
        SupervisorApp::new(
            ResolvedRuntimeConfig {
                config: RuntimeConfig {
                    profile: Some("test".into()),
                    supervisor_addr: "127.0.0.1:0".into(),
                    sandbox: SandboxConfig::default(),
                    processes: BTreeMap::new(),
                },
                base_dir: ".".into(),
            },
            SessionScope::parse(
                &uuid::Uuid::new_v4().to_string(),
                &uuid::Uuid::new_v4().to_string(),
            )
            .unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn sandbox_control_plane_acquires_executes_and_releases_handle() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(test_app())).await.unwrap();
        });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        let status: serde_json::Value = client
            .get(format!("{base}/api/sandbox/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["enabled"], true);
        // The status reports the served scope in flat snake_case IDs.
        assert!(status.get("instanceId").is_none());
        let instance_id = status["instance_id"].as_str().unwrap().to_string();
        let session_id = status["session_id"].as_str().unwrap().to_string();
        let allocation_id = uuid::Uuid::new_v4().to_string();
        let binding = serde_json::json!({"instance_id": instance_id, "session_id": session_id});
        let other_instance = uuid::Uuid::new_v4().to_string();
        let rejected_acquire: serde_json::Value = client
            .post(format!("{base}/api/sandbox/acquire"))
            .json(&serde_json::json!({
                "instance_id": other_instance,
                "session_id": session_id,
                "allocation_id": uuid::Uuid::new_v4().to_string(),
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(rejected_acquire["handle"].is_null());

        let acquired: serde_json::Value = client
            .post(format!("{base}/api/sandbox/acquire"))
            .json(&serde_json::json!({
                "instance_id": instance_id,
                "session_id": session_id,
                "allocation_id": allocation_id,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let handle = acquired["handle"].as_str().unwrap();

        let rejected_release: serde_json::Value = client
            .delete(format!("{base}/api/sandbox/{handle}"))
            .json(&serde_json::json!({"instance_id": other_instance, "session_id": session_id}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rejected_release["ok"], false);

        let executed: serde_json::Value = client
            .post(format!("{base}/api/sandbox/{handle}/execute"))
            .json(&serde_json::json!({
                "instance_id": instance_id,
                "session_id": session_id,
                "request_id": uuid::Uuid::new_v4().to_string(),
                "args_json": r#"{"language":"python","code":"print('control-plane')"}"#
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let content: serde_json::Value =
            serde_json::from_str(executed["content"].as_str().unwrap()).unwrap();
        assert_eq!(content["exit_code"], 0);
        assert!(content["stdout"]
            .as_str()
            .unwrap()
            .contains("control-plane"));

        let released: serde_json::Value = client
            .delete(format!("{base}/api/sandbox/{handle}"))
            .json(&binding)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(released["ok"], true);
        server.abort();
    }

    #[tokio::test]
    async fn logs_snapshot_exposes_normalized_entries() {
        let app = test_app();
        app.logs().push(
            "voice_stack",
            "stderr",
            "2026-08-15 10:00:00 [voice.listener] WARNING: microphone unavailable",
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(app)).await.unwrap();
        });
        let client = reqwest::Client::new();

        let logs: serde_json::Value = client
            .get(format!("http://{addr}/api/logs"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        assert_eq!(logs[0]["source"], "talker");
        assert_eq!(logs[0]["stream"], "stderr");
        assert_eq!(logs[0]["level"], "WARN");
        assert!(logs[0]["line"]
            .as_str()
            .unwrap()
            .contains("microphone unavailable"));
        server.abort();
    }

    #[tokio::test]
    async fn telemetry_ingest_exposes_events_and_metrics() {
        let app = test_app();
        let instance_id = app.scope().instance_id().to_string();
        let session_id = app.scope().session_id().to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(app)).await.unwrap();
        });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        let event: serde_json::Value = client
            .post(format!("{base}/api/telemetry/events"))
            .json(&serde_json::json!({
                "source": "gateway",
                "kind": "rag.retrieve.completed",
                "instance_id": instance_id,
                "session_id": session_id,
                "generation_id": "generation",
                "fields": {
                    "duration_ms": 9,
                    "fused_hits": 2,
                    "top_score": 0.5
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(event["kind"], "rag.retrieve.completed");
        assert_eq!(event["instance_id"], instance_id);
        assert_eq!(event["session_id"], session_id);
        assert_eq!(event["generation_id"], "generation");
        assert!(event.get("instanceId").is_none());
        assert!(event.get("conversation_id").is_none());
        assert_eq!(event["id"], 1);

        let events: serde_json::Value = client
            .get(format!("{base}/api/telemetry/events"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(events.as_array().unwrap().len(), 1);

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let metrics: serde_json::Value = client
            .get(format!("{base}/api/metrics/snapshot"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(metrics["total_events"], 1);
        assert!(metrics.get("totalEvents").is_none());
        assert_eq!(metrics["rag"]["retrievals"], 1);
        assert_eq!(metrics["rag"]["hits"], 1);
        assert_eq!(metrics["rag"]["last_duration_ms"], 9);
        server.abort();
    }
}
