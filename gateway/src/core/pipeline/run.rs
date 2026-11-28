//! Gateway event-loop orchestration.
//!
//! Receives assembled components and event channels from the application.
//! P0 control remains separate from the input queues and handler/action path.
//! Authoritative writes to `event_records` run before dispatch; runtime write
//! failures reject the affected event cleanly and keep Gateway running in a
//! degraded state rather than shutting down via P0.

use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::core::input_stream::InputReceivers;
use crate::core::narration::NarrationFilter;
use crate::core::types::{ControlSignal, InputEvent};
use crate::lifecycle::{LifecycleSupervisor, ShutdownReason};
use crate::storage::events::{
    EventStore, TriggerRef, UserInputChannel, OUTCOME_ABANDONED, OUTCOME_COMPLETED,
    OUTCOME_INTERRUPTED,
};
use crate::telemetry::{TelemetryClient, TelemetryCorrelation};
use kaguya_protocol::proto;

use super::{handlers, PipelineComponents, SessionState};

async fn finalize_active_generation(
    event_store: &EventStore,
    session: &mut SessionState,
    outcome: &str,
    default_interrupt_reason: Option<&str>,
) -> Option<(u64, String)> {
    let generation_id = session.active_generation_id.clone()?;
    let fallback_seq = session.active_generation_seq.unwrap_or(0);
    let (content, unspoken_text) = if outcome == OUTCOME_INTERRUPTED {
        match &session.active_generation_barge_in {
            Some((spoken, unspoken)) => (
                (!spoken.trim().is_empty()).then(|| spoken.trim().to_string()),
                (!unspoken.trim().is_empty()).then(|| unspoken.trim().to_string()),
            ),
            None => {
                let acc = session.current_response.trim();
                ((!acc.is_empty()).then(|| acc.to_string()), None)
            }
        }
    } else {
        let acc = session.current_response.trim();
        ((!acc.is_empty()).then(|| acc.to_string()), None)
    };
    let interrupt_reason = session
        .active_generation_interrupt_reason
        .as_deref()
        .or(default_interrupt_reason);
    let seq = match event_store
        .complete_generation(
            &generation_id,
            content.as_deref(),
            outcome,
            unspoken_text.as_deref(),
            interrupt_reason,
            &session.active_generation_emotions,
            &session.active_generation_retrieved_memory_ids,
        )
        .await
    {
        Ok(Some(seq)) => seq,
        Ok(None) => fallback_seq,
        Err(error) => {
            error!(%generation_id, %error, "failed to finalize superseded generation in SQLite");
            fallback_seq
        }
    };
    Some((seq, generation_id))
}

pub async fn run(
    pipeline: &PipelineComponents<'_>,
    mut session: SessionState,
    mut narration: NarrationFilter,
    mut control_rx: mpsc::Receiver<ControlSignal>,
    mut input_rx: InputReceivers,
    mut talker_output_rx: mpsc::Receiver<proto::TalkerOutput>,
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
                        let interrupted = finalize_active_generation(
                            event_store,
                            &mut session,
                            OUTCOME_INTERRUPTED,
                            Some("stop"),
                        )
                        .await;
                        if let Err(error) = event_store.interrupt_active_tasks().await {
                            error!(%error, "failed to mark active tasks interrupted in SQLite");
                        }
                        if let Some((_, ref generation_id)) = interrupted {
                            talker.barge_in(generation_id).await;
                        }
                        session.cancel_active_gen();
                        session.cancel_active_silence();
                        reasoner.cancel_all().await;
                        if let Some((seq, generation_id)) = interrupted {
                            pipeline.output.send_response_complete(seq, &generation_id, true);
                        }
                    }
                    ControlSignal::Shutdown => {
                        info!("P0: SHUTDOWN");
                        let _ = finalize_active_generation(
                            event_store,
                            &mut session,
                            OUTCOME_ABANDONED,
                            None,
                        )
                        .await;
                        session.cancel_active_gen();
                        session.cancel_active_silence();
                        reasoner.cancel_all().await;
                        lifecycle.shutdown(ShutdownReason::ControlShutdown).await;
                        break;
                    }
                }
            }

            // ── Talker Output ──
            Some(out) = talker_output_rx.recv() => {
                let generation_id = &out.generation_id;
                if !session.is_active_generation(generation_id) {
                    debug!(
                        %generation_id,
                        active_generation_id = ?session.active_generation_id,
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
                            Ok((req, _)) => handlers::handle_tool_request(
                                &session,
                                generation_id,
                                &tr.tool_name,
                                &req.id,
                                &tr.args_json,
                                tool_exists,
                            ),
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
                            OUTCOME_INTERRUPTED
                        } else {
                            OUTCOME_COMPLETED
                        };
                        let (final_content, unspoken_text) = if rc.was_interrupted {
                            match &session.active_generation_barge_in {
                                Some((spoken, unspoken)) => (
                                    (!spoken.trim().is_empty()).then(|| spoken.trim().to_string()),
                                    (!unspoken.trim().is_empty()).then(|| unspoken.trim().to_string()),
                                ),
                                None => {
                                    let acc = session.current_response.trim();
                                    ((!acc.is_empty()).then(|| acc.to_string()), None)
                                }
                            }
                        } else {
                            let acc = session.current_response.trim();
                            ((!acc.is_empty()).then(|| acc.to_string()), None)
                        };
                        let interrupt_reason = rc.was_interrupted.then(|| {
                            session
                                .active_generation_interrupt_reason
                                .clone()
                                .unwrap_or_else(|| "vad_barge_in".into())
                        });
                        let fallback_seq = session.active_generation_seq.unwrap_or(0);
                        let completed_seq = match event_store
                            .complete_generation(
                                generation_id,
                                final_content.as_deref(),
                                outcome,
                                unspoken_text.as_deref(),
                                interrupt_reason.as_deref(),
                                &session.active_generation_emotions,
                                &session.active_generation_retrieved_memory_ids,
                            )
                            .await
                        {
                            Ok(Some(seq)) => seq,
                            Ok(None) => fallback_seq,
                            Err(error) => {
                                error!(%generation_id, %error, "failed to persist generation completion");
                                fallback_seq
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

                let (retrieval, recent, tool_defs, tasks, rag_elapsed_ms) = if ready {
                    let rag_started = std::time::Instant::now();
                    let retrieval = rag.retrieve(&text).await;
                    let rag_elapsed_ms = rag_started.elapsed().as_millis() as u64;
                    match event_store.recent_for_prompt(Some(recorded.seq)).await {
                        Ok(history) => (
                            retrieval,
                            history,
                            tools.definitions(),
                            reasoner.active_tasks().await,
                            Some(rag_elapsed_ms),
                        ),
                        Err(error) => {
                            error!(%error, "failed to read prompt history; skipping P1 dispatch in degraded mode");
                            (retrieval, vec![], vec![], vec![], None)
                        }
                    }
                } else {
                    (vec![], vec![], vec![], vec![], None)
                };

                let rag_result_count = retrieval.len();
                let rag_top_score = retrieval
                    .iter()
                    .map(|result| result.score)
                    .fold(None, |best: Option<f32>, score| {
                        Some(best.map_or(score, |current| current.max(score)))
                    });
                let mut rag_source_counts = std::collections::BTreeMap::<String, usize>::new();
                let mut retrieved_memory_ids = Vec::with_capacity(retrieval.len());
                for result in &retrieval {
                    *rag_source_counts.entry(result.retriever.clone()).or_insert(0) += 1;
                    retrieved_memory_ids.push(result.id.clone());
                }

                let gen_record = if rag_elapsed_ms.is_some() {
                    match event_store
                        .begin_generation(&[recorded.id.clone()], &retrieved_memory_ids)
                        .await
                    {
                        Ok(gen_rec) => {
                            if let Some((old_seq, old_gen_id)) = finalize_active_generation(
                                event_store,
                                &mut session,
                                OUTCOME_INTERRUPTED,
                                Some("preempted"),
                            )
                            .await
                            {
                                pipeline
                                    .output
                                    .send_response_complete(old_seq, &old_gen_id, true);
                            }
                            Some(gen_rec)
                        }
                        Err(error) => {
                            error!(input_id = %recorded.id, %error, "failed to persist P1 generation; skipping dispatch in degraded mode");
                            None
                        }
                    }
                } else {
                    None
                };

                if let (Some(duration_ms), Some(ref gen_rec)) = (rag_elapsed_ms, &gen_record) {
                    telemetry.emit(
                        "rag.retrieve.completed",
                        TelemetryCorrelation {
                            input_id: Some(recorded.id.clone()),
                            generation_id: Some(gen_rec.id.clone()),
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

                let trigger_ref = TriggerRef {
                    id: recorded.id,
                    kind: "user_input".into(),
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
                            Ok(rec) => rec,
                            Err(error) => {
                                error!(%request_id, %error, "failed to persist tool_result; rejecting in degraded mode");
                                continue;
                            }
                        };
                        let ready = talker.is_ready();
                        let (gen_rec, recent) = if ready {
                            let recent = match event_store.recent_for_prompt(Some(result_rec.seq)).await {
                                Ok(h) => h,
                                Err(error) => {
                                    error!(%error, "failed to read history for tool_result");
                                    continue;
                                }
                            };
                            match event_store.begin_generation(&[result_rec.id.clone()], &[]).await {
                                Ok(gen_rec) => {
                                    if let Some((old_seq, old_gen_id)) = finalize_active_generation(
                                        event_store,
                                        &mut session,
                                        OUTCOME_INTERRUPTED,
                                        Some("preempted"),
                                    )
                                    .await
                                    {
                                        pipeline
                                            .output
                                            .send_response_complete(old_seq, &old_gen_id, true);
                                    }
                                    (Some(gen_rec), recent)
                                }
                                Err(error) => {
                                    error!(%error, "failed to persist tool continuation generation");
                                    (None, vec![])
                                }
                            }
                        } else {
                            (None, vec![])
                        };
                        let tool_defs = tools.definitions();
                        let tasks = reasoner.active_tasks().await;
                        handlers::handle_tool_result(
                            &mut session,
                            gen_rec.as_ref().map(|g| (g.seq, g.id.as_str())),
                            TriggerRef {
                                id: result_rec.id,
                                kind: "tool_result".into(),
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
                        let should_narrate = narration.should_narrate(&description);
                        if !should_narrate || session.is_generating() {
                            continue;
                        }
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
                                kind: "reasoner_step".into(),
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
                            Ok(rec) => rec,
                            Err(error) => {
                                error!(%task_id, %error, "failed to persist reasoner_result");
                                continue;
                            }
                        };
                        let ready = talker.is_ready();
                        let (gen_rec, recent) = if ready {
                            let recent = match event_store.recent_for_prompt(Some(res_rec.seq)).await {
                                Ok(h) => h,
                                Err(error) => {
                                    error!(%error, "failed to read history for reasoner_result");
                                    continue;
                                }
                            };
                            match event_store.begin_generation(&[res_rec.id.clone()], &[]).await {
                                Ok(gen_rec) => {
                                    if let Some((old_seq, old_gen_id)) = finalize_active_generation(
                                        event_store,
                                        &mut session,
                                        OUTCOME_INTERRUPTED,
                                        Some("preempted"),
                                    )
                                    .await
                                    {
                                        pipeline
                                            .output
                                            .send_response_complete(old_seq, &old_gen_id, true);
                                    }
                                    (Some(gen_rec), recent)
                                }
                                Err(error) => {
                                    error!(%error, "failed to persist reasoner result generation");
                                    (None, vec![])
                                }
                            }
                        } else {
                            (None, vec![])
                        };
                        let tool_defs = tools.definitions();
                        let tasks = reasoner.active_tasks().await;
                        handlers::handle_reasoner_completed(
                            &mut session,
                            gen_rec.as_ref().map(|g| (g.seq, g.id.as_str())),
                            TriggerRef {
                                id: res_rec.id,
                                kind: "reasoner_result".into(),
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
                            Ok(rec) => rec,
                            Err(error) => {
                                error!(%task_id, %error, "failed to persist reasoner_failure");
                                continue;
                            }
                        };
                        let ready = talker.is_ready();
                        let (gen_rec, recent) = if ready {
                            let recent = match event_store.recent_for_prompt(Some(fail_rec.seq)).await {
                                Ok(h) => h,
                                Err(error) => {
                                    error!(%error, "failed to read history for reasoner_failure");
                                    continue;
                                }
                            };
                            match event_store.begin_generation(&[fail_rec.id.clone()], &[]).await {
                                Ok(gen_rec) => {
                                    if let Some((old_seq, old_gen_id)) = finalize_active_generation(
                                        event_store,
                                        &mut session,
                                        OUTCOME_INTERRUPTED,
                                        Some("preempted"),
                                    )
                                    .await
                                    {
                                        pipeline
                                            .output
                                            .send_response_complete(old_seq, &old_gen_id, true);
                                    }
                                    (Some(gen_rec), recent)
                                }
                                Err(error) => {
                                    error!(%error, "failed to persist reasoner failure generation");
                                    (None, vec![])
                                }
                            }
                        } else {
                            (None, vec![])
                        };
                        let tool_defs = tools.definitions();
                        let tasks = reasoner.active_tasks().await;
                        handlers::handle_reasoner_failed(
                            &mut session,
                            gen_rec.as_ref().map(|g| (g.seq, g.id.as_str())),
                            TriggerRef {
                                id: fail_rec.id,
                                kind: "reasoner_failure".into(),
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
                            kind: "silence_trigger".into(),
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
