//! Core pipeline data types.
//!
//! [`SessionState`] holds mutable per-session state across event loop
//! iterations. [`PipelineAction`] enumerates every side effect a handler
//! can request — one variant per I/O call, enabling precise test assertions.

use tokio_util::sync::CancellationToken;

use crate::core::types::DispatchKind;
use crate::storage::events::{TriggerRef, UserInputChannel};
use kaguya_protocol::proto;

/// Mutable session state shared between the orchestrator, handlers,
/// and executor across event loop iterations.
#[derive(Debug)]
pub struct SessionState {
    /// Opaque, non-empty identifier of the active Talker generation, if any.
    pub active_generation_id: Option<String>,
    /// Authoritative SQLite sequence number of the active Talker generation, if any.
    pub active_generation_seq: Option<u64>,
    /// Trigger records that initiated the active generation.
    pub active_generation_triggers: Vec<TriggerRef>,
    /// Normalized emotion tags emitted during the active generation.
    pub active_generation_emotions: Vec<String>,
    /// Derived memory IDs injected into the active generation's prompt.
    pub active_generation_retrieved_memory_ids: Vec<String>,
    /// `(spoken_text, unspoken_text)` captured if the active generation received `BargeInAck`.
    pub active_generation_barge_in: Option<(String, String)>,
    /// Interruption cause captured for the active generation, if any.
    pub active_generation_interrupt_reason: Option<String>,
    /// Most recently completed (non-interrupted) generation ID, for silence trigger attribution.
    pub last_completed_generation_id: Option<String>,
    /// Cancellation token for the active Talker generation, if any.
    pub active_gen: Option<CancellationToken>,
    /// Cancellation token for the active silence timer cascade, if any.
    pub active_silence: Option<CancellationToken>,
    /// Accumulated sentence text from the current response stream.
    pub current_response: String,
    /// Last exported memory markdown, used to detect changes for persona push.
    pub last_memory_md: String,
}

impl SessionState {
    /// Initialize state for a new conversation session.
    pub fn new(initial_memory_md: String) -> Self {
        Self {
            active_generation_id: None,
            active_generation_seq: None,
            active_generation_triggers: Vec::new(),
            active_generation_emotions: Vec::new(),
            active_generation_retrieved_memory_ids: Vec::new(),
            active_generation_barge_in: None,
            active_generation_interrupt_reason: None,
            last_completed_generation_id: None,
            active_gen: None,
            active_silence: None,
            current_response: String::new(),
            last_memory_md: initial_memory_md,
        }
    }

    /// Returns `true` if a Talker generation is currently in progress.
    pub fn is_generating(&self) -> bool {
        self.active_generation_id.is_some() || self.active_gen.is_some()
    }

    /// Returns `true` when `generation_id` is non-empty and matches the active generation.
    pub fn is_active_generation(&self, generation_id: &str) -> bool {
        !generation_id.is_empty() && self.active_generation_id.as_deref() == Some(generation_id)
    }

    /// Transition session state to a newly dispatched generation, cancelling any prior one.
    pub fn begin_generation(
        &mut self,
        generation_id: String,
        seq: u64,
        triggers: Vec<TriggerRef>,
        retrieved_memory_ids: Vec<String>,
    ) {
        self.cancel_active_gen();
        self.active_generation_id = Some(generation_id);
        self.active_generation_seq = Some(seq);
        self.active_generation_triggers = triggers;
        self.active_generation_retrieved_memory_ids = retrieved_memory_ids;
    }

    /// Cancel and clear the active Talker generation state, if any.
    pub fn cancel_active_gen(&mut self) {
        if let Some(t) = self.active_gen.take() {
            t.cancel();
        }
        self.active_generation_id = None;
        self.active_generation_seq = None;
        self.active_generation_triggers.clear();
        self.active_generation_emotions.clear();
        self.active_generation_retrieved_memory_ids.clear();
        self.active_generation_barge_in = None;
        self.active_generation_interrupt_reason = None;
        self.current_response.clear();
    }

    /// Cancel the active silence timer cascade, if any.
    pub fn cancel_active_silence(&mut self) {
        if let Some(t) = self.active_silence.take() {
            t.cancel();
        }
    }
}

/// A side effect requested by a handler, executed by [`ActionExecutor`](super::ActionExecutor).
///
/// One variant per I/O operation. Handlers return `Vec<PipelineAction>`
/// and never call components directly.
#[derive(Debug, PartialEq)]
pub enum PipelineAction {
    // ── Talker ──
    /// Open a Converse bidi stream. Executor stores the returned
    /// cancellation token in `SessionState::active_gen`.
    DispatchTalker {
        context: proto::GenerationStart,
        kind: DispatchKind,
        trigger_ids: Vec<String>,
    },
    /// Interrupt the specified active generation stream.
    BargeIn {
        generation_id: String,
    },

    // ── Output ──
    SendResponseStarted {
        seq: u64,
        generation_id: String,
        triggered_by: Vec<TriggerRef>,
    },
    SendSentence {
        generation_id: String,
        text: String,
    },
    SendEmotion {
        generation_id: String,
        emotion: String,
    },
    SendResponseComplete {
        seq: u64,
        generation_id: String,
        was_interrupted: bool,
        content: Option<String>,
        emotions: Vec<String>,
    },
    /// Echo user input to WebSocket clients.
    SendUserInput {
        seq: u64,
        input_id: String,
        text: String,
        channel: UserInputChannel,
    },

    // ── Tool / Reasoner ──
    DispatchTool {
        generation_id: String,
        request_id: String,
        tool_name: String,
        args_json: String,
    },
    StartReasoner {
        generation_id: String,
        task_id: String,
        description: String,
    },

    // ── Post-response ──
    /// Persist a (user, assistant) memory pair via RAG linked to authoritative source records.
    EvaluateAndStoreMemory {
        user_input: String,
        assistant_response: String,
        source_record_ids: Vec<String>,
    },
    /// Push updated persona to Talker if memory changed since last response.
    UpdatePersonaIfChanged,
    /// Speculatively prefill the Talker KV cache.
    PrefillCache,

    // ── Silence ──
    /// Start the three-tier silence timer cascade (soft → follow-up → context-shift).
    StartSilenceTimers,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_state_new_initializes_empty() {
        let state = SessionState::new("# Memory".into());
        assert_eq!(state.last_memory_md, "# Memory");
        assert!(state.active_generation_id.is_none());
        assert!(!state.is_generating());
        assert!(state.current_response.is_empty());
        assert!(state.active_generation_triggers.is_empty());
        assert!(state.last_completed_generation_id.is_none());
    }

    #[test]
    fn is_generating_reflects_active_gen_or_id() {
        let mut state = SessionState::new(String::new());
        assert!(!state.is_generating());

        state.active_generation_id = Some("gen_1".into());
        assert!(state.is_generating());

        state.active_generation_id = None;
        state.active_gen = Some(CancellationToken::new());
        assert!(state.is_generating());
    }

    #[test]
    fn is_active_generation_treats_id_as_opaque_non_empty_string() {
        let mut state = SessionState::new(String::new());
        assert!(!state.is_active_generation(""));
        assert!(!state.is_active_generation("gen_1"));

        state.active_generation_id = Some("opaque/id:42".into());
        assert!(state.is_active_generation("opaque/id:42"));
        assert!(!state.is_active_generation("other"));
        assert!(!state.is_active_generation(""));

        state.active_generation_id = Some(String::new());
        assert!(!state.is_active_generation(""));
    }

    #[test]
    fn begin_generation_cancels_prior_and_sets_new_state() {
        let mut state = SessionState::new(String::new());
        let old_token = CancellationToken::new();
        let old_child = old_token.clone();
        state.active_gen = Some(old_token);
        state.active_generation_id = Some("gen_1".into());
        state.current_response = "partial".into();
        state.active_generation_emotions.push("joy".into());

        state.begin_generation(
            "gen_2".into(),
            2,
            vec![TriggerRef {
                id: "inp_1".into(),
                kind: "user_input".into(),
            }],
            vec!["mem_1".into()],
        );

        assert!(old_child.is_cancelled());
        assert!(state.active_gen.is_none());
        assert_eq!(state.active_generation_id.as_deref(), Some("gen_2"));
        assert_eq!(state.active_generation_triggers.len(), 1);
        assert_eq!(state.active_generation_retrieved_memory_ids, vec!["mem_1"]);
        assert!(state.active_generation_emotions.is_empty());
        assert!(state.current_response.is_empty());
    }

    #[test]
    fn cancel_active_gen_clears_and_cancels() {
        let mut state = SessionState::new(String::new());
        let token = CancellationToken::new();
        let child = token.clone();
        state.active_gen = Some(token);
        state.active_generation_id = Some("gen_1".into());
        state.current_response = "partial".into();
        state.active_generation_triggers.push(TriggerRef {
            id: "inp_1".into(),
            kind: "user_input".into(),
        });

        state.cancel_active_gen();

        assert!(state.active_gen.is_none());
        assert!(state.active_generation_id.is_none());
        assert!(state.active_generation_triggers.is_empty());
        assert!(state.current_response.is_empty());
        assert!(child.is_cancelled());
    }

    #[test]
    fn cancel_active_gen_noop_when_none() {
        let mut state = SessionState::new(String::new());
        state.cancel_active_gen();
        assert!(state.active_gen.is_none());
    }

    #[test]
    fn cancel_active_silence_clears_and_cancels() {
        let mut state = SessionState::new(String::new());
        let token = CancellationToken::new();
        let child = token.clone();
        state.active_silence = Some(token);

        state.cancel_active_silence();

        assert!(state.active_silence.is_none());
        assert!(child.is_cancelled());
    }
}
