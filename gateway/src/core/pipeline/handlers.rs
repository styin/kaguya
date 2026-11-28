//! Pipeline handlers — pure decision functions for each event variant.
//!
//! Each handler takes `&mut SessionState` plus pre-fetched data and returns
//! `Vec<PipelineAction>`. The orchestrator in `run.rs` persists authoritative
//! records first, pre-fetches async data (history, tools, retrieval), calls the
//! handler, then passes the returned actions to the executor.

use std::time::Duration;

use crate::capabilities::RetrievedMemory;
use crate::core::context;
use crate::core::types::{ActiveTask, DispatchKind};
use crate::storage::events::{TriggerRecord, TriggerRef};
use kaguya_protocol::proto;

use super::types::{PipelineAction, SessionState};

fn memory_ids(retrieval: &[RetrievedMemory]) -> Vec<String> {
    retrieval.iter().map(|r| r.id.clone()).collect()
}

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

/// Record normalized emotion tag and forward to output. Called on `Emotion`.
pub fn handle_emotion(
    state: &mut SessionState,
    generation_id: &str,
    emotion: &str,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    state.active_generation_emotions.push(emotion.to_string());
    vec![PipelineAction::SendEmotion {
        generation_id: generation_id.to_string(),
        emotion: emotion.to_string(),
    }]
}

/// Dispatch a known tool or reject an unknown one inline. Unknown tools have
/// already been recorded as failed in SQLite by the orchestrator so no P3
/// continuation dispatch occurs.
pub fn handle_tool_request(
    state: &SessionState,
    generation_id: &str,
    tool_name: &str,
    request_id: &str,
    args_json: &str,
    tool_exists: bool,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) || !tool_exists {
        return vec![];
    }
    vec![PipelineAction::DispatchTool {
        generation_id: generation_id.to_string(),
        request_id: request_id.to_string(),
        tool_name: tool_name.to_string(),
        args_json: args_json.to_string(),
    }]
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
        generation_id: generation_id.to_string(),
        task_id: task_id.to_string(),
        description: description.to_string(),
    }]
}

/// Record partial spoken/unspoken text from `BargeInAck`. Authoritative SQLite
/// completion runs on `ResponseComplete` or preemption.
pub fn handle_barge_in_ack(
    state: &mut SessionState,
    generation_id: &str,
    spoken_text: &str,
    unspoken_text: &str,
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    state.active_generation_barge_in = Some((spoken_text.to_string(), unspoken_text.to_string()));
    if state.active_generation_interrupt_reason.is_none() {
        state.active_generation_interrupt_reason = Some("vad_barge_in".into());
    }
    vec![]
}

/// Finalize a Talker response. On non-interrupted completions: conditionally
/// persists a RAG memory (deriving `DispatchKind` from `triggers`), updates
/// persona, and prefills cache. Always resets generation state and restarts
/// silence timers.
pub fn handle_response_complete(
    state: &mut SessionState,
    generation_id: &str,
    was_interrupted: bool,
    triggers: &[TriggerRecord],
) -> Vec<PipelineAction> {
    if !state.is_active_generation(generation_id) {
        return vec![];
    }
    let mut actions = Vec::new();

    if !was_interrupted {
        let text = state.current_response.trim().to_string();
        if !text.is_empty() {
            // Only UserIntent triggers carry a fresh user statement worth pairing
            // into RAG memories, linked via `memory_sources` to both the trigger
            // input record and this generation record.
            let persist_trigger = triggers.iter().find(|trigger| {
                DispatchKind::from_trigger_kind(&trigger.kind)
                    .is_some_and(DispatchKind::should_persist_memory)
            });
            if let Some(trigger) = persist_trigger {
                if let Some(ref user_input) = trigger.content {
                    actions.push(PipelineAction::EvaluateAndStoreMemory {
                        user_input: user_input.clone(),
                        assistant_response: text,
                        source_record_ids: vec![trigger.id.clone(), generation_id.to_string()],
                    });
                }
            }
        }

        state.last_completed_generation_id = Some(generation_id.to_string());
        actions.push(PipelineAction::UpdatePersonaIfChanged);
        actions.push(PipelineAction::PrefillCache);
    }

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
/// Builds context and dispatches only when Talker is ready and a generation ID was persisted.
pub fn handle_user_intent(
    state: &mut SessionState,
    generation_id: Option<&str>,
    trigger: TriggerRef,
    text: &str,
    is_voice: bool,
    talker_ready: bool,
    retrieval: &[RetrievedMemory],
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    let mut actions = Vec::new();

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
    let Some(generation_id) = generation_id else {
        return actions;
    };

    let ctx =
        context::assemble_from_data(generation_id, text, history, retrieval, tools, active_tasks);
    let trigger_id = trigger.id.clone();

    state.begin_generation(
        generation_id.to_string(),
        vec![trigger],
        memory_ids(retrieval),
    );
    actions.push(PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::UserIntent,
        trigger_ids: vec![trigger_id],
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

/// P3: Dispatch a continuation generation for a persisted tool result.
pub fn handle_tool_result(
    state: &mut SessionState,
    generation_id: Option<&str>,
    trigger: TriggerRef,
    request_id: &str,
    content: &str,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    if !talker_ready {
        state.cancel_active_gen();
        return vec![];
    }
    let Some(generation_id) = generation_id else {
        state.cancel_active_gen();
        return vec![];
    };

    let ctx = context::with_tool_result_from_data(
        generation_id,
        request_id,
        content,
        history,
        tools,
        active_tasks,
    );
    let trigger_id = trigger.id.clone();
    state.begin_generation(generation_id.to_string(), vec![trigger], vec![]);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::ToolResult,
        trigger_ids: vec![trigger_id],
    }]
}

/// P3: Narrate a reasoner step to the user. Suppressed if the narration
/// filter rejects it or a generation is already active.
pub fn handle_reasoner_step(
    state: &mut SessionState,
    generation_id: Option<&str>,
    trigger: TriggerRef,
    task_id: &str,
    description: &str,
    should_narrate: bool,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
) -> Vec<PipelineAction> {
    if !should_narrate || state.is_generating() || !talker_ready {
        return vec![];
    }
    let Some(generation_id) = generation_id else {
        return vec![];
    };

    let ctx = context::for_narration_from_data(generation_id, task_id, description, history);
    let trigger_id = trigger.id.clone();
    state.begin_generation(generation_id.to_string(), vec![trigger], vec![]);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::ReasonerNarration,
        trigger_ids: vec![trigger_id],
    }]
}

/// P3: Dispatch a continuation generation for a completed reasoner task.
pub fn handle_reasoner_completed(
    state: &mut SessionState,
    generation_id: Option<&str>,
    trigger: TriggerRef,
    task_id: &str,
    summary: &str,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    if !talker_ready {
        state.cancel_active_gen();
        return vec![];
    }
    let Some(generation_id) = generation_id else {
        state.cancel_active_gen();
        return vec![];
    };

    let ctx = context::with_reasoner_result_from_data(
        generation_id,
        task_id,
        summary,
        history,
        tools,
        active_tasks,
    );
    let trigger_id = trigger.id.clone();
    state.begin_generation(generation_id.to_string(), vec![trigger], vec![]);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::ReasonerResult,
        trigger_ids: vec![trigger_id],
    }]
}

/// Dispatch Talker to explain a failed Reasoner task.
pub fn handle_reasoner_failed(
    state: &mut SessionState,
    generation_id: Option<&str>,
    trigger: TriggerRef,
    failure: proto::ReasonerFailure,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    if !talker_ready {
        state.cancel_active_gen();
        return vec![];
    }
    let Some(generation_id) = generation_id else {
        state.cancel_active_gen();
        return vec![];
    };

    let trigger_id = trigger.id.clone();
    state.begin_generation(generation_id.to_string(), vec![trigger], vec![]);
    vec![PipelineAction::DispatchTalker {
        context: context::with_reasoner_failure_from_data(
            generation_id,
            failure,
            history,
            tools,
            active_tasks,
        ),
        kind: DispatchKind::ReasonerFailure,
        trigger_ids: vec![trigger_id],
    }]
}

/// P4: Proactive re-engagement after silence. Gated by config and
/// suppressed when a generation is already active.
pub fn handle_silence(
    state: &mut SessionState,
    generation_id: Option<&str>,
    trigger: TriggerRef,
    duration: Duration,
    silence_enabled: bool,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
) -> Vec<PipelineAction> {
    if !silence_enabled || state.is_generating() || !talker_ready {
        return vec![];
    }
    let Some(generation_id) = generation_id else {
        return vec![];
    };

    let ctx = context::for_silence_from_data(generation_id, duration, history, tools);
    let trigger_id = trigger.id.clone();
    state.begin_generation(generation_id.to_string(), vec![trigger], vec![]);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::Silence,
        trigger_ids: vec![trigger_id],
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_state() -> SessionState {
        SessionState::new("# Memory".into())
    }

    fn trigger_ref(id: &str, kind: &str) -> TriggerRef {
        TriggerRef {
            id: id.into(),
            kind: kind.into(),
        }
    }

    fn trigger_record(id: &str, kind: &str, content: Option<&str>) -> TriggerRecord {
        TriggerRecord {
            id: id.into(),
            kind: kind.into(),
            content: content.map(str::to_string),
        }
    }

    #[test]
    fn reasoner_failure_is_dispatched_as_failure() {
        let mut state = fresh_state();
        let failure = proto::ReasonerFailure {
            task_id: "tsk_1".into(),
            message: "unavailable".into(),
            code: -1,
        };
        let actions = handle_reasoner_failed(
            &mut state,
            Some("gen_fail"),
            trigger_ref("rev_1", "reasoner_failure"),
            failure.clone(),
            true,
            vec![],
            vec![],
            &[],
        );
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            PipelineAction::DispatchTalker { context, kind, trigger_ids }
            if *kind == DispatchKind::ReasonerFailure
                && trigger_ids == &vec!["rev_1".to_string()]
                && context.trigger == Some(proto::generation_start::Trigger::ReasonerFailure(failure))
        ));
        assert_eq!(state.active_generation_triggers[0].kind, "reasoner_failure");
    }

    #[test]
    fn response_started_clears_response_buffer() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_1".into());
        state.current_response = "stale text".into();

        let actions = handle_response_started(&mut state, "gen_1");

        assert!(state.current_response.is_empty());
        assert_eq!(
            actions,
            vec![PipelineAction::SendResponseStarted {
                generation_id: "gen_1".into()
            }]
        );
    }

    #[test]
    fn sentence_accumulates_in_response_buffer() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_1".into());

        handle_sentence(&mut state, "gen_1", "Hello");
        let actions = handle_sentence(&mut state, "gen_1", "world");

        assert_eq!(state.current_response, "Hello world ");
        assert_eq!(
            actions,
            vec![PipelineAction::SendSentence {
                generation_id: "gen_1".into(),
                text: "world".into()
            }]
        );
    }

    #[test]
    fn emotion_records_and_forwards_emotion() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_1".into());
        let actions = handle_emotion(&mut state, "gen_1", "joy");
        assert_eq!(state.active_generation_emotions, vec!["joy"]);
        assert_eq!(
            actions,
            vec![PipelineAction::SendEmotion {
                generation_id: "gen_1".into(),
                emotion: "joy".into()
            }]
        );
    }

    #[test]
    fn tool_request_dispatches_known_tool_with_generation_id() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_1".into());
        let actions = handle_tool_request(&state, "gen_1", "search", "req_1", "{}", true);
        assert_eq!(
            actions,
            vec![PipelineAction::DispatchTool {
                generation_id: "gen_1".into(),
                request_id: "req_1".into(),
                tool_name: "search".into(),
                args_json: "{}".into(),
            }]
        );
    }

    #[test]
    fn tool_request_rejects_unknown_tool_without_dispatch() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_1".into());
        let actions = handle_tool_request(&state, "gen_1", "hallucinated", "req_2", "{}", false);
        assert!(actions.is_empty());
    }

    #[test]
    fn delegate_request_starts_reasoner_with_generation_id() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_1".into());
        let actions = handle_delegate_request(&state, "gen_1", "tsk_1", "summarize inbox");
        assert_eq!(
            actions,
            vec![PipelineAction::StartReasoner {
                generation_id: "gen_1".into(),
                task_id: "tsk_1".into(),
                description: "summarize inbox".into(),
            }]
        );
    }

    #[test]
    fn barge_in_ack_captures_spoken_and_unspoken_text() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_1".into());
        let actions = handle_barge_in_ack(&mut state, "gen_1", "I was say", "ing hello");
        assert!(actions.is_empty());
        assert_eq!(
            state.active_generation_barge_in,
            Some(("I was say".into(), "ing hello".into()))
        );
        assert_eq!(
            state.active_generation_interrupt_reason.as_deref(),
            Some("vad_barge_in")
        );
    }

    #[test]
    fn response_complete_persists_memory_only_for_user_intent_triggers() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_abc".into());
        state.current_response = "The answer is 42. ".into();

        let actions = handle_response_complete(
            &mut state,
            "gen_abc",
            false,
            &[trigger_record(
                "inp_1",
                "user_input",
                Some("What is the meaning?"),
            )],
        );

        assert!(actions.contains(&PipelineAction::EvaluateAndStoreMemory {
            user_input: "What is the meaning?".into(),
            assistant_response: "The answer is 42.".into(),
            source_record_ids: vec!["inp_1".into(), "gen_abc".into()],
        }));
        assert!(actions.contains(&PipelineAction::UpdatePersonaIfChanged));
        assert!(actions.contains(&PipelineAction::PrefillCache));
        assert_eq!(
            state.last_completed_generation_id.as_deref(),
            Some("gen_abc")
        );
    }

    #[test]
    fn response_complete_skips_memory_for_tool_result_trigger() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_xyz".into());
        state.current_response = "Tool says hello. ".into();

        let actions = handle_response_complete(
            &mut state,
            "gen_xyz",
            false,
            &[trigger_record("res_1", "tool_result", Some("tool payload"))],
        );

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })));
        assert!(actions.contains(&PipelineAction::UpdatePersonaIfChanged));
        assert!(actions.contains(&PipelineAction::PrefillCache));
    }

    #[test]
    fn response_complete_skips_all_post_response_when_interrupted() {
        let mut state = fresh_state();
        state.active_generation_id = Some("gen_int".into());
        state.current_response = "partial ".into();

        let actions = handle_response_complete(
            &mut state,
            "gen_int",
            true,
            &[trigger_record("inp_1", "user_input", Some("question"))],
        );

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })));
        assert!(!actions.contains(&PipelineAction::UpdatePersonaIfChanged));
        assert!(!actions.contains(&PipelineAction::PrefillCache));
        assert!(state.last_completed_generation_id.is_none());

        assert!(actions.contains(&PipelineAction::StartSilenceTimers));
        assert!(actions.contains(&PipelineAction::SendResponseComplete {
            generation_id: "gen_int".into(),
            was_interrupted: true,
        }));
    }

    #[test]
    fn user_intent_dispatches_and_tracks_triggers_and_retrieved_memory_ids() {
        let mut state = fresh_state();
        let retrieval = vec![RetrievedMemory {
            id: "mem_1".into(),
            content: "fact".into(),
            retriever: "bm25".into(),
            score: 0.9,
        }];

        let actions = handle_user_intent(
            &mut state,
            Some("gen_1"),
            trigger_ref("inp_1", "user_input"),
            "hello world",
            true,
            true,
            &retrieval,
            vec![],
            vec![],
            &[],
        );

        assert!(actions.contains(&PipelineAction::SendUserInput {
            text: "hello world".into(),
        }));
        assert!(actions.iter().any(|a| matches!(
            a,
            PipelineAction::DispatchTalker {
                kind: DispatchKind::UserIntent,
                trigger_ids,
                ..
            } if trigger_ids == &vec!["inp_1".to_string()]
        )));
        assert_eq!(state.active_generation_id.as_deref(), Some("gen_1"));
        assert_eq!(state.active_generation_retrieved_memory_ids, vec!["mem_1"]);
    }

    #[test]
    fn voice_user_intent_echoes_and_cancels_silence_when_talker_not_ready() {
        let mut state = fresh_state();
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        state.active_silence = Some(token);

        let actions = handle_user_intent(
            &mut state,
            None,
            trigger_ref("inp_1", "user_input"),
            "voice hello",
            true,
            false,
            &[],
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
        assert!(state.active_silence.is_none());
        assert!(child.is_cancelled());
    }

    #[test]
    fn stale_talker_outputs_are_all_dropped() {
        for active in [None, Some("gen_active")] {
            let mut state = fresh_state();
            state.active_generation_id = active.map(str::to_string);
            state.current_response = "existing ".into();

            for bad_id in ["gen_stale", ""] {
                assert!(handle_response_started(&mut state, bad_id).is_empty());
                assert!(handle_sentence(&mut state, bad_id, "bad").is_empty());
                assert!(handle_emotion(&mut state, bad_id, "sad").is_empty());
                assert!(
                    handle_tool_request(&state, bad_id, "search", "req_1", "{}", true).is_empty()
                );
                assert!(handle_delegate_request(&state, bad_id, "tsk_1", "work").is_empty());
                assert!(handle_barge_in_ack(&mut state, bad_id, "partial", "rest").is_empty());
                assert!(handle_response_complete(
                    &mut state,
                    bad_id,
                    false,
                    &[trigger_record("inp_1", "user_input", Some("hi"))]
                )
                .is_empty());
            }
            assert_eq!(state.current_response, "existing ");
            assert_eq!(state.active_generation_id.as_deref(), active);
        }
    }

    #[test]
    fn dispatch_paths_track_active_gen_across_tool_reasoner_and_silence() {
        let mut state = fresh_state();

        state.active_generation_id = Some("gen_user".into());
        let tool_actions = handle_tool_result(
            &mut state,
            Some("gen_tool"),
            trigger_ref("res_1", "tool_result"),
            "req_1",
            "ok",
            true,
            vec![],
            vec![],
            &[],
        );
        assert_eq!(tool_actions.len(), 1);
        assert_eq!(state.active_generation_id.as_deref(), Some("gen_tool"));
        assert!(handle_sentence(&mut state, "gen_user", "late").is_empty());
        assert!(!handle_sentence(&mut state, "gen_tool", "current").is_empty());
        assert!(!handle_response_complete(&mut state, "gen_tool", false, &[]).is_empty());
        assert!(state.active_generation_id.is_none());

        let step_actions = handle_reasoner_step(
            &mut state,
            Some("gen_step"),
            trigger_ref("rev_step", "reasoner_step"),
            "tsk_1",
            "working",
            true,
            true,
            vec![],
        );
        assert_eq!(step_actions.len(), 1);
        assert_eq!(state.active_generation_id.as_deref(), Some("gen_step"));

        let comp_actions = handle_reasoner_completed(
            &mut state,
            Some("gen_comp"),
            trigger_ref("rev_done", "reasoner_result"),
            "tsk_1",
            "done",
            true,
            vec![],
            vec![],
            &[],
        );
        assert_eq!(comp_actions.len(), 1);
        assert_eq!(state.active_generation_id.as_deref(), Some("gen_comp"));
        assert!(!handle_response_complete(&mut state, "gen_comp", false, &[]).is_empty());

        let silence_actions = handle_silence(
            &mut state,
            Some("gen_sil"),
            trigger_ref("sil_1", "silence_trigger"),
            Duration::from_secs(30),
            true,
            true,
            vec![],
            vec![],
        );
        assert_eq!(silence_actions.len(), 1);
        assert_eq!(state.active_generation_id.as_deref(), Some("gen_sil"));
        assert!(!handle_response_complete(&mut state, "gen_sil", false, &[]).is_empty());
        assert!(handle_sentence(&mut state, "gen_sil", "too late").is_empty());
    }
}
