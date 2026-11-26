//! Conversation History Management
//!
//! In-memory storage of recent conversation messages, including user inputs, assistant responses, and tool results.

use kaguya_protocol::proto;
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Clone)]
pub struct History {
    messages: Arc<RwLock<Vec<proto::ChatMessage>>>,
    max_recent: usize,
}

impl History {
    pub fn new(max_recent: usize) -> Self {
        Self {
            messages: Arc::new(RwLock::new(Vec::new())),
            max_recent,
        }
    }

    pub async fn append_user(&self, text: &str) {
        self.push(proto::Role::User, text, "").await;
    }

    pub async fn append_assistant(&self, text: &str) {
        self.push(proto::Role::Assistant, text, "").await;
    }

    pub async fn append_assistant_partial(&self, spoken: &str) {
        if !spoken.is_empty() {
            self.push(proto::Role::Assistant, spoken, "").await;
        }
    }

    pub async fn append_tool_result(&self, tool_name: &str, result: &str) {
        self.push(proto::Role::Tool, result, tool_name).await;
    }

    /// Return the configured recent message window for prompt snapshots.
    pub async fn recent(&self) -> Vec<proto::ChatMessage> {
        let m = self.messages.read().await;
        let start = m.len().saturating_sub(self.max_recent);
        m[start..].to_vec()
    }

    pub async fn last_user_input(&self) -> Option<String> {
        self.messages
            .read()
            .await
            .iter()
            .rev()
            .find(|m| m.role == proto::Role::User as i32)
            .map(|m| m.content.clone())
    }

    async fn push(&self, role: proto::Role, content: &str, name: &str) {
        let mut m = self.messages.write().await;
        m.push(proto::ChatMessage {
            role: role.into(),
            content: content.to_string(),
            name: name.to_string(),
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
        });
        if m.len() > self.max_recent * 2 {
            let excess = m.len().saturating_sub(self.max_recent);
            m.drain(0..excess);
        }
    }
}
