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
use crate::storage::events::{EventOutcome, TriggerRecord, TriggerRef, UserInputChannel};
use kaguya_protocol::proto;

use super::types::{BargeInSnapshot, PipelineAction, SessionState};

fn memory_ids(retrieval: &[RetrievedMemory]) -> Vec<String> {
    retrieval.iter().map(|r| r.id.clone()).collect()
}

/// Reset the response buffer and notify clients. Called on `ResponseStarted`.
pub fn handle_response_started(
    state: &mut SessionState,
    generation_id: &str,
) -> Vec<PipelineAction> {
    let Some(active) = state.active_generation_mut(generation_id) else {
        return vec![];
    };
    active.response_text.clear();
    vec![PipelineAction::SendResponseStarted {
        seq: active.seq,
        generation_id: generation_id.to_string(),
        triggered_by: active.triggers.clone(),
    }]
}

/// Accumulate sentence text and forward to output. Called on `Sentence`.
pub fn handle_sentence(
    state: &mut SessionState,
    generation_id: &str,
    text: &str,
) -> Vec<PipelineAction> {
    let Some(active) = state.active_generation_mut(generation_id) else {
        return vec![];
    };
    active.response_text.push_str(text);
    active.response_text.push(' ');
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
    let Some(active) = state.active_generation_mut(generation_id) else {
        return vec![];
    };
    active.emotions.push(emotion.to_string());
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
    let Some(active) = state.active_generation_mut(generation_id) else {
        return vec![];
    };
    active.barge_in = Some(BargeInSnapshot {
        spoken: spoken_text.to_string(),
        unspoken: unspoken_text.to_string(),
    });
    if active.interrupt_reason.is_none() {
        active.interrupt_reason = Some("vad_barge_in".into());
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
    seq: u64,
    was_interrupted: bool,
    triggers: &[TriggerRecord],
) -> Vec<PipelineAction> {
    let Some(active) = state.active_generation(generation_id) else {
        return vec![];
    };
    let mut actions = Vec::new();

    if !was_interrupted {
        let text = active.response_text.trim().to_string();
        if !text.is_empty() {
            // Only UserIntent triggers carry a fresh user statement worth pairing
            // into RAG memories, linked via `memory_sources` to both the trigger
            // input record and this generation record.
            let persist_trigger = triggers.iter().find(|trigger| {
                DispatchKind::from_trigger_kind(trigger.kind).should_persist_memory()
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

        actions.push(PipelineAction::UpdatePersonaIfChanged);
        actions.push(PipelineAction::PrefillCache);
    }

    let (final_content, _) = active.snapshot(was_interrupted);
    let emotions = active.emotions.clone();

    if !was_interrupted {
        state.last_completed_generation_id = Some(generation_id.to_string());
    }
    state.cancel_active_silence();
    actions.push(PipelineAction::StartSilenceTimers);
    state.cancel_active_gen();

    actions.push(PipelineAction::SendResponseComplete {
        seq,
        generation_id: generation_id.to_string(),
        outcome: if was_interrupted {
            EventOutcome::Interrupted
        } else {
            EventOutcome::Completed
        },
        content: final_content,
        emotions,
    });

    actions
}

/// P1: Process a persisted user intent (voice transcript or text command).
/// Echoes both voice and typed inputs and cancels silence regardless of Talker
/// readiness. Builds context and dispatches only when Talker is ready and a
/// generation record was persisted.
pub fn handle_user_intent(
    state: &mut SessionState,
    input_seq: u64,
    channel: UserInputChannel,
    gen: Option<(u64, &str)>,
    trigger: TriggerRef,
    text: &str,
    talker_ready: bool,
    retrieval: &[RetrievedMemory],
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    let trigger_id = trigger.id.clone();
    let mut actions = vec![PipelineAction::SendUserInput {
        seq: input_seq,
        input_id: trigger_id.clone(),
        text: text.to_string(),
        channel,
    }];

    // Cancel silence regardless of Talker readiness — the user spoke,
    // so a stale silence timer must not fire a proactive response.
    state.cancel_active_silence();

    if !talker_ready {
        return actions;
    }
    let Some((gen_seq, generation_id)) = gen else {
        return actions;
    };

    let ctx =
        context::assemble_from_data(generation_id, text, history, retrieval, tools, active_tasks);

    state.begin_generation(
        generation_id.to_string(),
        gen_seq,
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
    match state.active_generation.as_ref() {
        Some(active) => vec![PipelineAction::BargeIn {
            generation_id: active.id.clone(),
        }],
        None => vec![],
    }
}

/// P3: Dispatch a continuation generation for a persisted tool result.
pub fn handle_tool_result(
    state: &mut SessionState,
    gen: Option<(u64, &str)>,
    trigger: TriggerRef,
    request_id: &str,
    content: &str,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    if !talker_ready {
        return vec![];
    }
    let Some((gen_seq, generation_id)) = gen else {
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
    state.begin_generation(generation_id.to_string(), gen_seq, vec![trigger], vec![]);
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
    gen: Option<(u64, &str)>,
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
    let Some((gen_seq, generation_id)) = gen else {
        return vec![];
    };

    let ctx = context::for_narration_from_data(generation_id, task_id, description, history);
    let trigger_id = trigger.id.clone();
    state.begin_generation(generation_id.to_string(), gen_seq, vec![trigger], vec![]);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::ReasonerNarration,
        trigger_ids: vec![trigger_id],
    }]
}

/// P3: Dispatch a continuation generation for a completed reasoner task.
pub fn handle_reasoner_completed(
    state: &mut SessionState,
    gen: Option<(u64, &str)>,
    trigger: TriggerRef,
    task_id: &str,
    summary: &str,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    if !talker_ready {
        return vec![];
    }
    let Some((gen_seq, generation_id)) = gen else {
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
    state.begin_generation(generation_id.to_string(), gen_seq, vec![trigger], vec![]);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::ReasonerResult,
        trigger_ids: vec![trigger_id],
    }]
}

/// Dispatch Talker to explain a failed Reasoner task.
pub fn handle_reasoner_failed(
    state: &mut SessionState,
    gen: Option<(u64, &str)>,
    trigger: TriggerRef,
    failure: proto::ReasonerFailure,
    talker_ready: bool,
    history: Vec<proto::ChatMessage>,
    tools: Vec<proto::ToolDefinition>,
    active_tasks: &[ActiveTask],
) -> Vec<PipelineAction> {
    if !talker_ready {
        return vec![];
    }
    let Some((gen_seq, generation_id)) = gen else {
        return vec![];
    };

    let trigger_id = trigger.id.clone();
    state.begin_generation(generation_id.to_string(), gen_seq, vec![trigger], vec![]);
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
    gen: Option<(u64, &str)>,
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
    let Some((gen_seq, generation_id)) = gen else {
        return vec![];
    };

    let ctx = context::for_silence_from_data(generation_id, duration, history, tools);
    let trigger_id = trigger.id.clone();
    state.begin_generation(generation_id.to_string(), gen_seq, vec![trigger], vec![]);
    vec![PipelineAction::DispatchTalker {
        context: ctx,
        kind: DispatchKind::Silence,
        trigger_ids: vec![trigger_id],
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::events::TriggerKind;

    fn fresh_state() -> SessionState {
        SessionState::new("# Memory".into())
    }

    fn state_with_gen(id: &str, seq: u64) -> SessionState {
        let mut state = fresh_state();
        state.begin_generation(id.into(), seq, vec![], vec![]);
        state
    }

    fn trigger_ref(id: &str, kind: TriggerKind) -> TriggerRef {
        TriggerRef {
            id: id.into(),
            kind,
        }
    }

    fn trigger_record(id: &str, kind: TriggerKind, content: Option<&str>) -> TriggerRecord {
        TriggerRecord {
            id: id.into(),
            kind,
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
            Some((12, "gen_fail")),
            trigger_ref("rev_1", TriggerKind::ReasonerFailure),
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
        assert_eq!(
            state.active_generation.as_ref().unwrap().triggers[0].kind,
            TriggerKind::ReasonerFailure
        );
    }

    #[test]
    fn response_started_clears_response_buffer_and_emits_seq_and_triggers() {
        let mut state = fresh_state();
        state.begin_generation(
            "gen_1".into(),
            42,
            vec![trigger_ref("inp_1", TriggerKind::UserInput)],
            vec![],
        );
        state.active_generation.as_mut().unwrap().response_text = "stale text".into();

        let actions = handle_response_started(&mut state, "gen_1");

        assert!(state
            .active_generation
            .as_ref()
            .unwrap()
            .response_text
            .is_empty());
        assert_eq!(
            actions,
            vec![PipelineAction::SendResponseStarted {
                seq: 42,
                generation_id: "gen_1".into(),
                triggered_by: vec![trigger_ref("inp_1", TriggerKind::UserInput)],
            }]
        );
    }

    #[test]
    fn sentence_accumulates_in_response_buffer() {
        let mut state = state_with_gen("gen_1", 1);

        handle_sentence(&mut state, "gen_1", "Hello");
        let actions = handle_sentence(&mut state, "gen_1", "world");

        assert_eq!(
            state.active_generation.as_ref().unwrap().response_text,
            "Hello world "
        );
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
        let mut state = state_with_gen("gen_1", 1);
        let actions = handle_emotion(&mut state, "gen_1", "joy");
        assert_eq!(
            state.active_generation.as_ref().unwrap().emotions,
            vec!["joy"]
        );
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
        let state = state_with_gen("gen_1", 1);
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
        let state = state_with_gen("gen_1", 1);
        let actions = handle_tool_request(&state, "gen_1", "hallucinated", "req_2", "{}", false);
        assert!(actions.is_empty());
    }

    #[test]
    fn delegate_request_starts_reasoner_with_generation_id() {
        let state = state_with_gen("gen_1", 1);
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
        let mut state = state_with_gen("gen_1", 1);
        let actions = handle_barge_in_ack(&mut state, "gen_1", "I was say", "ing hello");
        assert!(actions.is_empty());
        let active = state.active_generation.as_ref().unwrap();
        assert_eq!(
            active.barge_in,
            Some(BargeInSnapshot {
                spoken: "I was say".into(),
                unspoken: "ing hello".into(),
            })
        );
        assert_eq!(active.interrupt_reason.as_deref(), Some("vad_barge_in"));
    }

    #[test]
    fn response_complete_persists_memory_only_for_user_intent_triggers() {
        let mut state = state_with_gen("gen_abc", 10);
        state.active_generation.as_mut().unwrap().response_text = "The answer is 42. ".into();

        let actions = handle_response_complete(
            &mut state,
            "gen_abc",
            10,
            false,
            &[trigger_record(
                "inp_1",
                TriggerKind::UserInput,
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
    fn response_complete_action_ordering_and_reset() {
        let mut state = state_with_gen("gen_ord", 15);
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        let active = state.active_generation.as_mut().unwrap();
        active.cancel_token = Some(token);
        active.response_text = "response text ".into();

        let actions = handle_response_complete(
            &mut state,
            "gen_ord",
            15,
            false,
            &[trigger_record(
                "inp_1",
                TriggerKind::UserInput,
                Some("user msg"),
            )],
        );

        assert!(matches!(
            &actions[0],
            PipelineAction::EvaluateAndStoreMemory { .. }
        ));
        assert_eq!(actions[1], PipelineAction::UpdatePersonaIfChanged);
        assert_eq!(actions[2], PipelineAction::PrefillCache);
        assert_eq!(actions[3], PipelineAction::StartSilenceTimers);
        assert_eq!(
            actions[4],
            PipelineAction::SendResponseComplete {
                seq: 15,
                generation_id: "gen_ord".into(),
                outcome: EventOutcome::Completed,
                content: Some("response text".into()),
                emotions: vec![],
            }
        );
        assert_eq!(actions.len(), 5);
        assert!(state.active_generation.is_none());
        assert!(child.is_cancelled());
    }

    #[test]
    fn response_complete_empty_response_does_not_persist_memory() {
        let mut state = state_with_gen("gen_empty", 8);
        state.active_generation.as_mut().unwrap().response_text = "   ".into();

        let actions = handle_response_complete(
            &mut state,
            "gen_empty",
            8,
            false,
            &[trigger_record("inp_1", TriggerKind::UserInput, Some("hi"))],
        );

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })));
        assert!(actions.contains(&PipelineAction::UpdatePersonaIfChanged));
        assert!(actions.contains(&PipelineAction::PrefillCache));
    }

    #[test]
    fn response_complete_skips_memory_for_tool_result_trigger() {
        let mut state = state_with_gen("gen_xyz", 9);
        state.active_generation.as_mut().unwrap().response_text = "Tool says hello. ".into();

        let actions = handle_response_complete(
            &mut state,
            "gen_xyz",
            9,
            false,
            &[trigger_record(
                "res_1",
                TriggerKind::ToolResult,
                Some("tool payload"),
            )],
        );

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })));
        assert!(actions.contains(&PipelineAction::UpdatePersonaIfChanged));
        assert!(actions.contains(&PipelineAction::PrefillCache));
    }

    #[test]
    fn response_complete_skips_all_post_response_when_interrupted() {
        let mut state = state_with_gen("gen_int", 11);
        state.active_generation.as_mut().unwrap().response_text = "partial ".into();

        let actions = handle_response_complete(
            &mut state,
            "gen_int",
            11,
            true,
            &[trigger_record(
                "inp_1",
                TriggerKind::UserInput,
                Some("question"),
            )],
        );

        assert!(!actions
            .iter()
            .any(|a| matches!(a, PipelineAction::EvaluateAndStoreMemory { .. })));
        assert!(!actions.contains(&PipelineAction::UpdatePersonaIfChanged));
        assert!(!actions.contains(&PipelineAction::PrefillCache));
        assert!(state.last_completed_generation_id.is_none());

        assert!(actions.contains(&PipelineAction::StartSilenceTimers));
        assert!(actions.contains(&PipelineAction::SendResponseComplete {
            seq: 11,
            generation_id: "gen_int".into(),
            outcome: EventOutcome::Interrupted,
            content: Some("partial".into()),
            emotions: vec![],
        }));
    }

    #[test]
    fn user_intent_dispatches_and_echoes_both_channels() {
        let retrieval = vec![RetrievedMemory {
            id: "mem_1".into(),
            content: "fact".into(),
            retriever: "bm25".into(),
            score: 0.9,
        }];

        for channel in [UserInputChannel::Voice, UserInputChannel::Typed] {
            let mut state = state_with_gen("gen_old", 1);
            let old_token = tokio_util::sync::CancellationToken::new();
            let old_child = old_token.clone();
            state.active_generation.as_mut().unwrap().cancel_token = Some(old_token);

            let actions = handle_user_intent(
                &mut state,
                5,
                channel,
                Some((6, "gen_1")),
                trigger_ref("inp_1", TriggerKind::UserInput),
                "hello world",
                true,
                &retrieval,
                vec![],
                vec![],
                &[],
            );

            assert!(actions.contains(&PipelineAction::SendUserInput {
                seq: 5,
                input_id: "inp_1".into(),
                text: "hello world".into(),
                channel,
            }));
            assert!(actions.iter().any(|a| matches!(
                a,
                PipelineAction::DispatchTalker {
                    kind: DispatchKind::UserIntent,
                    trigger_ids,
                    ..
                } if trigger_ids == &vec!["inp_1".to_string()]
            )));
            assert!(old_child.is_cancelled());
            let active = state.active_generation.as_ref().unwrap();
            assert_eq!(active.id, "gen_1");
            assert_eq!(active.seq, 6);
            assert_eq!(active.retrieved_memory_ids, vec!["mem_1"]);
        }
    }

    #[test]
    fn user_intent_echoes_and_cancels_silence_when_talker_not_ready() {
        for channel in [UserInputChannel::Voice, UserInputChannel::Typed] {
            let mut state = fresh_state();
            let token = tokio_util::sync::CancellationToken::new();
            let child = token.clone();
            state.active_silence = Some(token);

            let actions = handle_user_intent(
                &mut state,
                7,
                channel,
                None,
                trigger_ref("inp_1", TriggerKind::UserInput),
                "hello",
                false,
                &[],
                vec![],
                vec![],
                &[],
            );

            assert_eq!(
                actions,
                vec![PipelineAction::SendUserInput {
                    seq: 7,
                    input_id: "inp_1".into(),
                    text: "hello".into(),
                    channel,
                }]
            );
            assert!(state.active_silence.is_none());
            assert!(child.is_cancelled());
        }
    }

    #[test]
    fn vad_speech_start_rules_and_silence_cancellation() {
        let mut state = fresh_state();
        let sil = tokio_util::sync::CancellationToken::new();
        let sil_child = sil.clone();
        state.active_silence = Some(sil);
        assert!(handle_vad_speech_start(&mut state).is_empty());
        assert!(sil_child.is_cancelled());

        let gen_token = tokio_util::sync::CancellationToken::new();
        let gen_child = gen_token.clone();
        state.begin_generation("gen_vad".into(), 1, vec![], vec![]);
        state.active_generation.as_mut().unwrap().cancel_token = Some(gen_token);
        assert_eq!(
            handle_vad_speech_start(&mut state),
            vec![PipelineAction::BargeIn {
                generation_id: "gen_vad".into(),
            }]
        );
        assert!(!gen_child.is_cancelled());
        assert!(state
            .active_generation
            .as_ref()
            .unwrap()
            .cancel_token
            .is_some());
    }

    #[test]
    fn stale_response_complete_after_new_dispatch_is_dropped() {
        let mut state = fresh_state();
        let _ = handle_user_intent(
            &mut state,
            1,
            UserInputChannel::Typed,
            Some((2, "gen_1")),
            trigger_ref("inp_1", TriggerKind::UserInput),
            "first",
            true,
            &[],
            vec![],
            vec![],
            &[],
        );
        let _ = handle_sentence(&mut state, "gen_1", "first partial");
        let _ = handle_user_intent(
            &mut state,
            3,
            UserInputChannel::Typed,
            Some((4, "gen_2")),
            trigger_ref("inp_2", TriggerKind::UserInput),
            "second",
            true,
            &[],
            vec![],
            vec![],
            &[],
        );
        let gen2_token = tokio_util::sync::CancellationToken::new();
        let gen2_child = gen2_token.clone();
        state.active_generation.as_mut().unwrap().cancel_token = Some(gen2_token);
        let _ = handle_sentence(&mut state, "gen_2", "second partial");

        let stale = handle_response_complete(&mut state, "gen_1", 2, true, &[]);
        assert!(stale.is_empty());
        assert!(!gen2_child.is_cancelled());
        let active = state.active_generation.as_ref().unwrap();
        assert_eq!(active.id, "gen_2");
        assert_eq!(active.response_text, "second partial ");
    }

    #[test]
    fn stale_talker_outputs_are_all_dropped() {
        for active in [None, Some("gen_active")] {
            let mut state = fresh_state();
            if let Some(id) = active {
                state.begin_generation(id.into(), 1, vec![], vec![]);
                state.active_generation.as_mut().unwrap().response_text = "existing ".into();
            }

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
                    99,
                    false,
                    &[trigger_record("inp_1", TriggerKind::UserInput, Some("hi"))]
                )
                .is_empty());
            }
            assert_eq!(
                state.active_generation.as_ref().map(|g| g.id.as_str()),
                active
            );
            if active.is_some() {
                assert_eq!(
                    state.active_generation.as_ref().unwrap().response_text,
                    "existing "
                );
            }
        }
    }

    #[test]
    fn dispatch_paths_and_gating_for_tool_reasoner_and_silence() {
        let mut state = state_with_gen("gen_user", 1);

        // Tool result when Talker is not ready leaves active_generation untouched
        // (matching handle_user_intent; dead Talker streams settle via StreamFailed).
        assert!(handle_tool_result(
            &mut state,
            None,
            trigger_ref("res_0", TriggerKind::ToolResult),
            "req_0",
            "ok",
            false,
            vec![],
            vec![],
            &[],
        )
        .is_empty());
        assert_eq!(
            state.active_generation.as_ref().map(|g| g.id.as_str()),
            Some("gen_user")
        );

        state.begin_generation("gen_user".into(), 1, vec![], vec![]);
        let tool_actions = handle_tool_result(
            &mut state,
            Some((10, "gen_tool")),
            trigger_ref("res_1", TriggerKind::ToolResult),
            "req_1",
            "ok",
            true,
            vec![],
            vec![],
            &[],
        );
        assert_eq!(tool_actions.len(), 1);
        assert_eq!(state.active_generation.as_ref().unwrap().id, "gen_tool");
        assert!(handle_sentence(&mut state, "gen_user", "late").is_empty());
        assert!(!handle_sentence(&mut state, "gen_tool", "current").is_empty());
        assert!(!handle_response_complete(&mut state, "gen_tool", 10, false, &[]).is_empty());
        assert!(state.active_generation.is_none());

        // Reasoner step filtering / generating / not-ready gates.
        assert!(handle_reasoner_step(
            &mut state,
            Some((11, "gen_step")),
            trigger_ref("rev_0", TriggerKind::ReasonerStep),
            "tsk_1",
            "filtered",
            false,
            true,
            vec![],
        )
        .is_empty());
        assert!(handle_reasoner_step(
            &mut state,
            None,
            trigger_ref("rev_0", TriggerKind::ReasonerStep),
            "tsk_1",
            "offline",
            true,
            false,
            vec![],
        )
        .is_empty());

        let step_actions = handle_reasoner_step(
            &mut state,
            Some((11, "gen_step")),
            trigger_ref("rev_step", TriggerKind::ReasonerStep),
            "tsk_1",
            "working",
            true,
            true,
            vec![],
        );
        assert_eq!(step_actions.len(), 1);
        assert_eq!(state.active_generation.as_ref().unwrap().id, "gen_step");
        assert!(handle_reasoner_step(
            &mut state,
            Some((12, "gen_step_2")),
            trigger_ref("rev_2", TriggerKind::ReasonerStep),
            "tsk_1",
            "busy",
            true,
            true,
            vec![],
        )
        .is_empty());
        assert!(handle_silence(
            &mut state,
            Some((12, "gen_sil")),
            trigger_ref("sil_0", TriggerKind::SilenceTrigger),
            Duration::from_secs(30),
            true,
            true,
            vec![],
            vec![],
        )
        .is_empty());

        let comp_actions = handle_reasoner_completed(
            &mut state,
            Some((13, "gen_comp")),
            trigger_ref("rev_done", TriggerKind::ReasonerResult),
            "tsk_1",
            "done",
            true,
            vec![],
            vec![],
            &[],
        );
        assert_eq!(comp_actions.len(), 1);
        assert_eq!(state.active_generation.as_ref().unwrap().id, "gen_comp");
        assert!(!handle_response_complete(&mut state, "gen_comp", 13, false, &[]).is_empty());

        assert!(handle_reasoner_completed(
            &mut state,
            None,
            trigger_ref("rev_done2", TriggerKind::ReasonerResult),
            "tsk_2",
            "done",
            false,
            vec![],
            vec![],
            &[],
        )
        .is_empty());

        assert!(handle_silence(
            &mut state,
            Some((14, "gen_sil_off")),
            trigger_ref("sil_off", TriggerKind::SilenceTrigger),
            Duration::from_secs(30),
            false,
            true,
            vec![],
            vec![],
        )
        .is_empty());
        assert!(handle_silence(
            &mut state,
            None,
            trigger_ref("sil_nr", TriggerKind::SilenceTrigger),
            Duration::from_secs(30),
            true,
            false,
            vec![],
            vec![],
        )
        .is_empty());

        let silence_actions = handle_silence(
            &mut state,
            Some((14, "gen_sil")),
            trigger_ref("sil_1", TriggerKind::SilenceTrigger),
            Duration::from_secs(30),
            true,
            true,
            vec![],
            vec![],
        );
        assert_eq!(silence_actions.len(), 1);
        assert_eq!(state.active_generation.as_ref().unwrap().id, "gen_sil");
        assert!(!handle_response_complete(&mut state, "gen_sil", 14, false, &[]).is_empty());
        assert!(handle_sentence(&mut state, "gen_sil", "too late").is_empty());
    }
}
