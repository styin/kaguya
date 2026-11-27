//! Pipeline handlers — pure decision functions for each event variant.
//!
//! Each handler takes `&mut SessionState` plus pre-fetched data and returns
//! `Vec<PipelineAction>`. The orchestrator in `run.rs` pre-fetches
//! async data (history, tools, retrieval), calls the handler, then
//! passes the returned actions to the executor.

use std::time::Duration;

use uuid::Uuid;

use crate::core::context;
use crate::core::types::{ActiveTask, DispatchKind};
use kaguya_protocol::proto;

use super::types::{PipelineAction, SessionState};

/// Reset the response buffer and notify clients. Called on `ResponseStarted`.
pub fn handle_response_started(
    state: &mut SessionState,
    generation_id: &str,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    state.current_response.clear();
    vec![PipelineAction::SendResponseStarted {
        generation_id: generation_id.to_string(),
    }]
}

/// Accumulate sentence text and forward to output. Called on `Sentence`.
pub fn handle_sentence(
    state: &mut SessionState,
    generation_id: &str,
    text: &str,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    state.current_response.push_str(text);
    state.current_response.push(' ');
    vec![PipelineAction::SendSentence {
        generation_id: generation_id.to_string(),
        text: text.to_string(),
    }]
}

/// Forward emotion tag to output. Called on `Emotion`.
pub fn handle_emotion(
    state: &SessionState,
    generation_id: &str,
    emotion: &str,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    vec![PipelineAction::SendEmotion {
        generation_id: generation_id.to_string(),
        emotion: emotion.to_string(),
    }]
}

/// Dispatch a known tool or reject an unknown one inline. Rejecting
/// appends an error tool result to history instead of round-tripping
/// through P3, which would cause a spurious continuation dispatch.
pub fn handle_tool_request(
    state: &SessionState,
    generation_id: &str,
    tool_name: &str,
    request_id: &str,
    args_json: &str,
    tool_exists: bool,
    available_tools: &str,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    if tool_exists {
        vec![PipelineAction::DispatchTool {
            request_id: request_id.to_string(),
            tool_name: tool_name.to_string(),
            args_json: args_json.to_string(),
        }]
    } else {
        let err = serde_json::json!({
            "error": format!(
                "Unknown tool '{}'. Available tools: {}",
                tool_name, available_tools,
            ),
        })
        .to_string();
        vec![PipelineAction::AppendToolResultHistory {
            tool_name: tool_name.to_string(),
            content: err,
        }]
    }
}

/// Start a Reasoner task. Called on `DelegateRequest`.
pub fn handle_delegate_request(
    state: &SessionState,
    generation_id: &str,
    task_id: &str,
    description: &str,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    vec![PipelineAction::StartReasoner {
        task_id: task_id.to_string(),
        description: description.to_string(),
    }]
}

/// Record partial spoken text (if any). Called on `BargeInAck`.
pub fn handle_barge_in_ack(
    state: &SessionState,
    generation_id: &str,
    spoken_text: &str,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    let mut actions = Vec::new();
    if !spoken_text.is_empty() {
        actions.push(PipelineAction::AppendAssistantPartialHistory {
            spoken_text: spoken_text.to_string(),
        });
    }
    actions
}

/// Finalize a Talker response. On non-interrupted completions: appends
/// assistant history, conditionally persists a RAG memory (only for
/// `UserIntent` rounds), updates persona, and prefills cache. Always
/// resets generation state and restarts silence timers.
pub fn handle_response_complete(
    state: &mut SessionState,
    generation_id: &str,
    was_interrupted: bool,
    last_user_input: Option<String>,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    let mut actions = Vec::new();

    if !was_interrupted {
        let text = state.current_response.trim().to_string();
        if !text.is_empty() {
            actions.push(PipelineAction::AppendAssistantHistory { text: text.clone() });

            // Only UserIntent rounds carry a fresh (user, assistant) pair
            // worth persisting. See `DispatchKind::should_persist_memory`.
            let persist = state
                .current_dispatch_kind
                .map(|k| k.should_persist_memory())
                .unwrap_or(false);
            if persist {
                if let Some(ui) = last_user_input {
                    actions.push(PipelineAction::EvaluateAndStoreMemory {
                        user_input: ui,
                        assistant_response: text,
                        generation_id: generation_id.to_string(),
                    });
                }
            }
        }

        actions.push(PipelineAction::UpdatePersonaIfChanged);
        actions.push(PipelineAction::PrefillCache);
    }

    // Reset generation state regardless of interruption.
    state.cancel_active_silence();
    actions.push(PipelineAction::StartSilenceTimers);
    state.cancel_active_gen();

    actions.push(PipelineAction::SendResponseComplete {
        generation_id: generation_id.to_string(),
        was_interrupted,
    });

    actions
}

/// P1: Process a user intent (voice transcript or text command).
/// Echoes voice input and cancels silence regardless of Talker readiness.
/// Appends history, builds context, and dispatches only when Talker is ready.
pub fn handle_user_intent(
    state: &mut SessionState,
    text: &str,
    is_voice: bool,
    talker_ready: bool,
    retrieval: Vec<proto::RetrievalResult>,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    let mut actions = Vec::new();

    // Voice transcripts are echoed to WS for dev-console display.
    if is_voice {
        actions.push(PipelineAction::SendUserInput {
            text: text.to_string(),
        });
    }

    // Cancel silence regardless of Talker readiness — the user spoke,
    // so a stale silence timer must not fire a proactive response.
    state.cancel_active_silence();

    if !talker_ready {
        return actions;
    }
    actions.push(PipelineAction::AppendUserHistory {
        text: text.to_string(),
    });

    let generation_id = Uuid::new_v4().to_string();
    state.last_user_generation_id = generation_id.clone();

    let ctx = context::assemble_from_data(
        &generation_id,
        text,
        history,
        &state.last_memory_md,
        retrieval,
        tools,
        active_tasks,
    );

    state.begin_generation(generation_id, DispatchKind::UserIntent);
    actions.push(PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::UserIntent,
    });

    actions
}

/// P2: Barge-in on speech start — cancel silence and interrupt the active Talker generation.
pub fn handle_vad_speech_start(state: &mut SessionState) -> Vec<PipelineAction> {
    state.cancel_active_silence();
    match state.active_generation_id.clone() {
        Some(generation_id) => vec![PipelineAction::BargeIn { generation_id }],
        None => vec![],
    }
}

/// P3: Record a tool result in history and dispatch a continuation to Talker.
pub fn handle_tool_result(
    state: &mut SessionState,
    request_id: &str,
    tool_name: &str,
    content: &str,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    let mut actions = Vec::new();

    actions.push(PipelineAction::AppendToolResultHistory {
        tool_name: tool_name.to_string(),
        content: content.to_string(),
    });

    if talker_ready {
        let generation_id = Uuid::new_v4().to_string();
        let ctx = context::with_tool_result_from_data(
            &generation_id,
            request_id,
            content,
            history,
            &state.last_memory_md,
            tools,
            active_tasks,
        );
        state.begin_generation(generation_id, DispatchKind::ToolResult);
        actions.push(PipelineAction::DispatchTalker {
            context: ctx,
            kind: DispatchKind::ToolResult,
        });
    } else {
        state.cancel_active_gen();
    }

    actions
}

/// P3: Narrate a reasoner step to the user. Suppressed if the narration
/// filter rejects it or a generation is already active.
pub fn handle_reasoner_step(
    state: &mut SessionState,
    task_id: &str,
    description: &str,
    should_narrate: bool,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
) -> Vec<PipelineAction> {
    if !should_narrate || state.is_generating() || !talker_ready {
        return vec![];
    }

    let generation_id = Uuid::new_v4().to_string();
    let ctx = context::for_narration_from_data(
        &generation_id,
        task_id,
        description,
        history,
        &state.last_memory_md,
    );

    state.begin_generation(generation_id, DispatchKind::ReasonerNarration);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::ReasonerNarration,
    }]
}

/// P3: Record a completed reasoner summary and dispatch continuation to Talker.
pub fn handle_reasoner_completed(
    state: &mut SessionState,
    task_id: &str,
    summary: &str,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    let mut actions = Vec::new();

    actions.push(PipelineAction::AppendToolResultHistory {
        tool_name: task_id.to_string(),
        content: summary.to_string(),
    });

    if talker_ready {
        let generation_id = Uuid::new_v4().to_string();
        let ctx = context::with_reasoner_result_from_data(
            &generation_id,
            task_id,
            summary,
            history,
            &state.last_memory_md,
            tools,
            active_tasks,
        );
        state.begin_generation(generation_id, DispatchKind::ReasonerResult);
        actions.push(PipelineAction::DispatchTalker {
            context: ctx,
            kind: DispatchKind::ReasonerResult,
        });
    } else {
        state.cancel_active_gen();
    }

    actions
}

/// Record a failed delegation and ask Talker to explain its actual failure.
pub fn handle_reasoner_failed(
    state: &mut SessionState,
    failure: proto::ReasonerFailure,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    let mut actions = vec![PipelineAction::AppendToolResultHistory {
        tool_name: failure.task_id.clone(),
        content: format!("Task failed ({}): {}", failure.code, failure.message),
    }];
    if talker_ready {
        let generation_id = Uuid::new_v4().to_string();
        state.begin_generation(generation_id.clone(), DispatchKind::ReasonerFailure);
        actions.push(PipelineAction::DispatchTalker {
            context: context::with_reasoner_failure_from_data(
                &generation_id,
                failure,
                history,
                &state.last_memory_md,
                tools,
                active_tasks,
            ),
            kind: DispatchKind::ReasonerFailure,
        });
    } else {
        state.cancel_active_gen();
    }
    actions
}

/// P4: Proactive re-engagement after silence. Gated by config and
/// suppressed when a generation is already active.
pub fn handle_silence(
    state: &mut SessionState,
    duration: Duration,
    silence_enabled: bool,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
) -> Vec<PipelineAction> {
    if !silence_enabled || state.is_generating() || !talker_ready {
        return vec![];
    }

    let generation_id = Uuid::new_v4().to_string();
    let ctx = context::for_silence_from_data(
        &generation_id,
        duration,
        history,
        &state.last_memory_md,
        tools,
    );

    state.begin_generation(generation_id, DispatchKind::Silence);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::Silence,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_state() -> SessionState {
        SessionState::new("# Memory".into())
    }

    // ── TalkerOutput handlers ──────────────────────────────────────

    #[test]
    fn reasoner_failure_is_recorded_and_dispatched_as_failure() {
        let mut state = fresh_state();
        let failure = proto::ReasonerFailure {
            task_id: "task-1".into(),
            message: "unavailable".into(),
            code: -1,
        };
        let actions =
            handle_reasoner_failed(&mut state, failure.clone(), true, vec![], vec![], &[]);
        assert!(
            matches!(&actions[0], PipelineAction::AppendToolResultHistory { content, .. }
            if content == "Task failed (-1): unavailable")
        );
        assert!(
            matches!(&actions[1], PipelineAction::DispatchTalker { context, kind }
            if *kind == DispatchKind::ReasonerFailure
                && context.trigger == Some(proto::generation_start::Trigger::ReasonerFailure(failure)))
        );
        assert!(!state.current_dispatch_kind.unwrap().should_persist_memory());
    }

    #[test]
    fn response_started_clears_response_buffer() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-1".into());
        state.current_response = "stale text".into();

        let actions = handle_response_started(&mut state, "gen-1");

        assert!(state.current_response.is_empty());
        assert_eq!(
            actions,
            vec![PipelineAction::SendResponseStarted {
                generation_id: "gen-1".into()
            }]
        );
    }

    #[test]
    fn sentence_accumulates_in_response_buffer() {
        let mut state = fresh_state();
        state.active_generation_id = Some("generation-1".into());

        handle_sentence(&mut state, "generation-1", "Hello");
        let actions = handle_sentence(&mut state, "generation-1", "world");

        assert_eq!(state.current_response, "Hello world ");
        assert_eq!(
            actions,
            vec![PipelineAction::SendSentence {
                generation_id: "generation-1".into(),
                text: "world".into()
            }]
        );
    }

    #[test]
    fn emotion_returns_send_emotion() {
        let mut state = fresh_state();
        state.active_generation_id = Some("generation-1".into());
        let actions = handle_emotion(&state, "generation-1", "happy");
        assert_eq!(
            actions,
            vec![PipelineAction::SendEmotion {
                generation_id: "generation-1".into(),
                emotion: "happy".into()
            }]
        );
    }

    #[test]
    fn tool_request_dispatches_known_tool() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-1".into());
        let actions = handle_tool_request(
            &state,
            "gen-1",
            "search",
            "req-1",
            "{}",
            true,
            "search, calc",
        );
        assert_eq!(
            actions,
            vec![PipelineAction::DispatchTool {
                request_id: "req-1".into(),
                tool_name: "search".into(),
                args_json: "{}".into(),
            }]
        );
    }

    #[test]
    fn tool_request_rejects_unknown_tool() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-1".into());
        let actions = handle_tool_request(
            &state,
            "gen-1",
            "hallucinated",
            "req-2",
            "{}",
            false,
            "search, calc",
        );
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            PipelineAction::AppendToolResultHistory { tool_name, content } => {
                assert_eq!(tool_name, "hallucinated");
                assert!(content.contains("Unknown tool"));
                assert!(content.contains("search, calc"));
            }
            other => panic!("expected AppendToolResultHistory, got {other:?}"),
        }
    }

    #[test]
    fn delegate_request_starts_reasoner() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-1".into());
        let actions = handle_delegate_request(&state, "gen-1", "task-1", "summarize inbox");
        assert_eq!(
            actions,
            vec![PipelineAction::StartReasoner {
                task_id: "task-1".into(),
                description: "summarize inbox".into(),
            }]
        );
    }

    #[test]
    fn barge_in_ack_appends_partial_when_nonempty() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-1".into());
        let actions = handle_barge_in_ack(&state, "gen-1", "I was say");
        assert_eq!(
            actions,
            vec![PipelineAction::AppendAssistantPartialHistory {
                spoken_text: "I was say".into()
            },]
        );
    }

    #[test]
    fn barge_in_ack_skips_partial_when_empty() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-1".into());
        let actions = handle_barge_in_ack(&state, "gen-1", "");
        assert!(actions.is_empty());
    }

    // ── ResponseComplete ───────────────────────────────────────────

    #[test]
    fn response_complete_persists_memory_only_for_user_intent() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-abc".into());
        state.current_response = "The answer is 42. ".into();
        state.current_dispatch_kind = Some(DispatchKind::UserIntent);
        state.last_user_generation_id = "gen-abc".into();

        let actions = handle_response_complete(
            &mut state,
            "gen-abc",
            false,
            Some("What is the meaning?".into()),
        );

        assert!(actions.contains(&PipelineAction::AppendAssistantHistory {
            text: "The answer is 42.".into(),
        }));
        assert!(actions
            .iter()
            .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })));
        assert!(actions.contains(&PipelineAction::UpdatePersonaIfChanged));
        assert!(actions.contains(&PipelineAction::PrefillCache));
    }

    #[test]
    fn response_complete_skips_memory_for_tool_result_dispatch() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-xyz".into());
        state.current_response = "Tool says hello. ".into();
        state.current_dispatch_kind = Some(DispatchKind::ToolResult);

        let actions =
            handle_response_complete(&mut state, "gen-xyz", false, Some("old user input".into()));

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })));
        // Should still append assistant history and prefill.
        assert!(actions.contains(&PipelineAction::AppendAssistantHistory {
            text: "Tool says hello.".into(),
        }));
    }

    #[test]
    fn response_complete_skips_all_post_response_when_interrupted() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-int".into());
        state.current_response = "partial ".into();
        state.current_dispatch_kind = Some(DispatchKind::UserIntent);

        let actions = handle_response_complete(&mut state, "gen-int", true, None);

        // No assistant history, no memory, no prefill.
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::AppendAssistantHistory { .. })));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })));
        assert!(!actions.contains(&PipelineAction::PrefillCache));

        // Still resets silence and sends complete.
        assert!(actions.contains(&PipelineAction::StartSilenceTimers));
        assert!(actions.contains(&PipelineAction::SendResponseComplete {
            generation_id: "gen-int".into(),
            was_interrupted: true,
        }));
    }

    #[test]
    fn response_complete_resets_generation_state() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-r".into());
        state.current_response = "text ".into();
        state.current_dispatch_kind = Some(DispatchKind::UserIntent);
        state.active_gen = Some(tokio_util::sync::CancellationToken::new());

        let _ = handle_response_complete(&mut state, "gen-r", false, None);

        assert!(state.active_gen.is_none());
        assert!(state.active_generation_id.is_none());
        assert!(state.current_dispatch_kind.is_none());
        assert!(state.current_response.is_empty());
    }

    // ── P1: User Intent ────────────────────────────────────────────

    #[test]
    fn user_intent_dispatches_when_talker_ready() {
        let mut state = fresh_state();

        let actions = handle_user_intent(
            &mut state,
            "hello world",
            true, // is_voice
            true, // talker_ready
            vec![],
            vec![],
            vec![],
            &[],
        );

        // Should echo voice input.
        assert!(actions.contains(&PipelineAction::SendUserInput {
            text: "hello world".into(),
        }));
        // Should append to history.
        assert!(actions.contains(&PipelineAction::AppendUserHistory {
            text: "hello world".into(),
        }));
        // Should dispatch.
        assert!(actions.iter().any(|a| matches!(
            a,
            PipelineAction::DispatchTalker {
                kind: DispatchKind::UserIntent,
                ..
            }
        )));
        assert_eq!(state.current_dispatch_kind, Some(DispatchKind::UserIntent));
    }

    #[test]
    fn user_intent_skips_dispatch_when_talker_not_ready() {
        let mut state = fresh_state();

        let actions = handle_user_intent(
            &mut state,
            "hello",
            false, // not voice
            false, // talker NOT ready
            vec![],
            vec![],
            vec![],
            &[],
        );

        // No dispatch, no history append.
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::DispatchTalker { .. })));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::AppendUserHistory { .. })));
        assert!(state.current_dispatch_kind.is_none());
    }

    #[test]
    fn voice_user_intent_echoes_when_talker_not_ready() {
        let mut state = fresh_state();

        let actions = handle_user_intent(
            &mut state,
            "voice hello",
            true,  // is_voice
            false, // talker NOT ready
            vec![],
            vec![],
            vec![],
            &[],
        );

        assert!(actions.contains(&PipelineAction::SendUserInput {
            text: "voice hello".into(),
        }));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::DispatchTalker { .. })));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::AppendUserHistory { .. })));
        assert!(state.current_dispatch_kind.is_none());
    }

    #[test]
    fn user_intent_text_command_does_not_echo() {
        let mut state = fresh_state();

        let actions = handle_user_intent(
            &mut state,
            "typed input",
            false, // NOT voice → no echo
            true,
            vec![],
            vec![],
            vec![],
            &[],
        );

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::SendUserInput { .. })));
    }

    #[test]
    fn user_intent_cancels_active_silence() {
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_silence = Some(token);

        let _ = handle_user_intent(&mut state, "hi", false, true, vec![], vec![], vec![], &[]);

        assert!(state.active_silence.is_none());
        assert!(child.is_cancelled());
    }

    // ── P2: VAD ────────────────────────────────────────────────────

    #[test]
    fn vad_speech_start_triggers_barge_in_when_active() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-active".into());

        let actions = handle_vad_speech_start(&mut state);

        assert_eq!(
            actions,
            vec![PipelineAction::BargeIn {
                generation_id: "gen-active".into(),
            }]
        );
    }

    #[test]
    fn vad_speech_start_idle_does_not_emit_barge_in() {
        let mut state = fresh_state();

        let actions = handle_vad_speech_start(&mut state);

        assert!(actions.is_empty());
    }

    #[test]
    fn vad_speech_start_cancels_silence() {
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_silence = Some(token);

        let _ = handle_vad_speech_start(&mut state);

        assert!(child.is_cancelled());
    }

    // ── P3: Tool Result ────────────────────────────────────────────

    #[test]
    fn tool_result_dispatches_when_ready() {
        let mut state = fresh_state();

        let actions = handle_tool_result(
            &mut state,
            "req-1",
            "search",
            "result data",
            true, // talker_ready
            vec![],
            vec![],
            &[],
        );

        assert!(actions.contains(&PipelineAction::AppendToolResultHistory {
            tool_name: "search".into(),
            content: "result data".into(),
        }));
        assert!(actions.iter().any(|a| matches!(
            a,
            PipelineAction::DispatchTalker {
                kind: DispatchKind::ToolResult,
                ..
            }
        )));
        assert_eq!(state.current_dispatch_kind, Some(DispatchKind::ToolResult));
    }

    #[test]
    fn tool_result_clears_dispatch_kind_when_not_ready() {
        let mut state = fresh_state();

        let actions = handle_tool_result(
            &mut state,
            "req-1",
            "search",
            "data",
            false, // NOT ready
            vec![],
            vec![],
            &[],
        );

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::DispatchTalker { .. })));
        assert!(state.current_dispatch_kind.is_none());
    }

    // ── P3: Reasoner Step ──────────────────────────────────────────

    #[test]
    fn reasoner_step_dispatches_narration_when_idle() {
        let mut state = fresh_state();

        let actions = handle_reasoner_step(
            &mut state,
            "task-1",
            "analyzing data",
            true, // should_narrate
            true, // talker_ready
            vec![],
        );

        assert!(actions.iter().any(|a| matches!(
            a,
            PipelineAction::DispatchTalker {
                kind: DispatchKind::ReasonerNarration,
                ..
            }
        )));
    }

    #[test]
    fn reasoner_step_skipped_when_narration_filtered() {
        let mut state = fresh_state();

        let actions = handle_reasoner_step(
            &mut state,
            "task-1",
            "step 2",
            false, // filtered out
            true,
            vec![],
        );

        assert!(actions.is_empty());
    }

    #[test]
    fn reasoner_step_skipped_when_generating() {
        let mut state = fresh_state();
        state.active_gen = Some(tokio_util::sync::CancellationToken::new());

        let actions = handle_reasoner_step(&mut state, "task-1", "step 3", true, true, vec![]);

        assert!(actions.is_empty());
    }

    // ── P3: Reasoner Completed ─────────────────────────────────────

    #[test]
    fn reasoner_completed_dispatches_when_ready() {
        let mut state = fresh_state();

        let actions = handle_reasoner_completed(
            &mut state,
            "task-1",
            "summary text",
            true,
            vec![],
            vec![],
            &[],
        );

        assert!(actions.contains(&PipelineAction::AppendToolResultHistory {
            tool_name: "task-1".into(),
            content: "summary text".into(),
        }));
        assert!(actions.iter().any(|a| matches!(
            a,
            PipelineAction::DispatchTalker {
                kind: DispatchKind::ReasonerResult,
                ..
            }
        )));
    }

    // ── P4: Silence ────────────────────────────────────────────────

    #[test]
    fn silence_dispatches_when_enabled_and_idle() {
        let mut state = fresh_state();

        let actions = handle_silence(
            &mut state,
            Duration::from_secs(30),
            true, // enabled
            true, // talker_ready
            vec![],
            vec![],
        );

        assert!(actions.iter().any(|a| matches!(
            a,
            PipelineAction::DispatchTalker {
                kind: DispatchKind::Silence,
                ..
            }
        )));
    }

    #[test]
    fn silence_suppressed_when_disabled() {
        let mut state = fresh_state();

        let actions = handle_silence(
            &mut state,
            Duration::from_secs(30),
            false, // disabled
            true,
            vec![],
            vec![],
        );

        assert!(actions.is_empty());
    }

    #[test]
    fn silence_suppressed_when_generating() {
        let mut state = fresh_state();
        state.active_gen = Some(tokio_util::sync::CancellationToken::new());

        let actions = handle_silence(
            &mut state,
            Duration::from_secs(30),
            true,
            true,
            vec![],
            vec![],
        );

        assert!(actions.is_empty());
    }

    #[test]
    fn silence_clears_dispatch_kind_when_not_ready() {
        let mut state = fresh_state();

        let actions = handle_silence(
            &mut state,
            Duration::from_secs(30),
            true,
            false, // NOT ready
            vec![],
            vec![],
        );

        assert!(actions.is_empty());
        assert!(state.current_dispatch_kind.is_none());
    }

    // ── Stress tests: edge cases and state mutation correctness ────

    #[test]
    fn response_complete_empty_response_does_not_persist_memory() {
        // Regression: empty assistant_response should not be written to RAG.
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-empty".into());
        state.current_response = "   ".into(); // whitespace only
        state.current_dispatch_kind = Some(DispatchKind::UserIntent);
        state.last_user_generation_id = "gen-empty".into();

        let actions = handle_response_complete(
            &mut state,
            "gen-empty",
            false,
            Some("user said something".into()),
        );

        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, PipelineAction::AppendAssistantHistory { .. })),
            "should not append empty assistant history"
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })),
            "should not persist empty assistant response to memory"
        );
        // Post-response persona + prefill still fire.
        assert!(actions.contains(&PipelineAction::UpdatePersonaIfChanged));
        assert!(actions.contains(&PipelineAction::PrefillCache));
    }

    #[test]
    fn response_complete_no_dispatch_kind_skips_memory() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-none".into());
        state.current_response = "answer text ".into();
        state.current_dispatch_kind = None; // e.g. stale state

        let actions =
            handle_response_complete(&mut state, "gen-none", false, Some("user question".into()));

        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })),
            "None dispatch kind → persist=false → no memory write"
        );
        // History should still be appended for non-empty text.
        assert!(actions.contains(&PipelineAction::AppendAssistantHistory {
            text: "answer text".into(),
        }));
    }

    #[test]
    fn response_complete_user_intent_no_last_user_input_skips_memory() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-nui".into());
        state.current_response = "answer ".into();
        state.current_dispatch_kind = Some(DispatchKind::UserIntent);

        let actions = handle_response_complete(
            &mut state, "gen-nui", false, None, // no last_user_input
        );

        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })),
            "persist=true but no user input → no memory write"
        );
    }

    #[test]
    fn response_complete_action_ordering() {
        // Verify the exact action sequence for a non-interrupted UserIntent round.
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-ord".into());
        state.current_response = "response text ".into();
        state.current_dispatch_kind = Some(DispatchKind::UserIntent);
        state.last_user_generation_id = "gen-ord".into();

        let actions =
            handle_response_complete(&mut state, "gen-ord", false, Some("user msg".into()));

        // Expected order:
        //  0: AppendAssistantHistory
        //  1: EvaluateAndStoreMemory
        //  2: UpdatePersonaIfChanged
        //  3: PrefillCache
        //  4: StartSilenceTimers
        //  5: SendResponseComplete
        assert!(
            matches!(&actions[0], PipelineAction::AppendAssistantHistory { .. }),
            "action[0] should be AppendAssistantHistory, got {:?}",
            actions[0]
        );
        assert!(
            matches!(&actions[1], PipelineAction::EvaluateAndStoreMemory { .. }),
            "action[1] should be EvaluateAndStoreMemory, got {:?}",
            actions[1]
        );
        assert_eq!(actions[2], PipelineAction::UpdatePersonaIfChanged);
        assert_eq!(actions[3], PipelineAction::PrefillCache);
        assert_eq!(actions[4], PipelineAction::StartSilenceTimers);
        assert!(
            matches!(
                &actions[5],
                PipelineAction::SendResponseComplete {
                    was_interrupted: false,
                    ..
                }
            ),
            "action[5] should be SendResponseComplete"
        );
        assert_eq!(actions.len(), 6);
    }

    #[test]
    fn user_intent_cancels_active_gen() {
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_gen = Some(token);

        let _ = handle_user_intent(
            &mut state,
            "new question",
            false,
            true,
            vec![],
            vec![],
            vec![],
            &[],
        );

        assert!(state.active_gen.is_none(), "old gen should be cancelled");
        assert!(child.is_cancelled());
    }

    #[test]
    fn user_intent_overwrites_dispatch_kind() {
        let mut state = fresh_state();
        state.current_dispatch_kind = Some(DispatchKind::Silence);

        let _ = handle_user_intent(
            &mut state,
            "hello",
            false,
            true,
            vec![],
            vec![],
            vec![],
            &[],
        );

        assert_eq!(state.current_dispatch_kind, Some(DispatchKind::UserIntent));
    }

    #[test]
    fn tool_result_cancels_active_gen() {
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_gen = Some(token);

        let _ = handle_tool_result(
            &mut state,
            "req-1",
            "search",
            "data",
            true,
            vec![],
            vec![],
            &[],
        );

        assert!(state.active_gen.is_none());
        assert!(child.is_cancelled());
    }

    #[test]
    fn reasoner_completed_cancels_active_gen() {
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_gen = Some(token);

        let _ =
            handle_reasoner_completed(&mut state, "task-1", "summary", true, vec![], vec![], &[]);

        assert!(state.active_gen.is_none());
        assert!(child.is_cancelled());
    }

    #[test]
    fn reasoner_completed_clears_dispatch_kind_when_not_ready() {
        let mut state = fresh_state();

        let actions =
            handle_reasoner_completed(&mut state, "task-1", "summary", false, vec![], vec![], &[]);

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::DispatchTalker { .. })));
        assert!(state.current_dispatch_kind.is_none());
    }

    #[test]
    fn reasoner_step_clears_dispatch_kind_when_not_ready() {
        let mut state = fresh_state();

        let actions = handle_reasoner_step(
            &mut state,
            "task-1",
            "thinking about it",
            true,
            false,
            vec![],
        );

        assert!(actions.is_empty());
        assert!(state.current_dispatch_kind.is_none());
    }

    #[test]
    fn tool_request_unknown_does_not_dispatch_continuation() {
        // Rejected tools append an error to history but must NOT
        // produce a DispatchTalker — continuation would need the
        // full tool-result context assembly path.
        let mut state = fresh_state();
        state.active_generation_id = Some("gen-99".into());
        let actions = handle_tool_request(
            &state,
            "gen-99",
            "hallucinated_fn",
            "req-99",
            "{}",
            false,
            "search, calc",
        );

        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, PipelineAction::DispatchTalker { .. })),
            "rejected tool must not trigger a continuation dispatch"
        );
        assert_eq!(actions.len(), 1, "only AppendToolResultHistory expected");
    }

    #[test]
    fn response_complete_cancels_active_gen_token() {
        // Regression: line 135 used `state.active_gen = None` which drops the
        // CancellationToken without calling .cancel(). Any child_token() clone
        // held by a dispatch task is never signalled. In a race where an old
        // ResponseComplete arrives after a new dispatch started, this would
        // silently drop the NEW dispatch's token, orphaning the generation.
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_gen = Some(token);
        state.active_generation_id = Some("gen-cancel".into());
        state.current_response = "some text ".into();
        state.current_dispatch_kind = Some(DispatchKind::ToolResult);

        let _ = handle_response_complete(&mut state, "gen-cancel", false, None);

        assert!(state.active_gen.is_none());
        assert!(state.active_generation_id.is_none());
        assert!(
            child.is_cancelled(),
            "token must be cancelled, not just dropped"
        );
    }

    #[test]
    fn user_intent_cancels_silence_even_when_talker_not_ready() {
        // Regression: handle_user_intent returned early at the !talker_ready
        // guard (line 169) BEFORE calling cancel_active_silence (line 173).
        // A running silence timer could fire a proactive response after Talker
        // reconnects, while the user's actual message was dropped.
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_silence = Some(token);

        let _ = handle_user_intent(
            &mut state,
            "hello",
            true,
            false, // talker NOT ready
            vec![],
            vec![],
            vec![],
            &[],
        );

        assert!(
            state.active_silence.is_none(),
            "silence must be cancelled even when Talker is down"
        );
        assert!(
            child.is_cancelled(),
            "silence token must be cancelled, not just dropped"
        );
    }

    #[test]
    fn vad_speech_start_does_not_cancel_active_gen() {
        // VAD sends BargeIn to Talker. The Talker responds with
        // BargeInAck which carries spoken_text. active_gen is NOT
        // cancelled here — the Talker-side stream handles that.
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_gen = Some(token);
        state.active_generation_id = Some("gen-vad".into());

        let actions = handle_vad_speech_start(&mut state);

        assert_eq!(
            actions,
            vec![PipelineAction::BargeIn {
                generation_id: "gen-vad".into(),
            }]
        );
        assert!(
            state.active_gen.is_some(),
            "active_gen should NOT be cancelled by speech start"
        );
        assert_eq!(state.active_generation_id.as_deref(), Some("gen-vad"));
        assert!(!child.is_cancelled());
    }

    #[test]
    fn stale_response_complete_after_new_dispatch_is_dropped() {
        let mut state = fresh_state();
        let first_actions = handle_user_intent(
            &mut state,
            "first question",
            false,
            true,
            vec![],
            vec![],
            vec![],
            &[],
        );
        let gen1 = match first_actions.iter().find_map(|a| match a {
            PipelineAction::DispatchTalker { context, .. } => Some(context.generation_id.clone()),
            _ => None,
        }) {
            Some(id) => id,
            None => panic!("expected first DispatchTalker"),
        };
        assert_eq!(state.active_generation_id.as_deref(), Some(gen1.as_str()));
        let _ = handle_sentence(&mut state, &gen1, "first partial");

        let second_actions = handle_user_intent(
            &mut state,
            "second question",
            false,
            true,
            vec![],
            vec![],
            vec![],
            &[],
        );
        let gen2 = match second_actions.iter().find_map(|a| match a {
            PipelineAction::DispatchTalker { context, .. } => Some(context.generation_id.clone()),
            _ => None,
        }) {
            Some(id) => id,
            None => panic!("expected second DispatchTalker"),
        };
        assert_ne!(gen1, gen2);
        let gen2_token = tokio_util::sync::CancellationToken::new();
        let gen2_child = gen2_token.clone();
        state.active_gen = Some(gen2_token);
        let _ = handle_sentence(&mut state, &gen2, "second partial");

        // Stale ResponseComplete from gen1 arrives after gen2 started.
        let stale =
            handle_response_complete(&mut state, &gen1, true, Some("first question".into()));
        assert!(stale.is_empty());
        assert!(!gen2_child.is_cancelled());
        assert_eq!(state.active_generation_id.as_deref(), Some(gen2.as_str()));
        assert_eq!(state.current_dispatch_kind, Some(DispatchKind::UserIntent));
        assert_eq!(state.current_response, "second partial ");
    }

    #[test]
    fn stale_talker_outputs_are_all_dropped() {
        for active in [None, Some("gen-active")] {
            let mut state = fresh_state();
            state.active_generation_id = active.map(str::to_string);
            state.current_response = "existing ".into();
            state.current_dispatch_kind = active.map(|_| DispatchKind::UserIntent);

            for bad_id in ["gen-stale", ""] {
                assert!(handle_response_started(&mut state, bad_id).is_empty());
                assert!(handle_sentence(&mut state, bad_id, "bad").is_empty());
                assert!(handle_emotion(&state, bad_id, "sad").is_empty());
                assert!(handle_tool_request(
                    &state, bad_id, "search", "req-1", "{}", true, "search"
                )
                .is_empty());
                assert!(handle_delegate_request(&state, bad_id, "task-1", "work").is_empty());
                assert!(handle_barge_in_ack(&state, bad_id, "partial").is_empty());
                assert!(
                    handle_response_complete(&mut state, bad_id, false, Some("hi".into()))
                        .is_empty()
                );
            }
            assert_eq!(state.current_response, "existing ");
            assert_eq!(state.active_generation_id.as_deref(), active);
        }
    }

    #[test]
    fn barge_in_lifecycle_accepts_ack_and_interrupted_complete_for_active_gen() {
        let mut state = fresh_state();
        let dispatch = handle_user_intent(
            &mut state,
            "hello",
            false,
            true,
            vec![],
            vec![],
            vec![],
            &[],
        );
        let gen_id = dispatch
            .iter()
            .find_map(|a| match a {
                PipelineAction::DispatchTalker { context, .. } => {
                    Some(context.generation_id.clone())
                }
                _ => None,
            })
            .unwrap();
        state.active_gen = Some(tokio_util::sync::CancellationToken::new());

        let vad_actions = handle_vad_speech_start(&mut state);
        assert_eq!(
            vad_actions,
            vec![PipelineAction::BargeIn {
                generation_id: gen_id.clone(),
            }]
        );
        assert_eq!(state.active_generation_id.as_deref(), Some(gen_id.as_str()));

        let ack_actions = handle_barge_in_ack(&state, &gen_id, "First sentence.");
        assert_eq!(
            ack_actions,
            vec![PipelineAction::AppendAssistantPartialHistory {
                spoken_text: "First sentence.".into(),
            }]
        );

        let complete_actions = handle_response_complete(&mut state, &gen_id, true, None);
        assert!(
            complete_actions.contains(&PipelineAction::SendResponseComplete {
                generation_id: gen_id,
                was_interrupted: true,
            })
        );
        assert!(state.active_generation_id.is_none());
        assert!(state.active_gen.is_none());
    }

    #[test]
    fn dispatch_paths_track_active_gen_across_tool_reasoner_and_silence() {
        let mut state = fresh_state();

        // Tool continuation replaces stale active_gen and accepts only its own outputs.
        state.active_generation_id = Some("gen-user".into());
        let tool_actions = handle_tool_result(
            &mut state,
            "req-1",
            "search",
            "ok",
            true,
            vec![],
            vec![],
            &[],
        );
        let tool_gen = tool_actions
            .iter()
            .find_map(|a| match a {
                PipelineAction::DispatchTalker { context, .. } => {
                    Some(context.generation_id.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            state.active_generation_id.as_deref(),
            Some(tool_gen.as_str())
        );
        assert!(handle_sentence(&mut state, "gen-user", "late").is_empty());
        assert!(!handle_sentence(&mut state, &tool_gen, "current").is_empty());
        assert!(!handle_response_complete(&mut state, &tool_gen, false, None).is_empty());
        assert!(state.active_generation_id.is_none());

        // Reasoner step, failure, and completed paths set and replace active_generation_id.
        let step_actions =
            handle_reasoner_step(&mut state, "task-1", "working", true, true, vec![]);
        let step_gen = step_actions
            .iter()
            .find_map(|a| match a {
                PipelineAction::DispatchTalker { context, .. } => {
                    Some(context.generation_id.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            state.active_generation_id.as_deref(),
            Some(step_gen.as_str())
        );

        let fail_actions = handle_reasoner_failed(
            &mut state,
            proto::ReasonerFailure {
                task_id: "task-1".into(),
                message: "boom".into(),
                code: -1,
            },
            true,
            vec![],
            vec![],
            &[],
        );
        let fail_gen = fail_actions
            .iter()
            .find_map(|a| match a {
                PipelineAction::DispatchTalker { context, .. } => {
                    Some(context.generation_id.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            state.active_generation_id.as_deref(),
            Some(fail_gen.as_str())
        );
        assert!(handle_response_complete(&mut state, &step_gen, false, None).is_empty());

        let comp_actions =
            handle_reasoner_completed(&mut state, "task-1", "done", true, vec![], vec![], &[]);
        let comp_gen = comp_actions
            .iter()
            .find_map(|a| match a {
                PipelineAction::DispatchTalker { context, .. } => {
                    Some(context.generation_id.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            state.active_generation_id.as_deref(),
            Some(comp_gen.as_str())
        );
        assert!(!handle_response_complete(&mut state, &comp_gen, false, None).is_empty());
        assert!(state.active_generation_id.is_none());

        // Silence dispatches when idle and ignores stale events after completion.
        let silence_actions = handle_silence(
            &mut state,
            Duration::from_secs(30),
            true,
            true,
            vec![],
            vec![],
        );
        let silence_gen = silence_actions
            .iter()
            .find_map(|a| match a {
                PipelineAction::DispatchTalker { context, .. } => {
                    Some(context.generation_id.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            state.active_generation_id.as_deref(),
            Some(silence_gen.as_str())
        );
        assert!(!handle_response_complete(&mut state, &silence_gen, false, None).is_empty());
        assert!(handle_sentence(&mut state, &silence_gen, "too late").is_empty());
    }
}
