//! Output Management
//!
//! Projects Talker semantic events and authoritative user inputs into endpoint metadata.
//! Talker owns local audio playback; Gateway does not receive TTS bytes.

use tokio::sync::broadcast;

use crate::core::types::MetadataEvent;
use crate::storage::events::{EventOutcome, TriggerRef, UserInputChannel};

pub struct OutputManager {
    metadata_tx: broadcast::Sender<MetadataEvent>,
}

impl OutputManager {
    pub fn new(metadata_tx: broadcast::Sender<MetadataEvent>) -> Self {
        Self { metadata_tx }
    }

    pub fn send_sentence(&self, generation_id: &str, text: &str) {
        let _ = self.metadata_tx.send(MetadataEvent::Sentence {
            generation_id: generation_id.to_string(),
            text: text.to_string(),
        });
    }

    pub fn send_emotion(&self, generation_id: &str, emotion: &str) {
        let _ = self.metadata_tx.send(MetadataEvent::Emotion {
            generation_id: generation_id.to_string(),
            emotion: emotion.to_string(),
        });
    }

    pub fn send_response_started(
        &self,
        seq: u64,
        generation_id: &str,
        triggered_by: &[TriggerRef],
    ) {
        let _ = self.metadata_tx.send(MetadataEvent::ResponseStarted {
            seq,
            generation_id: generation_id.to_string(),
            triggered_by: triggered_by.to_vec(),
        });
    }

    pub fn send_response_complete(
        &self,
        seq: u64,
        generation_id: &str,
        outcome: EventOutcome,
        content: Option<&str>,
        emotions: &[String],
    ) {
        let _ = self.metadata_tx.send(MetadataEvent::ResponseComplete {
            seq,
            generation_id: generation_id.to_string(),
            outcome,
            content: content.map(str::to_string),
            emotions: emotions.to_vec(),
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
        let _ = self.metadata_tx.send(MetadataEvent::UserInput {
            seq,
            input_id: input_id.to_string(),
            text: text.to_string(),
            channel,
            is_duplicate_echo,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::events::TriggerKind;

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
        assert_eq!(
            event,
            MetadataEvent::Sentence {
                generation_id: "generation-2".into(),
                text: "slow console".into(),
            }
        );
    }

    #[test]
    fn metadata_events_preserve_adjacently_tagged_wire_json_and_omit_internal_echo_flag() {
        let cases = vec![
            (
                MetadataEvent::Sentence {
                    generation_id: "gen_1".into(),
                    text: "hello".into(),
                },
                serde_json::json!({
                    "event_type": "sentence",
                    "data": { "generation_id": "gen_1", "text": "hello" }
                }),
            ),
            (
                MetadataEvent::Emotion {
                    generation_id: "gen_1".into(),
                    emotion: "joy".into(),
                },
                serde_json::json!({
                    "event_type": "emotion",
                    "data": { "generation_id": "gen_1", "emotion": "joy" }
                }),
            ),
            (
                MetadataEvent::ResponseStarted {
                    seq: 7,
                    generation_id: "gen_1".into(),
                    triggered_by: vec![TriggerRef {
                        id: "inp_1".into(),
                        kind: TriggerKind::UserInput,
                    }],
                },
                serde_json::json!({
                    "event_type": "response_started",
                    "data": {
                        "seq": 7,
                        "generation_id": "gen_1",
                        "triggered_by": [{ "id": "inp_1", "kind": "user_input" }]
                    }
                }),
            ),
            (
                MetadataEvent::ResponseComplete {
                    seq: 7,
                    generation_id: "gen_1".into(),
                    outcome: EventOutcome::Completed,
                    content: Some("hello".into()),
                    emotions: vec!["joy".into()],
                },
                serde_json::json!({
                    "event_type": "response_complete",
                    "data": {
                        "seq": 7,
                        "generation_id": "gen_1",
                        "outcome": "completed",
                        "content": "hello",
                        "emotions": ["joy"]
                    }
                }),
            ),
            (
                MetadataEvent::UserInput {
                    seq: 6,
                    input_id: "inp_1".into(),
                    text: "hi".into(),
                    channel: UserInputChannel::Typed,
                    is_duplicate_echo: true,
                },
                serde_json::json!({
                    "event_type": "user_input",
                    "data": {
                        "seq": 6,
                        "input_id": "inp_1",
                        "text": "hi",
                        "channel": "typed"
                    }
                }),
            ),
        ];

        for (event, expected) in cases {
            assert_eq!(serde_json::to_value(&event).unwrap(), expected);
        }
    }
}
