//! Gateway event-loop orchestration.
//!
//! Receives assembled components and event channels from the application.
//! P0 control remains separate from the input queues and handler/action path.
//! Authoritative writes to `event_records` run before dispatch; runtime write
//! failures reject the affected event cleanly and keep Gateway running in a
//! degraded state rather than shutting down via P0.

use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::clients::talker::TalkerEvent;
use crate::core::input_stream::InputReceivers;
use crate::core::narration::NarrationFilter;
use crate::core::output::OutputManager;
use crate::core::types::{ControlSignal, InputEvent};
use crate::lifecycle::{LifecycleSupervisor, ShutdownReason};
use crate::storage::events::{
    EventOutcome, EventStore, FinalizedGeneration, RecordedEvent, TriggerKind, TriggerRef,
    UserInputChannel,
};
use crate::telemetry::{TelemetryClient, TelemetryCorrelation};
use kaguya_protocol::proto;

use super::{handlers, PipelineComponents, SessionState};

async fn finalize_active_generation(
    event_store: &EventStore,
    session: &SessionState,
    outcome: EventOutcome,
    default_interrupt_reason: Option<&str>,
) -> anyhow::Result<Option<FinalizedGeneration>> {
    let Some(active) = session.active_generation.as_ref() else {
        return Ok(None);
    };
    let completion = active.to_completion(outcome, default_interrupt_reason);
    let seq = event_store.complete_generation(&completion).await?;
    Ok(seq.map(|seq| FinalizedGeneration {
        seq,
        generation_id: completion.generation_id,
        content: completion.content,
        emotions: completion.emotions,
    }))
}

async fn prepare_p3_continuation(
    event_store: &EventStore,
    session: &SessionState,
    output: &OutputManager,
    trigger_id: &str,
    before_seq: u64,
    talker_ready: bool,
) -> std::result::Result<Option<(RecordedEvent, Vec<proto::ChatMessage>)>, ()> {
    if !talker_ready {
        return Ok(None);
    }
    let preempt = session
        .active_generation
        .as_ref()
        .map(|active| active.to_completion(EventOutcome::Interrupted, Some("preempted")));
    let begun = match event_store
        .begin_generation_with_history(
            &[trigger_id.to_string()],
            &[],
            Some(before_seq),
            preempt.as_ref(),
        )
        .await
    {
        Ok(begun) => begun,
        Err(error) => {
            error!(
                %trigger_id,
                %error,
                "failed to persist P3 continuation generation; rejecting in degraded mode"
            );
            return Err(());
        }
    };
    if let Some(fin) = begun.preempted {
        output.send_response_complete(
            fin.seq,
            &fin.generation_id,
            EventOutcome::Interrupted,
            fin.content.as_deref(),
            &fin.emotions,
        );
    }
    Ok(Some((begun.generation, begun.history)))
}

pub async fn run(
    pipeline: &PipelineComponents<'_>,
    mut session: SessionState,
    mut narration: NarrationFilter,
    mut control_rx: mpsc::Receiver<ControlSignal>,
    mut input_rx: InputReceivers,
    mut talker_output_rx: mpsc::Receiver<TalkerEvent>,
    lifecycle: &mut LifecycleSupervisor,
    telemetry: &TelemetryClient,
    silence_enabled: bool,
) {
    let talker = pipeline.talker;
    let event_store = pipeline.event_store;
    let tools = pipeline.tools;
    let reasoner = pipeline.reasoner;
    let rag = pipeline.rag;

    loop {
        tokio::select! {
            biased;

            // ── P0: Control (inline — bypasses input queues and handlers) ──
            Some(ctrl) = control_rx.recv() => {
                match ctrl {
                    ControlSignal::Stop => {
                        info!("P0: STOP");
                        // P0 STOP finalizes and cancels the active Converse stream immediately
                        // rather than waiting on an inline BargeInAck round-trip; Talker's
                        // stream-cancel cleanup stops local playback and inference, and
                        // confirmed-spoken playback-boundary accounting for STOP/preemption is
                        // deferred to R7/R8.
                        let finalized = match finalize_active_generation(
                            event_store,
                            &session,
                            EventOutcome::Interrupted,
                            Some("stop"),
                        )
                        .await
                        {
                            Ok(fin) => fin,
                            Err(error) => {
                                error!(%error, "failed to finalize active generation on P0 STOP in SQLite");
                                None
                            }
                        };
                        if let Err(error) = event_store.interrupt_active_tasks().await {
                            error!(%error, "failed to mark active tasks interrupted in SQLite");
                        }
                        session.cancel_active_gen();
                        session.cancel_active_silence();
                        tools.cancel_all();
                        reasoner.cancel_all().await;
                        if let Some(fin) = finalized {
                            pipeline.output.send_response_complete(
                                fin.seq,
                                &fin.generation_id,
                                EventOutcome::Interrupted,
                                fin.content.as_deref(),
                                &fin.emotions,
                            );
                        }
                    }
                    ControlSignal::Shutdown => {
                        info!("P0: SHUTDOWN");
                        if let Err(error) = finalize_active_generation(
                            event_store,
                            &session,
                            EventOutcome::Abandoned,
                            None,
                        )
                        .await
                        {
                            error!(%error, "failed to abandon active generation on P0 SHUTDOWN");
                        }
                        session.cancel_active_gen();
                        session.cancel_active_silence();
                        tools.cancel_all();
                        reasoner.cancel_all().await;
                        lifecycle.shutdown(ShutdownReason::ControlShutdown).await;
                        break;
                    }
                }
            }

            // ── Talker Output ──
            Some(event) = talker_output_rx.recv() => {
                let out = match event {
                    TalkerEvent::Output(out) => out,
                    TalkerEvent::StreamFailed {
                        generation_id,
                        reason,
                    } => {
                        if !session.is_active_generation(&generation_id) {
                            debug!(
                                %generation_id,
                                active_generation_id = ?session.active_generation.as_ref().map(|g| g.id.as_str()),
                                "dropping stale Talker stream failure"
                            );
                            continue;
                        }
                        warn!(%generation_id, %reason, "Talker stream failed; finalizing active generation");
                        let finalized = match finalize_active_generation(
                            event_store,
                            &session,
                            EventOutcome::Failed,
                            Some(&reason),
                        )
                        .await
                        {
                            Ok(fin) => fin,
                            Err(error) => {
                                error!(%generation_id, %error, "failed to persist failed generation in SQLite");
                                None
                            }
                        };
                        session.cancel_active_gen();
                        if let Some(fin) = finalized {
                            pipeline.output.send_response_complete(
                                fin.seq,
                                &fin.generation_id,
                                EventOutcome::Failed,
                                fin.content.as_deref(),
                                &fin.emotions,
                            );
                        }
                        continue;
                    }
                };
                let generation_id = &out.generation_id;
                if !session.is_active_generation(generation_id) {
                    debug!(
                        %generation_id,
                        active_generation_id = ?session.active_generation.as_ref().map(|g| g.id.as_str()),
                        "dropping stale Talker generation event"
                    );
                    continue;
                }
                debug!(%generation_id, "processing Talker generation event");
                let actions = match out.payload {
                    Some(proto::talker_output::Payload::ResponseStarted(_)) => {
                        handlers::handle_response_started(&mut session, generation_id)
                    }
                    Some(proto::talker_output::Payload::Sentence(se)) => {
                        debug!(text = %se.text, "→ [SENTENCE]");
                        handlers::handle_sentence(&mut session, generation_id, &se.text)
                    }
                    Some(proto::talker_output::Payload::Emotion(em)) => {
                        handlers::handle_emotion(&mut session, generation_id, &em.emotion)
                    }
                    Some(proto::talker_output::Payload::ToolRequest(tr)) => {
                        info!(tool = %tr.tool_name, "→ [TOOL]");
                        let tool_exists = tools.has(&tr.tool_name);
                        let rejected_err = (!tool_exists).then(|| {
                            warn!(tool = %tr.tool_name, "rejecting unknown tool (likely hallucinated)");
                            serde_json::json!({
                                "error": format!(
                                    "Unknown tool '{}'. Available tools: {}",
                                    tr.tool_name, tools.name_list(),
                                ),
                            })
                            .to_string()
                        });
                        match event_store
                            .record_tool_request(
                                generation_id,
                                &tr.tool_name,
                                &tr.args_json,
                                rejected_err.as_deref(),
                            )
                            .await
                        {
                            Ok((req, _)) => {
                                telemetry.emit(
                                    "tool.request.recorded",
                                    TelemetryCorrelation {
                                        generation_id: Some(generation_id.to_string()),
                                        request_id: Some(req.id.clone()),
                                        ..Default::default()
                                    },
                                    serde_json::json!({ "registered": tool_exists }),
                                );
                                handlers::handle_tool_request(
                                    &session, generation_id, &tr.tool_name, &req.id, &tr.args_json, tool_exists,
                                )
                            }
                            Err(error) => {
                                error!(%generation_id, tool = %tr.tool_name, %error, "failed to persist tool_request; rejecting tool dispatch");
                                continue;
                            }
                        }
                    }
                    Some(proto::talker_output::Payload::DelegateRequest(dr)) => {
                        match event_store
                            .record_task_started(generation_id, &dr.description)
                            .await
                        {
                            Ok(task) => {
                                info!(task = %task.id, "→ [DELEGATE]");
                                handlers::handle_delegate_request(
                                    &session,
                                    generation_id,
                                    &task.id,
                                    &dr.description,
                                )
                            }
                            Err(error) => {
                                error!(%generation_id, %error, "failed to persist task; rejecting delegation");
                                continue;
                            }
                        }
                    }
                    Some(proto::talker_output::Payload::BargeInAck(ack)) => {
                        debug!("← BargeInAck");
                        handlers::handle_barge_in_ack(
                            &mut session,
                            generation_id,
                            &ack.spoken_text,
                            &ack.unspoken_text,
                        )
                    }
                    Some(proto::talker_output::Payload::ResponseComplete(rc)) => {
                        debug!(interrupted = rc.was_interrupted, "response complete");
                        let outcome = if rc.was_interrupted {
                            EventOutcome::Interrupted
                        } else {
                            EventOutcome::Completed
                        };
                        let Some(completion) = session
                            .active_generation(generation_id)
                            .map(|active| active.to_completion(outcome, Some("vad_barge_in")))
                        else {
                            continue;
                        };
                        let completed_seq = match event_store.complete_generation(&completion).await
                        {
                            Ok(Some(seq)) => seq,
                            Ok(None) => {
                                warn!(%generation_id, "generation already finalized before ResponseComplete; clearing stale active generation");
                                session.cancel_active_gen();
                                continue;
                            }
                            Err(error) => {
                                error!(%generation_id, %error, "failed to persist generation completion; skipping completion in degraded mode");
                                continue;
                            }
                        };
                        let triggers = match event_store.triggers_for_generation(generation_id).await {
                            Ok(t) => t,
                            Err(error) => {
                                error!(%generation_id, %error, "failed to load generation triggers");
                                vec![]
                            }
                        };
                        handlers::handle_response_complete(
                            &mut session,
                            generation_id,
                            completed_seq,
                            rc.was_interrupted,
                            &triggers,
                        )
                    }
                    None => continue,
                };
                if !actions.is_empty() {
                    pipeline.executor(&mut session).execute_all(actions).await;
                }
            }

            // ── P1: User Intent ──
            Some(event) = input_rx.p1.recv() => {
                let (text, channel, confidence, source_timestamp_ms, client_msg_id) = match event {
                    InputEvent::FinalTranscript {
                        text,
                        confidence,
                        source_timestamp_ms,
                    } => (
                        text,
                        UserInputChannel::Voice,
                        Some(confidence),
                        source_timestamp_ms,
                        None,
                    ),
                    InputEvent::TextCommand { text, client_msg_id } => {
                        (text, UserInputChannel::Typed, None, None, client_msg_id)
                    }
                    _ => continue,
                };
                info!(text = %text, ?channel, "P1: user intent");

                let recorded = match event_store
                    .record_user_input(
                        &text,
                        channel,
                        confidence,
                        source_timestamp_ms,
                        client_msg_id.as_deref(),
                    )
                    .await
                {
                    Ok(rec) => rec,
                    Err(error) => {
                        error!(%error, "failed to persist P1 user_input; rejecting event in degraded mode");
                        continue;
                    }
                };

                if recorded.deduplicated {
                    info!(input_id = %recorded.id, "duplicate client_msg_id suppressed");
                    pipeline.output.send_user_input_echo(
                        recorded.seq,
                        &recorded.id,
                        &recorded.content,
                        recorded.channel,
                    );
                    continue;
                }

                let ready = talker.is_ready();
                if !ready {
                    warn!(
                        readiness = ?talker.readiness(),
                        "P1 user intent: Talker not ready"
                    );
                }

                let (retrieval, begun_opt, tool_defs, tasks, rag_elapsed_ms) = if ready {
                    let rag_started = std::time::Instant::now();
                    let retrieval = rag.retrieve(&text).await;
                    let rag_elapsed_ms = rag_started.elapsed().as_millis() as u64;
                    let retrieved_memory_ids: Vec<String> =
                        retrieval.iter().map(|result| result.id.clone()).collect();
                    let preempt = session.active_generation.as_ref().map(|active| {
                        active.to_completion(EventOutcome::Interrupted, Some("preempted"))
                    });
                    match event_store
                        .begin_generation_with_history(
                            &[recorded.id.clone()],
                            &retrieved_memory_ids,
                            Some(recorded.seq),
                            preempt.as_ref(),
                        )
                        .await
                    {
                        Ok(begun) => (
                            retrieval,
                            Some(begun),
                            tools.definitions(),
                            reasoner.active_tasks().await,
                            Some(rag_elapsed_ms),
                        ),
                        Err(error) => {
                            error!(input_id = %recorded.id, %error, "failed to persist P1 generation; skipping dispatch in degraded mode");
                            (vec![], None, vec![], vec![], None)
                        }
                    }
                } else {
                    (vec![], None, vec![], vec![], None)
                };

                let (gen_record, recent) = match begun_opt {
                    Some(begun) => {
                        if let Some(fin) = begun.preempted {
                            pipeline.output.send_response_complete(
                                fin.seq,
                                &fin.generation_id,
                                EventOutcome::Interrupted,
                                fin.content.as_deref(),
                                &fin.emotions,
                            );
                        }
                        if let Some(duration_ms) = rag_elapsed_ms {
                            let rag_result_count = retrieval.len();
                            let rag_top_score = retrieval
                                .iter()
                                .map(|result| result.score)
                                .fold(None, |best: Option<f32>, score| {
                                    Some(best.map_or(score, |current| current.max(score)))
                                });
                            let mut rag_source_counts =
                                std::collections::BTreeMap::<String, usize>::new();
                            for result in &retrieval {
                                *rag_source_counts
                                    .entry(result.retriever.clone())
                                    .or_insert(0) += 1;
                            }
                            telemetry.emit(
                                "rag.retrieve.completed",
                                TelemetryCorrelation {
                                    input_id: Some(recorded.id.clone()),
                                    generation_id: Some(begun.generation.id.clone()),
                                    ..Default::default()
                                },
                                serde_json::json!({
                                    "duration_ms": duration_ms,
                                    "fused_hits": rag_result_count,
                                    "top_score": rag_top_score,
                                    "source_counts": rag_source_counts,
                                    "query_chars": text.chars().count(),
                                }),
                            );
                        }
                        (Some(begun.generation), begun.history)
                    }
                    None => (None, vec![]),
                };

                let trigger_ref = TriggerRef {
                    id: recorded.id,
                    kind: TriggerKind::UserInput,
                };
                let actions = handlers::handle_user_intent(
                    &mut session,
                    recorded.seq,
                    recorded.channel,
                    gen_record.as_ref().map(|g| (g.seq, g.id.as_str())),
                    trigger_ref,
                    &text,
                    ready && gen_record.is_some(),
                    &retrieval,
                    recent,
                    tool_defs,
                    &tasks,
                );
                if !actions.is_empty() {
                    pipeline.executor(&mut session).execute_all(actions).await;
                }
            }

            // ── P2: ASR States ──
            Some(event) = input_rx.p2.recv() => {
                match event {
                    InputEvent::VadSpeechStart => {
                        debug!("P2: vad_speech_start → BARGE-IN");
                        let actions = handlers::handle_vad_speech_start(&mut session);
                        pipeline.executor(&mut session).execute_all(actions).await;
                    }
                    InputEvent::PartialTranscript { text } => {
                        debug!(text = %text, "P2: partial");
                    }
                    InputEvent::VadSpeechEnd { .. } => {
                        debug!("P2: vad_speech_end");
                    }
                    _ => {}
                }
            }

            // ── P3: Tool/Reasoner Results ──
            Some(event) = input_rx.p3.recv() => {
                let actions = match event {
                    InputEvent::ToolResult { request_id, tool_name, content } => {
                        info!(id = %request_id, tool = %tool_name, "P3: tool result");
                        let result_rec = match event_store
                            .record_tool_result(&request_id, &tool_name, &content)
                            .await
                        {
                            Ok(Some(rec)) => rec,
                            Ok(None) => {
                                debug!(%request_id, tool = %tool_name, "ignoring late tool_result for already finalized tool_request");
                                continue;
                            }
                            Err(error) => {
                                error!(%request_id, %error, "failed to persist tool_result; rejecting in degraded mode");
                                continue;
                            }
                        };
                        let ready = talker.is_ready();
                        let Ok(continuation) = prepare_p3_continuation(
                            event_store,
                            &session,
                            pipeline.output,
                            &result_rec.id,
                            result_rec.seq,
                            ready,
                        )
                        .await
                        else {
                            continue;
                        };
                        let (gen_rec, recent) = continuation.unzip();
                        let recent = recent.unwrap_or_default();
                        let tool_defs = tools.definitions();
                        let tasks = reasoner.active_tasks().await;
                        handlers::handle_tool_result(
                            &mut session,
                            gen_rec.as_ref().map(|g| (g.seq, g.id.as_str())),
                            TriggerRef {
                                id: result_rec.id,
                                kind: TriggerKind::ToolResult,
                            },
                            &request_id,
                            &content,
                            ready && gen_rec.is_some(),
                            recent,
                            tool_defs,
                            &tasks,
                        )
                    }
                    InputEvent::ReasonerStep { task_id, description } => {
                        if session.is_generating() || !narration.should_narrate(&description) {
                            continue;
                        }
                        let should_narrate = true;
                        let step_rec = match event_store
                            .record_reasoner_step(&task_id, &description)
                            .await
                        {
                            Ok(rec) => rec,
                            Err(error) => {
                                error!(%task_id, %error, "failed to persist reasoner_step");
                                continue;
                            }
                        };
                        let ready = talker.is_ready();
                        if !ready {
                            continue;
                        }
                        let recent = match event_store.recent_for_prompt(Some(step_rec.seq)).await {
                            Ok(h) => h,
                            Err(error) => {
                                error!(%error, "failed to read history for reasoner_step");
                                continue;
                            }
                        };
                        let gen_rec = match event_store
                            .begin_generation(&[step_rec.id.clone()], &[])
                            .await
                        {
                            Ok(g) => g,
                            Err(error) => {
                                error!(%error, "failed to persist narration generation");
                                continue;
                            }
                        };
                        handlers::handle_reasoner_step(
                            &mut session,
                            Some((gen_rec.seq, gen_rec.id.as_str())),
                            TriggerRef {
                                id: step_rec.id,
                                kind: TriggerKind::ReasonerStep,
                            },
                            &task_id,
                            &description,
                            should_narrate,
                            ready,
                            recent,
                        )
                    }
                    InputEvent::ReasonerCompleted { task_id, summary } => {
                        info!(task_id = %task_id, "P3: reasoner done");
                        let res_rec = match event_store
                            .record_reasoner_completed(&task_id, &summary)
                            .await
                        {
                            Ok(Some(rec)) => rec,
                            Ok(None) => {
                                debug!(%task_id, "ignoring late reasoner_result for already finalized task");
                                continue;
                            }
                            Err(error) => {
                                error!(%task_id, %error, "failed to persist reasoner_result");
                                continue;
                            }
                        };
                        let ready = talker.is_ready();
                        let Ok(continuation) = prepare_p3_continuation(
                            event_store,
                            &session,
                            pipeline.output,
                            &res_rec.id,
                            res_rec.seq,
                            ready,
                        )
                        .await
                        else {
                            continue;
                        };
                        let (gen_rec, recent) = continuation.unzip();
                        let recent = recent.unwrap_or_default();
                        let tool_defs = tools.definitions();
                        let tasks = reasoner.active_tasks().await;
                        handlers::handle_reasoner_completed(
                            &mut session,
                            gen_rec.as_ref().map(|g| (g.seq, g.id.as_str())),
                            TriggerRef {
                                id: res_rec.id,
                                kind: TriggerKind::ReasonerResult,
                            },
                            &task_id,
                            &summary,
                            ready && gen_rec.is_some(),
                            recent,
                            tool_defs,
                            &tasks,
                        )
                    }
                    InputEvent::ReasonerError { task_id, message, code } => {
                        warn!(task_id = %task_id, err = %message, "P3: reasoner error");
                        let fail_rec = match event_store
                            .record_reasoner_failed(&task_id, code, &message)
                            .await
                        {
                            Ok(Some(rec)) => rec,
                            Ok(None) => {
                                debug!(%task_id, "ignoring late reasoner_failure for already finalized task");
                                continue;
                            }
                            Err(error) => {
                                error!(%task_id, %error, "failed to persist reasoner_failure");
                                continue;
                            }
                        };
                        let ready = talker.is_ready();
                        let Ok(continuation) = prepare_p3_continuation(
                            event_store,
                            &session,
                            pipeline.output,
                            &fail_rec.id,
                            fail_rec.seq,
                            ready,
                        )
                        .await
                        else {
                            continue;
                        };
                        let (gen_rec, recent) = continuation.unzip();
                        let recent = recent.unwrap_or_default();
                        let tool_defs = tools.definitions();
                        let tasks = reasoner.active_tasks().await;
                        handlers::handle_reasoner_failed(
                            &mut session,
                            gen_rec.as_ref().map(|g| (g.seq, g.id.as_str())),
                            TriggerRef {
                                id: fail_rec.id,
                                kind: TriggerKind::ReasonerFailure,
                            },
                            proto::ReasonerFailure { task_id, message, code },
                            ready && gen_rec.is_some(),
                            recent,
                            tool_defs,
                            &tasks,
                        )
                    }
                    _ => continue,
                };
                if !actions.is_empty() {
                    pipeline.executor(&mut session).execute_all(actions).await;
                }
            }

            // ── P4: Silence ──
            Some(event) = input_rx.p4.recv() => {
                if let InputEvent::SilenceExceeded { duration, tier } = event {
                    debug!(secs = duration.as_secs(), tier, "P4: silence");
                    if !silence_enabled || session.is_generating() || !talker.is_ready() {
                        continue;
                    }
                    let duration_ms = duration.as_millis().min(u64::MAX as u128) as u64;
                    let sil_rec = match event_store
                        .record_silence_trigger(
                            duration_ms,
                            Some(tier),
                            session.last_completed_generation_id.as_deref(),
                        )
                        .await
                    {
                        Ok(rec) => rec,
                        Err(error) => {
                            error!(%error, "failed to persist silence_trigger");
                            continue;
                        }
                    };
                    let recent = match event_store.recent_for_prompt(Some(sil_rec.seq)).await {
                        Ok(h) => h,
                        Err(error) => {
                            error!(%error, "failed to read history for silence_trigger");
                            continue;
                        }
                    };
                    let gen_rec = match event_store
                        .begin_generation(&[sil_rec.id.clone()], &[])
                        .await
                    {
                        Ok(g) => g,
                        Err(error) => {
                            error!(%error, "failed to persist silence generation");
                            continue;
                        }
                    };
                    let tool_defs = tools.definitions();
                    let actions = handlers::handle_silence(
                        &mut session,
                        Some((gen_rec.seq, gen_rec.id.as_str())),
                        TriggerRef {
                            id: sil_rec.id,
                            kind: TriggerKind::SilenceTrigger,
                        },
                        duration,
                        silence_enabled,
                        true,
                        recent,
                        tool_defs,
                    );
                    if !actions.is_empty() {
                        pipeline.executor(&mut session).execute_all(actions).await;
                    }
                }
            }

            // ── P5: Telemetry ──
            Some(event) = input_rx.p5.recv() => {
                if let InputEvent::Telemetry { data } = event {
                    debug!(?data, "P5: telemetry");
                }
            }
        }
    }
}
