//! Action executor — maps `PipelineAction` values to real side effects.
//!
//! The executor is intentionally thin: it holds references to all Gateway
//! components and performs one I/O call per action variant. All decision
//! logic lives in the handlers; the executor is a mechanical dispatch layer.

use std::sync::Arc;

use tokio::sync::{mpsc, RwLock};
use tracing::{debug, info, warn};

use crate::capabilities::RagCapability;
use crate::clients::reasoner::ReasonerManager;
use crate::clients::talker::TalkerClient;
use crate::core::context;
use crate::core::output::OutputManager;
use crate::core::persona::Persona;
use crate::core::silence::SilenceTimers;
use crate::core::types::InputEvent;
use crate::storage::events::EventStore;
use crate::tools::ToolRegistry;
use kaguya_protocol::proto;

use super::types::{PipelineAction, SessionState};

/// All Gateway component references needed by the executor, minus
/// `SessionState`. Constructed once before the event loop; lends short-lived
/// [`ActionExecutor`] instances per select-branch via [`executor()`](Self::executor).
pub struct PipelineComponents<'a> {
    pub talker: &'a TalkerClient,
    pub event_store: &'a Arc<EventStore>,
    pub output: &'a OutputManager,
    pub tools: &'a ToolRegistry,
    pub reasoner: &'a ReasonerManager,
    pub rag: &'a Arc<dyn RagCapability>,
    pub silence: &'a SilenceTimers,
    pub persona: &'a Persona,
    pub shared_persona: &'a Arc<RwLock<proto::PersonaConfig>>,
    pub talker_output_tx: mpsc::Sender<proto::TalkerOutput>,
    pub p3_tx: mpsc::Sender<InputEvent>,
}

impl<'a> PipelineComponents<'a> {
    /// Borrow `SessionState` to produce a ready-to-run executor.
    pub fn executor<'b>(&'b self, state: &'b mut SessionState) -> ActionExecutor<'b>
    where
        'a: 'b,
    {
        ActionExecutor {
            talker: self.talker,
            event_store: self.event_store,
            output: self.output,
            tools: self.tools,
            reasoner: self.reasoner,
            rag: self.rag,
            silence: self.silence,
            persona: self.persona,
            shared_persona: self.shared_persona,
            talker_output_tx: self.talker_output_tx.clone(),
            p3_tx: self.p3_tx.clone(),
            state,
        }
    }
}

/// Bridges [`PipelineAction`] values to real component calls.
/// Produced by [`PipelineComponents::executor()`] per select-branch.
pub struct ActionExecutor<'a> {
    pub talker: &'a TalkerClient,
    pub event_store: &'a Arc<EventStore>,
    pub output: &'a OutputManager,
    pub tools: &'a ToolRegistry,
    pub reasoner: &'a ReasonerManager,
    pub rag: &'a Arc<dyn RagCapability>,
    pub silence: &'a SilenceTimers,
    pub persona: &'a Persona,
    pub shared_persona: &'a Arc<RwLock<proto::PersonaConfig>>,
    pub talker_output_tx: mpsc::Sender<proto::TalkerOutput>,
    pub p3_tx: mpsc::Sender<InputEvent>,
    pub state: &'a mut SessionState,
}

impl<'a> ActionExecutor<'a> {
    /// Execute actions sequentially in the order returned by the handler.
    pub async fn execute_all(&mut self, actions: Vec<PipelineAction>) {
        for action in actions {
            self.execute_one(action).await;
        }
    }

    async fn execute_one(&mut self, action: PipelineAction) {
        match action {
            // ── Talker dispatch ──
            PipelineAction::DispatchTalker {
                context,
                kind,
                trigger_ids,
            } => {
                let generation_id = context.generation_id.clone();
                debug!(?kind, %generation_id, "executor: dispatching Talker");
                let token = self
                    .talker
                    .dispatch(context, trigger_ids, self.talker_output_tx.clone())
                    .await;
                if let Some(active) = self.state.active_generation_mut(&generation_id) {
                    active.cancel_token = Some(token);
                } else {
                    token.cancel();
                }
            }

            PipelineAction::BargeIn { generation_id } => {
                self.talker.barge_in(&generation_id).await;
            }

            // ── Output routing ──
            PipelineAction::SendResponseStarted {
                seq,
                generation_id,
                triggered_by,
            } => {
                self.output
                    .send_response_started(seq, &generation_id, &triggered_by);
            }

            PipelineAction::SendSentence {
                generation_id,
                text,
            } => {
                self.output.send_sentence(&generation_id, &text);
            }

            PipelineAction::SendEmotion {
                generation_id,
                emotion,
            } => {
                self.output.send_emotion(&generation_id, &emotion);
            }

            PipelineAction::SendResponseComplete {
                seq,
                generation_id,
                was_interrupted,
                content,
                emotions,
            } => {
                self.output.send_response_complete(
                    seq,
                    &generation_id,
                    was_interrupted,
                    content.as_deref(),
                    &emotions,
                );
            }

            PipelineAction::SendUserInput {
                seq,
                input_id,
                text,
                channel,
            } => {
                self.output.send_user_input(seq, &input_id, &text, channel);
            }

            // ── Tool / Reasoner dispatch ──
            PipelineAction::DispatchTool {
                generation_id,
                request_id,
                tool_name,
                args_json,
            } => {
                debug!(%generation_id, %request_id, %tool_name, "executor: dispatching tool");
                self.tools
                    .dispatch(request_id, tool_name, args_json, self.p3_tx.clone());
            }

            PipelineAction::StartReasoner {
                generation_id,
                task_id,
                description,
            } => {
                self.reasoner
                    .start(generation_id, task_id, description, self.p3_tx.clone())
                    .await;
            }

            // ── Post-response ──
            PipelineAction::EvaluateAndStoreMemory {
                user_input,
                assistant_response,
                source_record_ids,
            } => {
                self.rag
                    .evaluate_and_store(&user_input, &assistant_response, &source_record_ids)
                    .await;
            }

            PipelineAction::UpdatePersonaIfChanged => {
                let new_memory_md = self.rag.export_memory_md().await;
                if new_memory_md != self.state.last_memory_md {
                    info!("memory changed, pushing updated persona to Talker");
                    self.state.last_memory_md = new_memory_md;
                    let new_persona = proto::PersonaConfig {
                        soul_md: self.persona.soul().await,
                        identity_md: self.persona.identity().await,
                        memory_md: self.state.last_memory_md.clone(),
                    };
                    *self.shared_persona.write().await = new_persona.clone();
                    let _ = self.talker.update_persona(new_persona).await;
                }
            }

            PipelineAction::PrefillCache => {
                let tasks = self.reasoner.active_tasks().await;
                match context::for_prefill(self.event_store, self.tools, &tasks).await {
                    Ok(pctx) => self.talker.prefill_cache(pctx).await,
                    Err(error) => {
                        warn!(%error, "skipping speculative prefill due to storage error")
                    }
                }
            }

            // ── Silence ──
            PipelineAction::StartSilenceTimers => {
                if let Some(t) = self.state.active_silence.take() {
                    t.cancel();
                }
                self.state.active_silence = Some(self.silence.start());
            }
        }
    }
}
