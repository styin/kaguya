//! R1c acceptance tests covering durable SQLite persistence, restart recovery,
//! startup vs. runtime degraded storage policy, unavailable Talker echo,
//! duplicate `client_msg_id` deduplication, barge-in interruption persistence,
//! prompt trimming & `compaction_summary`, soft-delete memory cascade, and live
//! `/ws?since_seq=<u64>` reconnect/replay.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, Notify, RwLock};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tokio_util::sync::CancellationToken;

use kaguya_gateway::capabilities::RagCapability;
use kaguya_gateway::clients::reasoner::ReasonerManager;
use kaguya_gateway::clients::talker::TalkerClient;
use kaguya_gateway::config::RagConfig;
use kaguya_gateway::core::input_stream;
use kaguya_gateway::core::narration::NarrationFilter;
use kaguya_gateway::core::output::OutputManager;
use kaguya_gateway::core::persona::Persona;
use kaguya_gateway::core::pipeline::{self, PipelineComponents, SessionState};
use kaguya_gateway::core::silence::SilenceTimers;
use kaguya_gateway::core::types::{ControlSignal, InputEvent, MetadataEvent};
use kaguya_gateway::lifecycle::{LifecycleSupervisor, Readiness, ReconnectPolicy};
use kaguya_gateway::rag::RagEngine;
use kaguya_gateway::storage::events::{
    EventOutcome, EventStore, GenerationCompletion, TriggerKind, UserInputChannel,
};
use kaguya_gateway::storage::KaguyaDb;
use kaguya_gateway::telemetry::TelemetryClient;
use kaguya_gateway::tools::ToolRegistry;
use kaguya_protocol::proto;
use kaguya_protocol::proto::talker_service_server::{TalkerService, TalkerServiceServer};
use kaguya_protocol::session_scope::SessionScope;

fn test_scope() -> SessionScope {
    SessionScope::parse(
        "11111111-1111-4111-8111-111111111111",
        "22222222-2222-4222-8222-222222222222",
    )
    .unwrap()
}

fn fast_policy() -> ReconnectPolicy {
    ReconnectPolicy::bounded(
        1,
        Duration::from_millis(10),
        Duration::from_millis(10),
        Duration::from_millis(500),
    )
}

#[derive(Clone)]
enum StubMode {
    Normal {
        reply: &'static str,
    },
    HoldOpen {
        reply: &'static str,
    },
    InterruptOnBargeIn {
        spoken: &'static str,
        unspoken: &'static str,
    },
    DropCleanMidStream {
        partial: &'static str,
    },
    ErrorMidStream {
        partial: &'static str,
    },
    RejectConverse,
}

struct TestTalkerServer {
    mode: StubMode,
    converse_calls: Arc<AtomicUsize>,
    barge_in_seen: Arc<Notify>,
    release_complete: Arc<Notify>,
    starts: Arc<StdMutex<Vec<proto::GenerationStart>>>,
}

#[tonic::async_trait]
impl TalkerService for TestTalkerServer {
    type ConverseStream = ReceiverStream<Result<proto::TalkerOutput, tonic::Status>>;

    async fn converse(
        &self,
        req: tonic::Request<tonic::Streaming<proto::TalkerInput>>,
    ) -> Result<tonic::Response<Self::ConverseStream>, tonic::Status> {
        let call_index = self.converse_calls.fetch_add(1, Ordering::SeqCst);
        let mut input = req.into_inner();
        let first = input
            .message()
            .await?
            .ok_or_else(|| tonic::Status::invalid_argument("missing start"))?;
        let Some(proto::talker_input::Payload::Start(start)) = first.payload else {
            return Err(tonic::Status::invalid_argument("start must be first"));
        };
        let generation_id = start.generation_id.clone();
        self.starts.lock().unwrap().push(start);
        if matches!(self.mode, StubMode::RejectConverse) {
            return Err(tonic::Status::unavailable("talker rejected converse"));
        }
        let mode = self.mode.clone();
        let barge_in_seen = Arc::clone(&self.barge_in_seen);
        let release_complete = Arc::clone(&self.release_complete);
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let _ = tx
                .send(Ok(proto::TalkerOutput {
                    seq: 1,
                    generation_id: generation_id.clone(),
                    payload: Some(proto::talker_output::Payload::ResponseStarted(
                        proto::ResponseStarted {},
                    )),
                }))
                .await;

            match mode {
                StubMode::Normal { reply } | StubMode::HoldOpen { reply } => {
                    let hold = matches!(mode, StubMode::HoldOpen { .. }) && call_index == 0;
                    let _ = tx
                        .send(Ok(proto::TalkerOutput {
                            seq: 2,
                            generation_id: generation_id.clone(),
                            payload: Some(proto::talker_output::Payload::Sentence(
                                proto::SentenceEvent { text: reply.into() },
                            )),
                        }))
                        .await;
                    let _ = tx
                        .send(Ok(proto::TalkerOutput {
                            seq: 3,
                            generation_id: generation_id.clone(),
                            payload: Some(proto::talker_output::Payload::Emotion(
                                proto::EmotionEvent {
                                    emotion: "joy".into(),
                                },
                            )),
                        }))
                        .await;
                    if hold {
                        release_complete.notified().await;
                    }
                    let _ = tx
                        .send(Ok(proto::TalkerOutput {
                            seq: 4,
                            generation_id,
                            payload: Some(proto::talker_output::Payload::ResponseComplete(
                                proto::ResponseComplete {
                                    was_interrupted: false,
                                },
                            )),
                        }))
                        .await;
                }
                StubMode::InterruptOnBargeIn { spoken, unspoken } => {
                    let _ = tx
                        .send(Ok(proto::TalkerOutput {
                            seq: 2,
                            generation_id: generation_id.clone(),
                            payload: Some(proto::talker_output::Payload::Sentence(
                                proto::SentenceEvent {
                                    text: spoken.into(),
                                },
                            )),
                        }))
                        .await;
                    while let Ok(Some(msg)) = input.message().await {
                        if matches!(msg.payload, Some(proto::talker_input::Payload::BargeIn(_))) {
                            barge_in_seen.notify_one();
                            break;
                        }
                    }
                    let _ = tx
                        .send(Ok(proto::TalkerOutput {
                            seq: 3,
                            generation_id: generation_id.clone(),
                            payload: Some(proto::talker_output::Payload::BargeInAck(
                                proto::BargeInAck {
                                    spoken_text: spoken.into(),
                                    unspoken_text: unspoken.into(),
                                },
                            )),
                        }))
                        .await;
                    let _ = tx
                        .send(Ok(proto::TalkerOutput {
                            seq: 4,
                            generation_id,
                            payload: Some(proto::talker_output::Payload::ResponseComplete(
                                proto::ResponseComplete {
                                    was_interrupted: true,
                                },
                            )),
                        }))
                        .await;
                }
                StubMode::DropCleanMidStream { partial } => {
                    let _ = tx
                        .send(Ok(proto::TalkerOutput {
                            seq: 2,
                            generation_id,
                            payload: Some(proto::talker_output::Payload::Sentence(
                                proto::SentenceEvent {
                                    text: partial.into(),
                                },
                            )),
                        }))
                        .await;
                }
                StubMode::ErrorMidStream { partial } => {
                    let _ = tx
                        .send(Ok(proto::TalkerOutput {
                            seq: 2,
                            generation_id,
                            payload: Some(proto::talker_output::Payload::Sentence(
                                proto::SentenceEvent {
                                    text: partial.into(),
                                },
                            )),
                        }))
                        .await;
                    let _ = tx
                        .send(Err(tonic::Status::unavailable("talker stream crashed")))
                        .await;
                }
                StubMode::RejectConverse => unreachable!(),
            }
        });
        Ok(tonic::Response::new(ReceiverStream::new(rx)))
    }

    async fn prefill_cache(
        &self,
        _req: tonic::Request<proto::PrefillRequest>,
    ) -> Result<tonic::Response<proto::PrefillAck>, tonic::Status> {
        Ok(tonic::Response::new(proto::PrefillAck {}))
    }

    async fn update_persona(
        &self,
        _req: tonic::Request<proto::UpdatePersonaRequest>,
    ) -> Result<tonic::Response<proto::PersonaAck>, tonic::Status> {
        Ok(tonic::Response::new(proto::PersonaAck {}))
    }
}

struct PipelineHarness {
    event_store: Arc<EventStore>,
    db: KaguyaDb,
    control_tx: mpsc::Sender<ControlSignal>,
    p1_tx: mpsc::Sender<InputEvent>,
    p2_tx: mpsc::Sender<InputEvent>,
    p3_tx: mpsc::Sender<InputEvent>,
    metadata_rx: broadcast::Receiver<MetadataEvent>,
    talker: TalkerClient,
    converse_calls: Arc<AtomicUsize>,
    release_complete: Arc<Notify>,
    starts: Arc<StdMutex<Vec<proto::GenerationStart>>>,
    _talker_stop: CancellationToken,
    pipeline_handle: tokio::task::JoinHandle<()>,
}

impl PipelineHarness {
    async fn start(talker_mode: Option<StubMode>) -> Self {
        let db = KaguyaDb::open_in_memory().unwrap();
        let scope = test_scope();
        let event_store = Arc::new(EventStore::new(
            db.clone(),
            scope.session_id().to_string(),
            10,
        ));
        let mut lifecycle = LifecycleSupervisor::new();
        let talker_conn = lifecycle.register_connection("talker");
        let reasoner_conn = lifecycle.register_connection("reasoner");
        reasoner_conn.set_readiness(Readiness::Stopped);

        let converse_calls = Arc::new(AtomicUsize::new(0));
        let release_complete = Arc::new(Notify::new());
        let starts = Arc::new(StdMutex::new(Vec::new()));
        let talker_stop = CancellationToken::new();
        let talker_endpoint = if let Some(mode) = talker_mode {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = TestTalkerServer {
                mode,
                converse_calls: Arc::clone(&converse_calls),
                barge_in_seen: Arc::new(Notify::new()),
                release_complete: Arc::clone(&release_complete),
                starts: Arc::clone(&starts),
            };
            let stop = talker_stop.clone();
            tokio::spawn(async move {
                tonic::transport::Server::builder()
                    .add_service(TalkerServiceServer::new(server))
                    .serve_with_incoming_shutdown(
                        TcpListenerStream::new(listener),
                        stop.cancelled(),
                    )
                    .await
                    .unwrap();
            });
            format!("http://{addr}")
        } else {
            "http://127.0.0.1:1".into()
        };

        let talker = TalkerClient::with_reconnect_policy(
            talker_endpoint,
            lifecycle.spawner(),
            talker_conn.clone(),
            fast_policy(),
            scope,
        );
        if talker_calls_enabled(&talker).await {
            talker
                .update_persona(proto::PersonaConfig::default())
                .await
                .unwrap();
            assert_eq!(talker.readiness(), Readiness::Ready);
        } else {
            talker.set_readiness(Readiness::Degraded);
        }

        let (control_tx, control_rx) = mpsc::channel(16);
        let (input_tx, input_rx) = input_stream::create(64);
        let (talker_output_tx, talker_output_rx) = mpsc::channel(64);
        let (metadata_tx, metadata_rx) = broadcast::channel(64);
        let telemetry = TelemetryClient::new("http://127.0.0.1:1", "gateway", scope);

        let rag_engine = RagEngine::with_db(&RagConfig::default(), db.clone()).unwrap();
        let rag: Arc<dyn RagCapability> = Arc::new(rag_engine);
        let tools = ToolRegistry::new(std::env::temp_dir(), lifecycle.spawner(), None);
        let reasoner = ReasonerManager::new(
            "http://127.0.0.1:1".into(),
            lifecycle.spawner(),
            reasoner_conn,
            scope,
        );
        let silence = SilenceTimers::new(30, 60, 90, input_tx.p4.clone(), lifecycle.spawner());
        let temp = std::env::temp_dir().join(format!("kaguya-persona-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&temp).unwrap();
        std::fs::write(temp.join("SOUL.md"), "soul").unwrap();
        std::fs::write(temp.join("IDENTITY.md"), "identity").unwrap();
        let persona = Persona::load(temp.join("SOUL.md"), temp.join("IDENTITY.md"))
            .await
            .unwrap();
        std::fs::remove_dir_all(&temp).unwrap();

        let shared_persona = Arc::new(RwLock::new(proto::PersonaConfig::default()));
        let output = OutputManager::new(metadata_tx);
        let session = SessionState::new(String::new());
        let p1_tx = input_tx.p1.clone();
        let p2_tx = input_tx.p2.clone();
        let p3_tx = input_tx.p3.clone();
        let p3_for_pipeline = p3_tx.clone();

        let es = Arc::clone(&event_store);
        let t = talker.clone();
        let pipeline_handle = tokio::spawn(async move {
            let components = PipelineComponents {
                talker: &t,
                event_store: &es,
                output: &output,
                tools: &tools,
                reasoner: &reasoner,
                rag: &rag,
                silence: &silence,
                persona: &persona,
                shared_persona: &shared_persona,
                talker_output_tx,
                p3_tx: p3_for_pipeline,
            };
            pipeline::run(
                &components,
                session,
                NarrationFilter::new(5),
                control_rx,
                input_rx,
                talker_output_rx,
                &mut lifecycle,
                &telemetry,
                false,
            )
            .await;
        });

        Self {
            event_store,
            db,
            control_tx,
            p1_tx,
            p2_tx,
            p3_tx,
            metadata_rx,
            talker,
            converse_calls,
            release_complete,
            starts,
            _talker_stop: talker_stop,
            pipeline_handle,
        }
    }

    async fn shutdown(self) {
        let _ = self.control_tx.send(ControlSignal::Shutdown).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), self.pipeline_handle).await;
    }
}

async fn talker_calls_enabled(talker: &TalkerClient) -> bool {
    talker.try_connect().await
}

#[tokio::test]
async fn restart_recovery_marks_in_flight_records_abandoned_on_disk() {
    let dir = std::env::temp_dir().join(format!("kaguya-r1c-restart-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let db_path = dir.join("kaguya.db");

    let (done_gen, active_gen, active_task) = {
        let db = KaguyaDb::open(&db_path).unwrap();
        let store = EventStore::new(db, "sess-1".into(), 10);
        let u1 = store
            .record_user_input("hello", UserInputChannel::Typed, None, None, None)
            .await
            .unwrap();
        let g1 = store.begin_generation(&[u1.id], &[]).await.unwrap();
        store
            .complete_generation(&GenerationCompletion {
                generation_id: g1.id.clone(),
                outcome: EventOutcome::Completed,
                content: Some("hi".into()),
                unspoken_text: None,
                interrupt_reason: None,
                emotions: vec![],
                retrieved_memory_ids: vec![],
            })
            .await
            .unwrap();

        let u2 = store
            .record_user_input("run task", UserInputChannel::Voice, None, None, None)
            .await
            .unwrap();
        let g2 = store.begin_generation(&[u2.id], &[]).await.unwrap();
        let t1 = store
            .record_task_started(&g1.id, "deep search")
            .await
            .unwrap();
        (g1.id, g2.id, t1.id)
    };

    let reopened = KaguyaDb::open(&db_path).unwrap();
    let store = EventStore::new(reopened.clone(), "sess-1".into(), 10);
    assert_eq!(store.abandon_in_flight_records().await.unwrap(), 2);

    let replay = store.transcript_replay(0).await.unwrap();
    assert_eq!(replay.entries.len(), 4);
    let conn = reopened.connection();
    let guard = conn.lock().await;
    for (id, expected) in [
        (&done_gen, EventOutcome::Completed.as_str()),
        (&active_gen, EventOutcome::Abandoned.as_str()),
        (&active_task, EventOutcome::Abandoned.as_str()),
    ] {
        let outcome: String = guard
            .query_row(
                "SELECT outcome FROM event_records WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outcome, expected);
    }
    drop(guard);
    drop(conn);
    drop(store);
    drop(reopened);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn startup_fails_closed_while_runtime_storage_errors_stay_degraded_without_p0_shutdown() {
    let dir = std::env::temp_dir().join(format!("kaguya-r1c-fail-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let corrupt_path = dir.join("corrupt.db");
    std::fs::write(&corrupt_path, b"not a valid sqlite database").unwrap();
    assert!(KaguyaDb::open(&corrupt_path).is_err());
    std::fs::remove_dir_all(&dir).unwrap();

    let mut harness = PipelineHarness::start(Some(StubMode::Normal {
        reply: "Clean reply.",
    }))
    .await;

    // 1. Derived RAG failure is non-fatal: generation still succeeds.
    {
        let conn = harness.db.connection();
        let guard = conn.lock().await;
        guard
            .execute_batch(
                "CREATE TRIGGER fail_rag BEFORE INSERT ON memories
                 BEGIN SELECT RAISE(ABORT, 'derived rag unavailable'); END;",
            )
            .unwrap();
    }
    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "My name is Sebastian please remember this".into(),
            client_msg_id: Some("rag-fail-ok".into()),
        })
        .await
        .unwrap();

    let mut saw_complete = false;
    for _ in 0..10 {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, MetadataEvent::ResponseComplete { .. }) {
            saw_complete = true;
            break;
        }
    }
    assert!(saw_complete);

    // 2. Authoritative `event_records` write failure rejects the event with zero
    //    WS echo, zero Converse dispatch, and NO P0 shutdown.
    let calls_before = harness.converse_calls.load(Ordering::SeqCst);
    {
        let conn = harness.db.connection();
        let guard = conn.lock().await;
        guard
            .execute_batch(
                "DROP TRIGGER fail_rag;
                 CREATE TRIGGER fail_er BEFORE INSERT ON event_records
                 BEGIN SELECT RAISE(ABORT, 'authoritative write error'); END;",
            )
            .unwrap();
    }
    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "should be rejected cleanly".into(),
            client_msg_id: Some("degraded-reject".into()),
        })
        .await
        .unwrap();

    assert!(
        tokio::time::timeout(Duration::from_millis(250), harness.metadata_rx.recv())
            .await
            .is_err(),
        "failed event_records write must not fabricate a WS user_input echo"
    );
    assert_eq!(harness.converse_calls.load(Ordering::SeqCst), calls_before);
    assert!(
        !harness.pipeline_handle.is_finished(),
        "Gateway must remain up in degraded state"
    );

    // 3. Recovery proves the event loop remained live without restarting.
    {
        let conn = harness.db.connection();
        let guard = conn.lock().await;
        guard.execute_batch("DROP TRIGGER fail_er;").unwrap();
    }
    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "recovered after error".into(),
            client_msg_id: Some("post-degraded".into()),
        })
        .await
        .unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ev,
        MetadataEvent::UserInput { ref text, .. } if text == "recovered after error"
    ));

    harness.shutdown().await;
}

#[tokio::test]
async fn unavailable_talker_persists_and_echoes_both_voice_and_typed_user_inputs() {
    let mut harness = PipelineHarness::start(None).await;

    harness
        .p1_tx
        .send(InputEvent::FinalTranscript {
            text: "spoken offline".into(),
            confidence: 0.91,
            source_timestamp_ms: Some(42_000),
        })
        .await
        .unwrap();
    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "typed offline".into(),
            client_msg_id: Some("offline-typed-1".into()),
        })
        .await
        .unwrap();

    let mut echoed = Vec::new();
    for _ in 0..2 {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let MetadataEvent::UserInput {
            seq,
            input_id,
            text,
            channel,
            ..
        } = ev
        else {
            panic!("expected user_input event, got {ev:?}");
        };
        echoed.push((seq, input_id, text, channel));
    }
    assert_eq!(echoed[0].2, "spoken offline");
    assert_eq!(echoed[0].3, UserInputChannel::Voice);
    assert_eq!(echoed[1].2, "typed offline");
    assert_eq!(echoed[1].3, UserInputChannel::Typed);

    let replay = harness.event_store.transcript_replay(0).await.unwrap();
    assert_eq!(replay.entries.len(), 2);

    harness.shutdown().await;
}

#[tokio::test]
async fn duplicate_client_msg_id_echoes_existing_row_without_dispatching_second_generation() {
    let mut harness = PipelineHarness::start(Some(StubMode::Normal {
        reply: "One reply.",
    }))
    .await;

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "deploy once".into(),
            client_msg_id: Some("cmid-dedup-1".into()),
        })
        .await
        .unwrap();

    let first_echo = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let MetadataEvent::UserInput {
        seq: first_seq,
        input_id: first_input_id,
        ..
    } = first_echo
    else {
        panic!("expected user_input event, got {first_echo:?}");
    };

    // Wait for first generation to finish before sending retry.
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, MetadataEvent::ResponseComplete { .. }) {
            break;
        }
    }

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "deploy once".into(),
            client_msg_id: Some("cmid-dedup-1".into()),
        })
        .await
        .unwrap();

    let second_echo = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let MetadataEvent::UserInput {
        seq: second_seq,
        input_id: second_input_id,
        channel: second_channel,
        is_duplicate_echo,
        ..
    } = second_echo
    else {
        panic!("expected user_input event, got {second_echo:?}");
    };
    assert_eq!(second_input_id, first_input_id);
    assert_eq!(second_seq, first_seq);
    assert_eq!(second_channel, UserInputChannel::Typed);
    assert!(is_duplicate_echo);

    assert!(
        tokio::time::timeout(Duration::from_millis(200), harness.metadata_rx.recv())
            .await
            .is_err(),
        "duplicate client_msg_id must not trigger a second generation"
    );
    assert_eq!(harness.converse_calls.load(Ordering::SeqCst), 1);

    let replay = harness.event_store.transcript_replay(0).await.unwrap();
    assert_eq!(replay.entries.len(), 2);

    harness.shutdown().await;
}

#[tokio::test]
async fn barge_in_interrupted_output_persists_unspoken_text_projects_prompt_and_skips_rag() {
    let mut harness = PipelineHarness::start(Some(StubMode::InterruptOnBargeIn {
        spoken: "Spoken part.",
        unspoken: "Unspoken tail.",
    }))
    .await;

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "My name is Sebastian tell me a long story".into(),
            client_msg_id: Some("barge-test".into()),
        })
        .await
        .unwrap();

    // Wait until sentence arrives so Converse is live before VAD barge-in.
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, MetadataEvent::Sentence { .. }) {
            break;
        }
    }

    harness
        .p2_tx
        .send(InputEvent::VadSpeechStart)
        .await
        .unwrap();
    let (gen_id, complete_outcome) = loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let MetadataEvent::ResponseComplete {
            generation_id,
            outcome,
            ..
        } = ev
        {
            break (generation_id, outcome);
        }
    };
    assert_eq!(complete_outcome, EventOutcome::Interrupted);

    let conn = harness.db.connection();
    let guard = conn.lock().await;
    let (content, outcome, payload_json): (Option<String>, String, String) = guard
        .query_row(
            "SELECT content, outcome, payload_json FROM event_records WHERE id = ?1",
            rusqlite::params![gen_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(content.as_deref(), Some("Spoken part."));
    assert_eq!(outcome, EventOutcome::Interrupted.as_str());
    let payload: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(payload["unspoken_text"], "Unspoken tail.");
    assert_eq!(payload["interrupt_reason"], "vad_barge_in");
    assert!(payload.get("dispatch_kind").is_none());

    let memory_count: i64 = guard
        .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        memory_count, 0,
        "interrupted generations must skip RAG persistence"
    );
    drop(guard);
    drop(conn);

    let prompt = harness.event_store.recent_for_prompt(None).await.unwrap();
    assert_eq!(prompt.len(), 2);
    assert_eq!(prompt[1].content, "Spoken part. [interrupted]");

    harness.shutdown().await;
}

#[tokio::test]
async fn trigger_attribution_memory_sources_soft_delete_and_compaction_invariants() {
    let mut harness = PipelineHarness::start(Some(StubMode::Normal {
        reply: "Noted your Rust preference.",
    }))
    .await;

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "I prefer Rust for reliable systems engineering".into(),
            client_msg_id: Some("pref-1".into()),
        })
        .await
        .unwrap();

    let mut input_id = None;
    let gen_id;
    let gen_seq;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match ev {
            MetadataEvent::UserInput { input_id: id, .. } => {
                input_id = Some(id);
            }
            MetadataEvent::ResponseComplete {
                seq, generation_id, ..
            } => {
                gen_id = generation_id;
                gen_seq = seq;
                break;
            }
            _ => {}
        }
    }
    let input_id = input_id.unwrap();

    // Trigger attribution + `memory_sources` link verification.
    let triggers = harness
        .event_store
        .triggers_for_generation(&gen_id)
        .await
        .unwrap();
    assert_eq!(triggers.len(), 1);
    assert_eq!(triggers[0].id, input_id);
    assert_eq!(triggers[0].kind, TriggerKind::UserInput);

    let conn = harness.db.connection();
    {
        let guard = conn.lock().await;
        let links: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM memory_sources WHERE record_id IN (?1, ?2)",
                rusqlite::params![input_id, gen_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            links >= 2,
            "expected extracted memory linked to both input and generation"
        );
    }

    // Add a second input + compaction summary + soft delete propagation checks.
    let cmp = harness
        .event_store
        .record_compaction_summary(gen_seq, "User prefers Rust.")
        .await
        .unwrap();
    let u2 = harness
        .event_store
        .record_user_input("next question", UserInputChannel::Typed, None, None, None)
        .await
        .unwrap();
    let prompt = harness.event_store.recent_for_prompt(None).await.unwrap();
    assert_eq!(prompt.len(), 2);
    assert_eq!(prompt[0].role, proto::Role::System as i32);
    assert_eq!(prompt[0].content, "User prefers Rust.");
    assert_eq!(prompt[1].content, "next question");
    assert_eq!(u2.channel, UserInputChannel::Typed);

    // Partial soft delete leaves derived memory intact; deleting all sources cascades deletion.
    assert_eq!(
        harness
            .event_store
            .soft_delete_record(&input_id)
            .await
            .unwrap(),
        0
    );
    assert!(
        harness
            .event_store
            .soft_delete_record(&gen_id)
            .await
            .unwrap()
            >= 1
    );
    assert_eq!(
        harness
            .event_store
            .soft_delete_record(&cmp.id)
            .await
            .unwrap(),
        0
    );
    {
        let guard = conn.lock().await;
        let remaining_memories: i64 = guard
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
            .unwrap();
        let remaining_sources: i64 = guard
            .query_row("SELECT COUNT(*) FROM memory_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_memories, 0);
        assert_eq!(remaining_sources, 0);
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn complete_generation_write_failure_does_not_fabricate_ws_complete_or_persist_rag() {
    let mut harness = PipelineHarness::start(Some(StubMode::HoldOpen {
        reply: "I noted that you prefer Rust.",
    }))
    .await;

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "I prefer Rust for systems work".into(),
            client_msg_id: Some("complete-fail-1".into()),
        })
        .await
        .unwrap();

    let gen1_id = loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let MetadataEvent::Sentence { generation_id, .. } = ev {
            break generation_id;
        }
    };

    {
        let conn = harness.db.connection();
        let guard = conn.lock().await;
        guard
            .execute_batch(
                "CREATE TRIGGER fail_gen_complete BEFORE UPDATE ON event_records
                 WHEN OLD.kind = 'generation'
                 BEGIN SELECT RAISE(ABORT, 'simulated complete_generation failure'); END;",
            )
            .unwrap();
    }

    harness.release_complete.notify_one();

    let fabricated = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            let ev = harness.metadata_rx.recv().await.unwrap();
            if matches!(ev, MetadataEvent::ResponseComplete { .. }) {
                return ev;
            }
        }
    })
    .await;
    assert!(
        fabricated.is_err(),
        "failed complete_generation must not fabricate WS response_complete"
    );

    {
        let conn = harness.db.connection();
        let guard = conn.lock().await;
        let (outcome, content): (Option<String>, Option<String>) = guard
            .query_row(
                "SELECT outcome, content FROM event_records WHERE id = ?1",
                rusqlite::params![gen1_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(outcome.is_none());
        assert!(content.is_none());
        let mem_count: i64 = guard
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mem_count, 0);
        guard
            .execute_batch("DROP TRIGGER fail_gen_complete;")
            .unwrap();
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn p3_begin_generation_write_failure_leaves_active_generation_untouched() {
    let mut harness = PipelineHarness::start(Some(StubMode::HoldOpen {
        reply: "Still streaming generation one.",
    }))
    .await;

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "start active gen".into(),
            client_msg_id: Some("p3-fail-begin-1".into()),
        })
        .await
        .unwrap();

    let gen1_id = loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let MetadataEvent::Sentence { generation_id, .. } = ev {
            break generation_id;
        }
    };

    let (req, _) = harness
        .event_store
        .record_tool_request(&gen1_id, "read_file", r#"{"path":"a.txt"}"#, None)
        .await
        .unwrap();
    {
        let conn = harness.db.connection();
        let guard = conn.lock().await;
        guard
            .execute_batch(
                "CREATE TRIGGER fail_p3_begin BEFORE INSERT ON event_records
                 WHEN NEW.kind = 'generation'
                 BEGIN SELECT RAISE(ABORT, 'simulated begin_generation failure'); END;",
            )
            .unwrap();
    }

    harness
        .p3_tx
        .send(InputEvent::ToolResult {
            request_id: req.id,
            tool_name: "read_file".into(),
            content: "hello".into(),
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let conn = harness.db.connection();
        let guard = conn.lock().await;
        guard.execute_batch("DROP TRIGGER fail_p3_begin;").unwrap();
    }
    harness.release_complete.notify_one();

    let (complete_outcome, content) = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let ev = harness.metadata_rx.recv().await.unwrap();
            if let MetadataEvent::ResponseComplete {
                generation_id,
                outcome,
                content,
                ..
            } = ev
            {
                if generation_id == gen1_id {
                    return (outcome, content);
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(complete_outcome, EventOutcome::Completed);
    assert_eq!(content.as_deref(), Some("Still streaming generation one."));

    let conn = harness.db.connection();
    let outcome: Option<String> = {
        let guard = conn.lock().await;
        guard
            .query_row(
                "SELECT outcome FROM event_records WHERE id = ?1",
                rusqlite::params![gen1_id],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(outcome.as_deref(), Some(EventOutcome::Completed.as_str()));

    harness.shutdown().await;
}

#[tokio::test]
async fn preempting_active_generation_includes_interrupted_spoken_text_in_next_prompt() {
    let mut harness = PipelineHarness::start(Some(StubMode::HoldOpen {
        reply: "Kyoto was the imperial capital for a millennium.",
    }))
    .await;

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "Tell me about Kyoto".into(),
            client_msg_id: Some("preempt-1".into()),
        })
        .await
        .unwrap();

    let gen1_id = loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let MetadataEvent::Sentence { generation_id, .. } = ev {
            break generation_id;
        }
    };

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "Tell me about Tokyo instead".into(),
            client_msg_id: Some("preempt-2".into()),
        })
        .await
        .unwrap();

    loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(
            ev,
            MetadataEvent::ResponseComplete { ref generation_id, .. } if generation_id != &gen1_id
        ) {
            break;
        }
    }

    let starts = harness.starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 2);
    let gen2_history = &starts[1].prompt_context.as_ref().unwrap().history;
    assert!(gen2_history.iter().any(|m| {
        m.role == proto::Role::Assistant as i32
            && m.content == "Kyoto was the imperial capital for a millennium. [interrupted]"
    }));

    harness.shutdown().await;
}

#[cfg(feature = "dev-console")]
mod ws_replay {
    use super::*;
    use kaguya_gateway::clients::audio_sink::ListenerAudioSink;
    use kaguya_gateway::services::endpoint::{self, EndpointState, RuntimeStatusState};
    use kaguya_gateway::storage::events::TriggerRef;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

    struct RawWsClient {
        reader: BufReader<OwnedReadHalf>,
        _writer: OwnedWriteHalf,
    }

    impl RawWsClient {
        async fn connect(addr: std::net::SocketAddr, path_and_query: &str) -> Self {
            let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (read_half, mut writer) = stream.into_split();
            let req = format!(
                "GET {path_and_query} HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            );
            writer.write_all(req.as_bytes()).await.unwrap();
            let mut reader = BufReader::new(read_half);
            let mut status = String::new();
            reader.read_line(&mut status).await.unwrap();
            assert!(
                status.starts_with("HTTP/1.1 101"),
                "unexpected WS handshake: {status}"
            );
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            Self {
                reader,
                _writer: writer,
            }
        }

        async fn next_json(&mut self) -> serde_json::Value {
            loop {
                let mut head = [0u8; 2];
                self.reader.read_exact(&mut head).await.unwrap();
                let opcode = head[0] & 0x0F;
                let masked = (head[1] & 0x80) != 0;
                assert!(!masked, "server frames must be unmasked");
                let len_code = (head[1] & 0x7F) as usize;
                let len = match len_code {
                    126 => {
                        let mut buf = [0u8; 2];
                        self.reader.read_exact(&mut buf).await.unwrap();
                        u16::from_be_bytes(buf) as usize
                    }
                    127 => {
                        let mut buf = [0u8; 8];
                        self.reader.read_exact(&mut buf).await.unwrap();
                        u64::from_be_bytes(buf) as usize
                    }
                    n => n,
                };
                let mut payload = vec![0u8; len];
                self.reader.read_exact(&mut payload).await.unwrap();
                if opcode == 0x1 {
                    return serde_json::from_slice(&payload).unwrap();
                }
                assert_ne!(opcode, 0x8, "unexpected WS close before expected frame");
            }
        }
    }

    #[tokio::test]
    async fn ws_reconnect_replay_and_live_dedup_over_real_router() {
        let db = KaguyaDb::open_in_memory().unwrap();
        let scope = test_scope();
        let event_store = Arc::new(EventStore::new(db, scope.session_id().to_string(), 10));
        let u1 = event_store
            .record_user_input("hello", UserInputChannel::Typed, None, None, Some("c-1"))
            .await
            .unwrap();
        let g1 = event_store
            .begin_generation(&[u1.id.clone()], &[])
            .await
            .unwrap();
        event_store
            .complete_generation(&GenerationCompletion {
                generation_id: g1.id.clone(),
                outcome: EventOutcome::Completed,
                content: Some("hi!".into()),
                unspoken_text: None,
                interrupt_reason: None,
                emotions: vec![],
                retrieved_memory_ids: vec![],
            })
            .await
            .unwrap();
        let g2 = event_store
            .begin_generation(&[u1.id.clone()], &[])
            .await
            .unwrap();

        let (control_tx, _) = mpsc::channel(4);
        let (p1_tx, _) = mpsc::channel(4);
        let (metadata_tx, _) = broadcast::channel(32);
        let output = OutputManager::new(metadata_tx.clone());
        let lifecycle = LifecycleSupervisor::new();
        let state = Arc::new(EndpointState {
            control_tx,
            p1_tx,
            metadata_tx: metadata_tx.clone(),
            active_client: std::sync::Mutex::new(None),
            listener_audio: ListenerAudioSink::new(),
            event_store: Arc::clone(&event_store),
            runtime_status: RuntimeStatusState { lifecycle, scope },
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, endpoint::router(state))
                .await
                .unwrap();
        });

        let mut ws1 = RawWsClient::connect(addr, "/ws").await;
        let init1 = ws1.next_json().await;
        assert_eq!(init1["event_type"], "session_init");
        let replay1 = ws1.next_json().await;
        assert_eq!(replay1["event_type"], "transcript_replay");
        assert_eq!(replay1["data"]["up_to_seq"], g2.seq);
        assert_eq!(replay1["data"]["entries"].as_array().unwrap().len(), 3);

        // Emitting stale `seq <= up_to_seq` live events is suppressed, except explicit duplicate echoes;
        // live outputs for the still in-flight `g2` are delivered.
        output.send_user_input(u1.seq, &u1.id, "hello", UserInputChannel::Typed);
        output.send_response_started(
            g2.seq,
            &g2.id,
            &[TriggerRef {
                id: u1.id.clone(),
                kind: TriggerKind::UserInput,
            }],
        );
        output.send_sentence(&g1.id, "stale completed gen sentence");
        output.send_sentence(&g2.id, "live in-flight sentence");
        let completed_g2_seq = event_store
            .complete_generation(&GenerationCompletion {
                generation_id: g2.id.clone(),
                outcome: EventOutcome::Completed,
                content: Some("live in-flight sentence".into()),
                unspoken_text: None,
                interrupt_reason: None,
                emotions: vec![],
                retrieved_memory_ids: vec![],
            })
            .await
            .unwrap()
            .unwrap();
        output.send_response_complete(
            completed_g2_seq,
            &g2.id,
            EventOutcome::Completed,
            Some("live in-flight sentence"),
            &[],
        );
        output.send_user_input_echo(u1.seq, &u1.id, "hello", UserInputChannel::Typed);

        let f1 = ws1.next_json().await;
        assert_eq!(f1["event_type"], "sentence");
        assert_eq!(f1["data"]["generation_id"], g2.id);
        let f2 = ws1.next_json().await;
        assert_eq!(f2["event_type"], "response_complete");
        assert_eq!(f2["data"]["seq"], completed_g2_seq);
        assert_eq!(f2["data"]["content"], "live in-flight sentence");
        let f3 = ws1.next_json().await;
        assert_eq!(f3["event_type"], "user_input");
        assert_eq!(f3["data"]["input_id"], u1.id);

        // Incremental cursor reconnect receives only entries after `since_seq`.
        let mut ws2 = RawWsClient::connect(addr, &format!("/ws?since_seq={}", g1.seq)).await;
        assert_eq!(ws2.next_json().await["event_type"], "session_init");
        let replay2 = ws2.next_json().await;
        assert_eq!(replay2["event_type"], "transcript_replay");
        let entries2 = replay2["data"]["entries"].as_array().unwrap();
        assert_eq!(entries2.len(), 1);
        assert_eq!(entries2[0]["generation_id"], g2.id);
        assert_eq!(entries2[0]["outcome"], EventOutcome::Completed.as_str());

        let mut ws3 =
            RawWsClient::connect(addr, &format!("/ws?since_seq={completed_g2_seq}")).await;
        assert_eq!(ws3.next_json().await["event_type"], "session_init");
        let replay3 = ws3.next_json().await;
        assert!(replay3["data"]["entries"].as_array().unwrap().is_empty());

        server_task.abort();
    }

    #[tokio::test]
    async fn ws_since_seq_live_replay_race_delivers_completion_for_excluded_generation() {
        let db = KaguyaDb::open_in_memory().unwrap();
        let scope = test_scope();
        let event_store = Arc::new(EventStore::new(
            db.clone(),
            scope.session_id().to_string(),
            10,
        ));
        let u1 = event_store
            .record_user_input(
                "question",
                UserInputChannel::Typed,
                None,
                None,
                Some("c-race"),
            )
            .await
            .unwrap();
        let g1 = event_store
            .begin_generation(&[u1.id.clone()], &[])
            .await
            .unwrap();

        let (control_tx, _) = mpsc::channel(4);
        let (p1_tx, _) = mpsc::channel(4);
        let (metadata_tx, _) = broadcast::channel(32);
        let output = OutputManager::new(metadata_tx.clone());
        let lifecycle = LifecycleSupervisor::new();
        let state = Arc::new(EndpointState {
            control_tx,
            p1_tx,
            metadata_tx,
            active_client: std::sync::Mutex::new(None),
            listener_audio: ListenerAudioSink::new(),
            event_store: Arc::clone(&event_store),
            runtime_status: RuntimeStatusState { lifecycle, scope },
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, endpoint::router(state))
                .await
                .unwrap();
        });

        let conn = db.connection();
        let guard = conn.lock().await;
        let mut ws = RawWsClient::connect(addr, &format!("/ws?since_seq={}", g1.seq)).await;
        assert_eq!(ws.next_json().await["event_type"], "session_init");
        tokio::time::sleep(Duration::from_millis(50)).await;

        guard
            .execute(
                "UPDATE event_records SET content = 'Final answer.', outcome = 'completed', completed_at_ms = 2000 WHERE id = ?1",
                rusqlite::params![g1.id],
            )
            .unwrap();
        output.send_sentence(&g1.id, "Final answer.");
        output.send_response_complete(
            g1.seq,
            &g1.id,
            EventOutcome::Completed,
            Some("Final answer."),
            &[],
        );
        drop(guard);

        let replay = ws.next_json().await;
        assert_eq!(replay["event_type"], "transcript_replay");
        assert!(replay["data"]["entries"].as_array().unwrap().is_empty());

        let f1 = tokio::time::timeout(Duration::from_secs(2), ws.next_json())
            .await
            .unwrap();
        assert_eq!(f1["event_type"], "sentence");
        assert_eq!(f1["data"]["generation_id"], g1.id);
        let f2 = tokio::time::timeout(Duration::from_secs(2), ws.next_json())
            .await
            .unwrap();
        assert_eq!(f2["event_type"], "response_complete");
        assert_eq!(f2["data"]["generation_id"], g1.id);

        server_task.abort();
    }

    #[tokio::test]
    async fn ws_connect_mid_generation_receives_full_content_and_emotions_on_complete() {
        let db = KaguyaDb::open_in_memory().unwrap();
        let scope = test_scope();
        let event_store = Arc::new(EventStore::new(
            db.clone(),
            scope.session_id().to_string(),
            10,
        ));
        let u1 = event_store
            .record_user_input("hi", UserInputChannel::Typed, None, None, Some("c-mid"))
            .await
            .unwrap();
        let g1 = event_store
            .begin_generation(&[u1.id.clone()], &[])
            .await
            .unwrap();

        let (control_tx, _) = mpsc::channel(4);
        let (p1_tx, _) = mpsc::channel(4);
        let (metadata_tx, _) = broadcast::channel(32);
        let output = OutputManager::new(metadata_tx.clone());
        let lifecycle = LifecycleSupervisor::new();
        let state = Arc::new(EndpointState {
            control_tx,
            p1_tx,
            metadata_tx,
            active_client: std::sync::Mutex::new(None),
            listener_audio: ListenerAudioSink::new(),
            event_store: Arc::clone(&event_store),
            runtime_status: RuntimeStatusState { lifecycle, scope },
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, endpoint::router(state))
                .await
                .unwrap();
        });

        // Sentence 1 and emotion happened before this WS client subscribed.
        output.send_sentence(&g1.id, "First sentence before connect.");
        output.send_emotion(&g1.id, "joy");

        let mut ws = RawWsClient::connect(addr, "/ws").await;
        assert_eq!(ws.next_json().await["event_type"], "session_init");
        let replay = ws.next_json().await;
        assert_eq!(replay["event_type"], "transcript_replay");

        let full = "First sentence before connect. Second sentence after connect.";
        let emotions = vec!["joy".to_string()];
        let seq = event_store
            .complete_generation(&GenerationCompletion {
                generation_id: g1.id.clone(),
                outcome: EventOutcome::Completed,
                content: Some(full.into()),
                unspoken_text: None,
                interrupt_reason: None,
                emotions: emotions.clone(),
                retrieved_memory_ids: vec![],
            })
            .await
            .unwrap()
            .unwrap();
        output.send_sentence(&g1.id, "Second sentence after connect.");
        output.send_response_complete(seq, &g1.id, EventOutcome::Completed, Some(full), &emotions);

        let f1 = ws.next_json().await;
        assert_eq!(f1["event_type"], "sentence");
        let f2 = ws.next_json().await;
        assert_eq!(f2["event_type"], "response_complete");
        assert_eq!(f2["data"]["content"], full);
        assert_eq!(f2["data"]["emotions"], serde_json::json!(["joy"]));

        server_task.abort();
    }
}

#[tokio::test]
async fn stop_blocks_late_tool_and_reasoner_results_from_restarting_talker() {
    let harness = PipelineHarness::start(Some(StubMode::Normal { reply: "reply" })).await;
    let u = harness
        .event_store
        .record_user_input("do work", UserInputChannel::Typed, None, None, None)
        .await
        .unwrap();
    let g = harness
        .event_store
        .begin_generation(&[u.id], &[])
        .await
        .unwrap();
    let (req, _) = harness
        .event_store
        .record_tool_request(&g.id, "read_file", "{}", None)
        .await
        .unwrap();
    let task = harness
        .event_store
        .record_task_started(&g.id, "deep task")
        .await
        .unwrap();

    harness.control_tx.send(ControlSignal::Stop).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    harness
        .p3_tx
        .send(InputEvent::ToolResult {
            request_id: req.id,
            tool_name: "read_file".into(),
            content: "{}".into(),
        })
        .await
        .unwrap();
    harness
        .p3_tx
        .send(InputEvent::ReasonerCompleted {
            task_id: task.id,
            summary: "late summary".into(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;

    assert_eq!(
        harness.converse_calls.load(Ordering::SeqCst),
        0,
        "late P3 results after P0 STOP must not restart Talker"
    );
    let conn = harness.db.connection();
    let guard = conn.lock().await;
    let child_rows: i64 = guard
        .query_row(
            "SELECT COUNT(*) FROM event_records WHERE kind IN ('tool_result', 'reasoner_result')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(child_rows, 0);
    drop(guard);
    drop(conn);

    harness.shutdown().await;
}

#[tokio::test]
async fn talker_stream_failures_finalize_generation_as_failed_and_emit_ws_outcome() {
    for mode in [
        StubMode::DropCleanMidStream {
            partial: "Partial before EOF.",
        },
        StubMode::ErrorMidStream {
            partial: "Partial before crash.",
        },
        StubMode::RejectConverse,
    ] {
        let mut harness = PipelineHarness::start(Some(mode.clone())).await;
        harness
            .p1_tx
            .send(InputEvent::TextCommand {
                text: "hello".into(),
                client_msg_id: None,
            })
            .await
            .unwrap();

        let (gen_id, outcome) = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let ev = harness.metadata_rx.recv().await.unwrap();
                if let MetadataEvent::ResponseComplete {
                    generation_id,
                    outcome,
                    ..
                } = ev
                {
                    return (generation_id, outcome);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(outcome, EventOutcome::Failed);
        assert_eq!(harness.talker.readiness(), Readiness::Degraded);

        let db_outcome: Option<String> = {
            let conn = harness.db.connection();
            let guard = conn.lock().await;
            guard
                .query_row(
                    "SELECT outcome FROM event_records WHERE id = ?1",
                    rusqlite::params![gen_id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(db_outcome.as_deref(), Some(EventOutcome::Failed.as_str()));

        // Option 1A: failed generations are excluded from future LLM prompt history.
        let prompt = harness.event_store.recent_for_prompt(None).await.unwrap();
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0].content, "hello");

        harness.shutdown().await;
    }
}

#[tokio::test]
async fn p3_tool_result_when_talker_not_ready_preserves_active_generation_until_completion() {
    let mut harness = PipelineHarness::start(Some(StubMode::HoldOpen {
        reply: "Still speaking cleanly.",
    }))
    .await;
    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "start".into(),
            client_msg_id: None,
        })
        .await
        .unwrap();

    let gen1_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let ev = harness.metadata_rx.recv().await.unwrap();
            if let MetadataEvent::Sentence { generation_id, .. } = ev {
                return generation_id;
            }
        }
    })
    .await
    .unwrap();

    let (req, _) = harness
        .event_store
        .record_tool_request(&gen1_id, "read_file", "{}", None)
        .await
        .unwrap();

    // Talker readiness flips Degraded while gen1 is still streaming, then P3 ToolResult arrives.
    harness.talker.set_readiness(Readiness::Degraded);
    harness
        .p3_tx
        .send(InputEvent::ToolResult {
            request_id: req.id,
            tool_name: "read_file".into(),
            content: "{}".into(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Releasing gen1 must still finalize cleanly in SQLite and emit WS response_complete.
    harness.release_complete.notify_one();
    let (completed_id, outcome) = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let ev = harness.metadata_rx.recv().await.unwrap();
            if let MetadataEvent::ResponseComplete {
                generation_id,
                outcome,
                ..
            } = ev
            {
                return (generation_id, outcome);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(completed_id, gen1_id);
    assert_eq!(outcome, EventOutcome::Completed);

    let db_outcome: Option<String> = {
        let conn = harness.db.connection();
        let guard = conn.lock().await;
        guard
            .query_row(
                "SELECT outcome FROM event_records WHERE id = ?1",
                rusqlite::params![gen1_id],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        db_outcome.as_deref(),
        Some(EventOutcome::Completed.as_str())
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn p0_stop_finalizes_active_generation_immediately_and_cancels_stream() {
    let mut harness = PipelineHarness::start(Some(StubMode::HoldOpen {
        reply: "First sentence before stop.",
    }))
    .await;

    harness
        .p1_tx
        .send(InputEvent::TextCommand {
            text: "My name is Sebastian tell me a long story".into(),
            client_msg_id: Some("stop-test".into()),
        })
        .await
        .unwrap();

    // Wait until sentence and emotion arrive while Converse remains held open.
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), harness.metadata_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, MetadataEvent::Emotion { .. }) {
            break;
        }
    }

    harness.control_tx.send(ControlSignal::Stop).await.unwrap();
    let (gen_id, complete_outcome, complete_content, complete_emotions) =
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let ev = harness.metadata_rx.recv().await.unwrap();
                if let MetadataEvent::ResponseComplete {
                    generation_id,
                    outcome,
                    content,
                    emotions,
                    ..
                } = ev
                {
                    return (generation_id, outcome, content, emotions);
                }
            }
        })
        .await
        .unwrap();

    assert_eq!(complete_outcome, EventOutcome::Interrupted);
    assert_eq!(
        complete_content.as_deref(),
        Some("First sentence before stop.")
    );
    assert_eq!(complete_emotions, vec!["joy".to_string()]);
    assert_eq!(harness.talker.readiness(), Readiness::Ready);

    // Releasing the stub stream after cancellation must not emit a second completion.
    harness.release_complete.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_millis(80), harness.metadata_rx.recv())
            .await
            .is_err(),
        "no further metadata events should arrive for a P0-stopped generation"
    );

    let conn = harness.db.connection();
    let guard = conn.lock().await;
    let (content, outcome, payload_json): (Option<String>, String, String) = guard
        .query_row(
            "SELECT content, outcome, payload_json FROM event_records WHERE id = ?1",
            rusqlite::params![gen_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(content.as_deref(), Some("First sentence before stop."));
    assert_eq!(outcome, EventOutcome::Interrupted.as_str());
    let payload: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(payload["interrupt_reason"], "stop");
    assert!(payload.get("unspoken_text").is_none());

    let memory_count: i64 = guard
        .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        memory_count, 0,
        "P0-stopped generations must skip RAG persistence"
    );
    drop(guard);
    drop(conn);

    let prompt = harness.event_store.recent_for_prompt(None).await.unwrap();
    assert_eq!(prompt.len(), 2);
    assert_eq!(
        prompt[1].content,
        "First sentence before stop. [interrupted]"
    );

    harness.shutdown().await;
}
