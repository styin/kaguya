//! Core pipeline data types.
//!
//! [`SessionState`] holds mutable per-session state across event loop
//! iterations. [`PipelineAction`] enumerates every side effect a handler
//! can request — one variant per I/O call, enabling precise test assertions.

use tokio_util::sync::CancellationToken;

use crate::core::types::DispatchKind;
use crate::storage::events::{EventOutcome, GenerationCompletion, TriggerRef, UserInputChannel};
use kaguya_protocol::proto;

/// Spoken/unspoken text split reported by Talker's `BargeInAck`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BargeInSnapshot {
    pub spoken: String,
    pub unspoken: String,
}

/// State belonging exclusively to an in-flight Talker generation.
#[derive(Debug)]
pub struct ActiveGeneration {
    /// Opaque, non-empty identifier of the active Talker generation.
    pub id: String,
    /// Authoritative SQLite sequence number of the active Talker generation.
    pub seq: u64,
    /// Trigger records that initiated this generation.
    pub triggers: Vec<TriggerRef>,
    /// Normalized emotion tags emitted during this generation.
    pub emotions: Vec<String>,
    /// Derived memory IDs injected into this generation's prompt.
    pub retrieved_memory_ids: Vec<String>,
    /// Spoken/unspoken split captured if this generation received `BargeInAck`.
    pub barge_in: Option<BargeInSnapshot>,
    /// Interruption cause captured for this generation, if any.
    pub interrupt_reason: Option<String>,
    /// Accumulated sentence text from the current response stream.
    pub response_text: String,
    /// Cancellation token for the active Talker Converse task, attached on dispatch.
    pub cancel_token: Option<CancellationToken>,
}

impl ActiveGeneration {
    pub fn new(
        id: String,
        seq: u64,
        triggers: Vec<TriggerRef>,
        retrieved_memory_ids: Vec<String>,
    ) -> Self {
        Self {
            id,
            seq,
            triggers,
            emotions: Vec::new(),
            retrieved_memory_ids,
            barge_in: None,
            interrupt_reason: None,
            response_text: String::new(),
            cancel_token: None,
        }
    }

    /// Resolve persisted `(spoken_content, unspoken_text)` for completion or preemption.
    pub fn snapshot(&self, interrupted: bool) -> (Option<String>, Option<String>) {
        if interrupted {
            if let Some(barge_in) = &self.barge_in {
                return (
                    (!barge_in.spoken.trim().is_empty())
                        .then(|| barge_in.spoken.trim().to_string()),
                    (!barge_in.unspoken.trim().is_empty())
                        .then(|| barge_in.unspoken.trim().to_string()),
                );
            }
        }
        let acc = self.response_text.trim();
        ((!acc.is_empty()).then(|| acc.to_string()), None)
    }

    /// Build the authoritative SQLite completion payload for this generation.
    pub fn to_completion(
        &self,
        outcome: EventOutcome,
        default_interrupt_reason: Option<&str>,
    ) -> GenerationCompletion {
        let interrupted = outcome == EventOutcome::Interrupted;
        let (content, unspoken_text) = self.snapshot(interrupted);
        let interrupt_reason = if outcome == EventOutcome::Completed {
            None
        } else {
            self.interrupt_reason
                .clone()
                .or_else(|| default_interrupt_reason.map(str::to_string))
        };
        GenerationCompletion {
            generation_id: self.id.clone(),
            outcome,
            content,
            unspoken_text,
            interrupt_reason,
            emotions: self.emotions.clone(),
            retrieved_memory_ids: self.retrieved_memory_ids.clone(),
        }
    }
}

/// Mutable session state shared between the orchestrator, handlers,
/// and executor across event loop iterations.
#[derive(Debug)]
pub struct SessionState {
    /// Active Talker generation, if one is currently in flight.
    pub active_generation: Option<ActiveGeneration>,
    /// Most recently completed (non-interrupted) generation ID, for silence trigger attribution.
    pub last_completed_generation_id: Option<String>,
    /// Cancellation token for the active silence timer cascade, if any.
    pub active_silence: Option<CancellationToken>,
    /// Last exported memory markdown, used to detect changes for persona push.
    pub last_memory_md: String,
}

impl SessionState {
    /// Initialize state for a new conversation session.
    pub fn new(initial_memory_md: String) -> Self {
        Self {
            active_generation: None,
            last_completed_generation_id: None,
            active_silence: None,
            last_memory_md: initial_memory_md,
        }
    }

    /// Returns `true` if a Talker generation is currently in progress.
    pub fn is_generating(&self) -> bool {
        self.active_generation.is_some()
    }

    /// Returns `true` when `generation_id` is non-empty and matches the active generation.
    pub fn is_active_generation(&self, generation_id: &str) -> bool {
        self.active_generation(generation_id).is_some()
    }

    /// Borrow the active generation if `generation_id` is non-empty and matches it.
    pub fn active_generation(&self, generation_id: &str) -> Option<&ActiveGeneration> {
        self.active_generation
            .as_ref()
            .filter(|active| !generation_id.is_empty() && active.id == generation_id)
    }

    /// Mutably borrow the active generation if `generation_id` is non-empty and matches it.
    pub fn active_generation_mut(&mut self, generation_id: &str) -> Option<&mut ActiveGeneration> {
        self.active_generation
            .as_mut()
            .filter(|active| !generation_id.is_empty() && active.id == generation_id)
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
        self.active_generation = Some(ActiveGeneration::new(
            generation_id,
            seq,
            triggers,
            retrieved_memory_ids,
        ));
    }

    /// Cancel and clear the active Talker generation state, if any.
    pub fn cancel_active_gen(&mut self) {
        if let Some(mut active) = self.active_generation.take() {
            if let Some(t) = active.cancel_token.take() {
                t.cancel();
            }
        }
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
    /// cancellation token on `SessionState::active_generation`.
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
        outcome: EventOutcome,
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
    use crate::storage::events::TriggerKind;

    #[test]
    fn session_state_new_initializes_empty() {
        let state = SessionState::new("# Memory".into());
        assert_eq!(state.last_memory_md, "# Memory");
        assert!(state.active_generation.is_none());
        assert!(!state.is_generating());
        assert!(state.last_completed_generation_id.is_none());
    }

    #[test]
    fn is_generating_reflects_active_generation() {
        let mut state = SessionState::new(String::new());
        assert!(!state.is_generating());

        state.begin_generation("gen_1".into(), 1, vec![], vec![]);
        assert!(state.is_generating());

        state.cancel_active_gen();
        assert!(!state.is_generating());
    }

    #[test]
    fn is_active_generation_treats_id_as_opaque_non_empty_string() {
        let mut state = SessionState::new(String::new());
        assert!(!state.is_active_generation(""));
        assert!(!state.is_active_generation("gen_1"));

        state.begin_generation("opaque/id:42".into(), 1, vec![], vec![]);
        assert!(state.is_active_generation("opaque/id:42"));
        assert!(!state.is_active_generation("other"));
        assert!(!state.is_active_generation(""));

        state.begin_generation(String::new(), 2, vec![], vec![]);
        assert!(!state.is_active_generation(""));
    }

    #[test]
    fn begin_generation_cancels_prior_and_sets_new_state() {
        let mut state = SessionState::new(String::new());
        let old_token = CancellationToken::new();
        let old_child = old_token.clone();
        state.begin_generation("gen_1".into(), 1, vec![], vec![]);
        let prev = state.active_generation.as_mut().unwrap();
        prev.cancel_token = Some(old_token);
        prev.response_text = "partial".into();
        prev.emotions.push("joy".into());

        state.begin_generation(
            "gen_2".into(),
            2,
            vec![TriggerRef {
                id: "inp_1".into(),
                kind: TriggerKind::UserInput,
            }],
            vec!["mem_1".into()],
        );

        assert!(old_child.is_cancelled());
        let active = state.active_generation.as_ref().unwrap();
        assert!(active.cancel_token.is_none());
        assert_eq!(active.id, "gen_2");
        assert_eq!(active.seq, 2);
        assert_eq!(active.triggers.len(), 1);
        assert_eq!(active.retrieved_memory_ids, vec!["mem_1"]);
        assert!(active.emotions.is_empty());
        assert!(active.response_text.is_empty());
    }

    #[test]
    fn cancel_active_gen_clears_and_cancels() {
        let mut state = SessionState::new(String::new());
        let token = CancellationToken::new();
        let child = token.clone();
        state.begin_generation(
            "gen_1".into(),
            1,
            vec![TriggerRef {
                id: "inp_1".into(),
                kind: TriggerKind::UserInput,
            }],
            vec![],
        );
        let active = state.active_generation.as_mut().unwrap();
        active.cancel_token = Some(token);
        active.response_text = "partial".into();

        state.cancel_active_gen();

        assert!(state.active_generation.is_none());
        assert!(child.is_cancelled());
    }

    #[test]
    fn cancel_active_gen_noop_when_none() {
        let mut state = SessionState::new(String::new());
        state.cancel_active_gen();
        assert!(state.active_generation.is_none());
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
