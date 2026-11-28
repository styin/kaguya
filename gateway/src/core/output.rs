//! Output Management
//!
//! Projects Talker semantic events and authoritative user inputs into endpoint metadata.
//! Talker owns local audio playback; Gateway does not receive TTS bytes.

use tokio::sync::broadcast;

use crate::core::types::{LiveReplayMeta, MetadataEvent};
use crate::storage::events::{TriggerRef, UserInputChannel};

pub struct OutputManager {
    metadata_tx: broadcast::Sender<MetadataEvent>,
}

impl OutputManager {
    pub fn new(metadata_tx: broadcast::Sender<MetadataEvent>) -> Self {
        Self { metadata_tx }
    }

    pub fn send_sentence(&self, generation_id: &str, text: &str) {
        let _ = self.metadata_tx.send(MetadataEvent {
            event_type: "sentence".into(),
            data: serde_json::json!({ "generation_id": generation_id, "text": text }),
            replay_meta: LiveReplayMeta {
                seq: None,
                generation_id: Some(generation_id.to_string()),
                is_duplicate_echo: false,
            },
        });
    }

    pub fn send_emotion(&self, generation_id: &str, emotion: &str) {
        let _ = self.metadata_tx.send(MetadataEvent {
            event_type: "emotion".into(),
            data: serde_json::json!({ "generation_id": generation_id, "emotion": emotion }),
            replay_meta: LiveReplayMeta {
                seq: None,
                generation_id: Some(generation_id.to_string()),
                is_duplicate_echo: false,
            },
        });
    }

    pub fn send_response_started(
        &self,
        seq: u64,
        generation_id: &str,
        triggered_by: &[TriggerRef],
    ) {
        let _ = self.metadata_tx.send(MetadataEvent {
            event_type: "response_started".into(),
            data: serde_json::json!({
                "seq": seq,
                "generation_id": generation_id,
                "triggered_by": triggered_by,
            }),
            replay_meta: LiveReplayMeta {
                seq: Some(seq),
                generation_id: Some(generation_id.to_string()),
                is_duplicate_echo: false,
            },
        });
    }

    pub fn send_response_complete(
        &self,
        seq: u64,
        generation_id: &str,
        interrupted: bool,
        content: Option<&str>,
        emotions: &[String],
    ) {
        let _ = self.metadata_tx.send(MetadataEvent {
            event_type: "response_complete".into(),
            data: serde_json::json!({
                "seq": seq,
                "generation_id": generation_id,
                "interrupted": interrupted,
                "content": content,
                "emotions": emotions,
            }),
            replay_meta: LiveReplayMeta {
                seq: Some(seq),
                generation_id: Some(generation_id.to_string()),
                is_duplicate_echo: false,
            },
        });
    }

    pub fn send_user_input(&self, seq: u64, input_id: &str, text: &str, channel: UserInputChannel) {
        self.emit_user_input(seq, input_id, text, channel, false);
    }

    /// Re-emit an already-persisted `user_input` row when a duplicate `client_msg_id`
    /// arrives live, bypassing `seq <= up_to_seq` suppression so reconnected clients see the ack.
    pub fn send_user_input_echo(
        &self,
        seq: u64,
        input_id: &str,
        text: &str,
        channel: UserInputChannel,
    ) {
        self.emit_user_input(seq, input_id, text, channel, true);
    }

    fn emit_user_input(
        &self,
        seq: u64,
        input_id: &str,
        text: &str,
        channel: UserInputChannel,
        is_duplicate_echo: bool,
    ) {
        let _ = self.metadata_tx.send(MetadataEvent {
            event_type: "user_input".into(),
            data: serde_json::json!({
                "seq": seq,
                "input_id": input_id,
                "text": text,
                "channel": channel,
            }),
            replay_meta: LiveReplayMeta {
                seq: Some(seq),
                generation_id: None,
                is_duplicate_echo,
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_without_or_with_a_slow_console_never_backpressures_output() {
        let (tx, _) = broadcast::channel(2);
        let output = OutputManager::new(tx.clone());
        for _ in 0..1024 {
            output.send_sentence("generation-1", "no console connected");
        }
        let mut rx = tx.subscribe();
        for _ in 0..4 {
            output.send_sentence("generation-2", "slow console");
        }
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(2))
        ));
        let event = rx.try_recv().unwrap();
        assert_eq!(event.data["generation_id"], "generation-2");
    }
}
