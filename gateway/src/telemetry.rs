use kaguya_protocol::session_scope::SessionScope;

#[derive(Clone)]
pub struct TelemetryClient {
    base_url: String,
    source: String,
    http: reqwest::Client,
    scope: SessionScope,
}

#[derive(Debug, Default, Clone)]
pub struct TelemetryCorrelation {
    pub input_id: Option<String>,
    pub generation_id: Option<String>,
    pub request_id: Option<String>,
    pub task_id: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct TelemetryPayload {
    source: String,
    kind: String,
    instance_id: String,
    session_id: String,
    input_id: Option<String>,
    generation_id: Option<String>,
    request_id: Option<String>,
    task_id: Option<String>,
    fields: serde_json::Value,
}

impl TelemetryClient {
    pub fn new(
        base_url: impl Into<String>,
        source: impl Into<String>,
        scope: SessionScope,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            source: source.into(),
            http: reqwest::Client::new(),
            scope,
        }
    }

    pub fn emit(
        &self,
        kind: impl Into<String>,
        correlation: TelemetryCorrelation,
        fields: serde_json::Value,
    ) {
        let payload = TelemetryPayload {
            source: self.source.clone(),
            kind: kind.into(),
            instance_id: self.scope.instance_id().to_string(),
            session_id: self.scope.session_id().to_string(),
            input_id: correlation.input_id,
            generation_id: correlation.generation_id,
            request_id: correlation.request_id,
            task_id: correlation.task_id,
            fields,
        };
        let http = self.http.clone();
        let url = format!("{}/api/telemetry/events", self.base_url);
        tokio::spawn(async move {
            if let Err(error) = http.post(url).json(&payload).send().await {
                tracing::debug!(%error, "telemetry event upload failed");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaguya_supervisor::telemetry::IncomingTelemetryEvent;

    #[test]
    fn telemetry_payload_serializes_as_snake_case_and_matches_supervisor_ingest() {
        let scope = SessionScope::parse(
            "01234567-89ab-4cde-8fab-0123456789ab",
            "fedcba98-7654-4321-8fed-cba987654321",
        )
        .unwrap();
        let payload = TelemetryPayload {
            source: "gateway".into(),
            kind: "rag.retrieve.completed".into(),
            instance_id: scope.instance_id().to_string(),
            session_id: scope.session_id().to_string(),
            input_id: Some("inp-1".into()),
            generation_id: Some("gen-1".into()),
            request_id: Some("req-1".into()),
            task_id: Some("tsk-1".into()),
            fields: serde_json::json!({ "duration_ms": 5 }),
        };

        let value = serde_json::to_value(&payload).unwrap();
        assert_eq!(value["instance_id"], scope.instance_id().to_string());
        assert_eq!(value["session_id"], scope.session_id().to_string());
        assert_eq!(value["input_id"], "inp-1");
        assert_eq!(value["generation_id"], "gen-1");
        assert_eq!(value["request_id"], "req-1");
        assert_eq!(value["task_id"], "tsk-1");
        assert!(value.get("instanceId").is_none());
        assert!(value.get("sessionId").is_none());
        assert!(value.get("inputId").is_none());
        assert!(value.get("generationId").is_none());
        assert!(value.get("requestId").is_none());
        assert!(value.get("taskId").is_none());

        let incoming: IncomingTelemetryEvent = serde_json::from_value(value).unwrap();
        assert_eq!(incoming.source, "gateway");
        assert_eq!(incoming.kind, "rag.retrieve.completed");
        assert_eq!(
            incoming.instance_id.as_deref(),
            Some(scope.instance_id().to_string().as_str())
        );
        assert_eq!(
            incoming.session_id.as_deref(),
            Some(scope.session_id().to_string().as_str())
        );
        assert_eq!(incoming.input_id.as_deref(), Some("inp-1"));
        assert_eq!(incoming.generation_id.as_deref(), Some("gen-1"));
        assert_eq!(incoming.request_id.as_deref(), Some("req-1"));
        assert_eq!(incoming.task_id.as_deref(), Some("tsk-1"));
    }
}
