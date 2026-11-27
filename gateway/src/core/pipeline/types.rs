//! Core pipeline data types.
//!
//! [`SessionState`] holds mutable per-session state across event loop
//! iterations. [`PipelineAction`] enumerates every side effect a handler
//! can request — one variant per I/O call, enabling precise test assertions.

use tokio_util::sync::CancellationToken;

use crate::core::types::DispatchKind;
use kaguya_protocol::proto;

/// Mutable session state shared between the orchestrator, handlers,
/// and executor across event loop iterations.
#[derive(Debug)]
pub struct SessionState {
    /// Opaque, non-empty identifier of the active Talker generation, if any.
    pub active_generation_id: Option<String>,
    /// Cancellation token for the active Talker generation, if any.
    pub active_gen: Option<CancellationToken>,
    /// Cancellation token for the active silence timer cascade, if any.
    pub active_silence: Option<CancellationToken>,
    /// Accumulated sentence text from the current response stream.
    pub current_response: String,
    /// Generation ID of the most recent user-intent dispatch.
    pub last_user_generation_id: String,
    /// What kind of round triggered the active dispatch.
    /// Read on `ResponseComplete` to gate memory persistence.
    pub current_dispatch_kind: Option<DispatchKind>,
    /// Last exported memory markdown, used to detect changes for persona push.
    pub last_memory_md: String,
}

impl SessionState {
    /// Initialize state for a new conversation session.
    pub fn new(initial_memory_md: String) -> Self {
        Self {
            active_generation_id: None,
            active_gen: None,
            active_silence: None,
            current_response: String::new(),
            last_user_generation_id: String::new(),
            current_dispatch_kind: None,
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
    pub fn begin_generation(&mut self, generation_id: String, kind: DispatchKind) {
        self.cancel_active_gen();
        self.active_generation_id = Some(generation_id);
        self.current_dispatch_kind = Some(kind);
    }

    /// Cancel and clear the active Talker generation state, if any.
    pub fn cancel_active_gen(&mut self) {
        if let Some(t) = self.active_gen.take() {
            t.cancel();
        }
        self.active_generation_id = None;
        self.current_dispatch_kind = None;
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
    },
    /// Interrupt the specified active generation stream.
    BargeIn {
        generation_id: String,
    },

    // ── Output ──
    SendResponseStarted {
        generation_id: String,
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
        generation_id: String,
        was_interrupted: bool,
    },
    /// Echo voice transcript to WebSocket clients.
    SendUserInput {
        text: String,
    },

    // ── History ──
    AppendUserHistory {
        text: String,
    },
    AppendAssistantHistory {
        text: String,
    },
    /// Record what was spoken before a barge-in interruption.
    AppendAssistantPartialHistory {
        spoken_text: String,
    },
    AppendToolResultHistory {
        tool_name: String,
        content: String,
    },

    // ── Tool / Reasoner ──
    DispatchTool {
        request_id: String,
        tool_name: String,
        args_json: String,
    },
    StartReasoner {
        task_id: String,
        description: String,
    },

    // ── Post-response ──
    /// Persist a (user, assistant) memory pair via RAG.
    EvaluateAndStoreMemory {
        user_input: String,
        assistant_response: String,
        generation_id: String,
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
        assert!(state.last_user_generation_id.is_empty());
        assert!(state.current_dispatch_kind.is_none());
    }

    #[test]
    fn is_generating_reflects_active_gen_or_id() {
        let mut state = SessionState::new(String::new());
        assert!(!state.is_generating());

        state.active_generation_id = Some("gen-1".into());
        assert!(state.is_generating());

        state.active_generation_id = None;
        state.active_gen = Some(CancellationToken::new());
        assert!(state.is_generating());
    }

    #[test]
    fn is_active_generation_treats_id_as_opaque_non_empty_string() {
        let mut state = SessionState::new(String::new());
        assert!(!state.is_active_generation(""));
        assert!(!state.is_active_generation("gen-1"));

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
        state.active_generation_id = Some("gen-1".into());
        state.current_response = "partial".into();
        state.current_dispatch_kind = Some(DispatchKind::Silence);

        state.begin_generation("gen-2".into(), DispatchKind::UserIntent);

        assert!(old_child.is_cancelled());
        assert!(state.active_gen.is_none());
        assert_eq!(state.active_generation_id.as_deref(), Some("gen-2"));
        assert_eq!(state.current_dispatch_kind, Some(DispatchKind::UserIntent));
        assert!(state.current_response.is_empty());
    }

    #[test]
    fn cancel_active_gen_clears_and_cancels() {
        let mut state = SessionState::new(String::new());
        let token = CancellationToken::new();
        let child = token.clone();
        state.active_gen = Some(token);
        state.active_generation_id = Some("gen-1".into());
        state.current_dispatch_kind = Some(DispatchKind::UserIntent);
        state.current_response = "partial".into();

        state.cancel_active_gen();

        assert!(state.active_gen.is_none());
        assert!(state.active_generation_id.is_none());
        assert!(state.current_dispatch_kind.is_none());
        assert!(state.current_response.is_empty());
        assert!(child.is_cancelled());
    }

    #[test]
    fn cancel_active_gen_noop_when_none() {
        let mut state = SessionState::new(String::new());
        state.cancel_active_gen(); // should not panic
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
