//! Authoritative conversation, provenance, compaction, and replay persistence.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use kaguya_protocol::proto;

use super::{ids, KaguyaDb};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventOutcome {
    Completed,
    Interrupted,
    Failed,
    Abandoned,
}

impl EventOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
            Self::Abandoned => "abandoned",
        }
    }

    pub fn from_db_str(s: &str) -> Result<Self> {
        match s {
            "completed" => Ok(Self::Completed),
            "interrupted" => Ok(Self::Interrupted),
            "failed" => Ok(Self::Failed),
            "abandoned" => Ok(Self::Abandoned),
            other => anyhow::bail!("invalid event outcome in SQLite: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    UserInput,
    ToolResult,
    ReasonerStep,
    ReasonerResult,
    ReasonerFailure,
    SilenceTrigger,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserInput => "user_input",
            Self::ToolResult => "tool_result",
            Self::ReasonerStep => "reasoner_step",
            Self::ReasonerResult => "reasoner_result",
            Self::ReasonerFailure => "reasoner_failure",
            Self::SilenceTrigger => "silence_trigger",
        }
    }

    pub fn from_db_str(s: &str) -> Result<Self> {
        match s {
            "user_input" => Ok(Self::UserInput),
            "tool_result" => Ok(Self::ToolResult),
            "reasoner_step" => Ok(Self::ReasonerStep),
            "reasoner_result" => Ok(Self::ReasonerResult),
            "reasoner_failure" => Ok(Self::ReasonerFailure),
            "silence_trigger" => Ok(Self::SilenceTrigger),
            other => anyhow::bail!("invalid trigger kind in SQLite: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInputChannel {
    Voice,
    Typed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerRef {
    pub id: String,
    pub kind: TriggerKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerRecord {
    pub id: String,
    pub kind: TriggerKind,
    pub content: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserInputPayload {
    pub channel: UserInputChannel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_timestamp_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unspoken_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupt_reason: Option<String>,
    #[serde(default)]
    pub emotions: Vec<String>,
    #[serde(default)]
    pub retrieved_memory_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRequestPayload {
    pub tool_name: String,
    pub args_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultPayload {
    pub tool_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasonerFailurePayload {
    pub code: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SilenceTriggerPayload {
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub armed_by_generation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionSummaryPayload {
    pub through_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEvent {
    pub seq: u64,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedUserInput {
    pub seq: u64,
    pub id: String,
    pub content: String,
    pub channel: UserInputChannel,
    pub created_at_ms: i64,
    pub deduplicated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplayEntry {
    UserInput {
        seq: u64,
        input_id: String,
        text: String,
        channel: UserInputChannel,
        created_at_ms: i64,
    },
    Generation {
        seq: u64,
        generation_id: String,
        triggered_by: Vec<TriggerRef>,
        content: Option<String>,
        emotions: Vec<String>,
        outcome: Option<EventOutcome>,
        created_at_ms: i64,
        completed_at_ms: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptReplay {
    pub up_to_seq: u64,
    pub entries: Vec<ReplayEntry>,
    pub terminal_generation_ids: HashSet<String>,
}

/// Parameters to finalize an in-flight `generation` record in `event_records`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationCompletion {
    pub generation_id: String,
    pub outcome: EventOutcome,
    pub content: Option<String>,
    pub unspoken_text: Option<String>,
    pub interrupt_reason: Option<String>,
    pub emotions: Vec<String>,
    pub retrieved_memory_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizedGeneration {
    pub seq: u64,
    pub generation_id: String,
    pub content: Option<String>,
    pub emotions: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BegunGeneration {
    pub generation: RecordedEvent,
    pub history: Vec<proto::ChatMessage>,
    pub preempted: Option<FinalizedGeneration>,
}

/// Persistent session-scoped store over `kaguya.db`.
#[derive(Clone)]
pub struct EventStore {
    db: KaguyaDb,
    session_id: String,
    max_recent_messages: usize,
}

impl EventStore {
    pub fn new(db: KaguyaDb, session_id: String, max_recent_messages: usize) -> Self {
        Self {
            db,
            session_id,
            max_recent_messages,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn max_recent_messages(&self) -> usize {
        self.max_recent_messages
    }

    /// Mark any leftover in-flight records (`outcome IS NULL`) as `'abandoned'`
    /// at Gateway startup.
    pub async fn abandon_in_flight_records(&self) -> Result<usize> {
        let now = now_ms();
        let conn = self.db.connection();
        let guard = conn.lock().await;
        let updated = guard.execute(
            "UPDATE event_records
             SET outcome = ?1, completed_at_ms = COALESCE(completed_at_ms, ?2)
             WHERE session_id = ?3 AND outcome IS NULL",
            params![EventOutcome::Abandoned.as_str(), now, self.session_id],
        )?;
        Ok(updated)
    }

    /// Persist a P1 user utterance or typed command immediately. When
    /// `client_msg_id` matches an existing record for this session, returns that
    /// original record with `deduplicated = true` and writes nothing new.
    pub async fn record_user_input(
        &self,
        text: &str,
        channel: UserInputChannel,
        confidence: Option<f32>,
        source_timestamp_ms: Option<i64>,
        client_msg_id: Option<&str>,
    ) -> Result<RecordedUserInput> {
        let normalized_client_id = client_msg_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let candidate_id = ids::user_input_id();
        let now = now_ms();
        let payload = serde_json::to_string(&UserInputPayload {
            channel,
            confidence,
            source_timestamp_ms,
        })?;

        let conn = self.db.connection();
        let mut guard = conn.lock().await;
        let tx = guard.transaction()?;
        let inserted = tx.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'user_input', NULL, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(session_id, client_msg_id)
             WHERE client_msg_id IS NOT NULL DO NOTHING",
            params![
                candidate_id,
                self.session_id,
                normalized_client_id,
                text,
                EventOutcome::Completed.as_str(),
                payload,
                now,
            ],
        )?;
        if inserted == 1 {
            let seq = tx.last_insert_rowid() as u64;
            tx.commit()?;
            return Ok(RecordedUserInput {
                seq,
                id: candidate_id,
                content: text.to_string(),
                channel,
                created_at_ms: now,
                deduplicated: false,
            });
        }

        let client_id = normalized_client_id
            .as_deref()
            .context("conflict occurred without non-null client_msg_id")?;
        let existing = tx.query_row(
            "SELECT seq, id, content, payload_json, created_at_ms
             FROM event_records
             WHERE session_id = ?1 AND client_msg_id = ?2",
            params![self.session_id, client_id],
            |row| {
                let seq_raw: i64 = row.get(0)?;
                let id: String = row.get(1)?;
                let content: Option<String> = row.get(2)?;
                let payload_json: String = row.get(3)?;
                let created_at_ms: i64 = row.get(4)?;
                Ok((seq_raw as u64, id, content, payload_json, created_at_ms))
            },
        )?;
        tx.commit()?;
        let parsed_channel = serde_json::from_str::<UserInputPayload>(&existing.3)
            .map(|payload| payload.channel)
            .unwrap_or(channel);
        Ok(RecordedUserInput {
            seq: existing.0,
            id: existing.1,
            content: existing.2.unwrap_or_default(),
            channel: parsed_channel,
            created_at_ms: existing.4,
            deduplicated: true,
        })
    }

    /// Persist a new in-flight `generation` (`outcome = NULL`) and its ordered triggers.
    pub async fn begin_generation(
        &self,
        trigger_ids: &[String],
        retrieved_memory_ids: &[String],
    ) -> Result<RecordedEvent> {
        anyhow::ensure!(
            !trigger_ids.is_empty(),
            "a generation requires at least one trigger record"
        );
        let conn = self.db.connection();
        let mut guard = conn.lock().await;
        let tx = guard.transaction()?;
        let rec = insert_generation_tx(&tx, &self.session_id, trigger_ids, retrieved_memory_ids)?;
        tx.commit()?;
        Ok(rec)
    }

    /// Atomically preempt any prior active generation (`outcome = 'interrupted'`),
    /// project the resulting prompt history window, and insert the new `generation`
    /// plus its triggers inside one SQLite transaction.
    pub async fn begin_generation_with_history(
        &self,
        trigger_ids: &[String],
        retrieved_memory_ids: &[String],
        before_seq: Option<u64>,
        preempt: Option<&GenerationCompletion>,
    ) -> Result<BegunGeneration> {
        anyhow::ensure!(
            !trigger_ids.is_empty(),
            "a generation requires at least one trigger record"
        );
        let conn = self.db.connection();
        let mut guard = conn.lock().await;
        let tx = guard.transaction()?;
        let preempted = match preempt {
            Some(prev) => {
                anyhow::ensure!(
                    prev.outcome == EventOutcome::Interrupted,
                    "preempted generation must have interrupted outcome"
                );
                finalize_generation_tx(&tx, &self.session_id, prev)?.map(|seq| {
                    FinalizedGeneration {
                        seq,
                        generation_id: prev.generation_id.clone(),
                        content: prev.content.clone(),
                        emotions: prev.emotions.clone(),
                    }
                })
            }
            None => None,
        };
        let history =
            query_recent_for_prompt(&tx, &self.session_id, self.max_recent_messages, before_seq)?;
        let generation =
            insert_generation_tx(&tx, &self.session_id, trigger_ids, retrieved_memory_ids)?;
        tx.commit()?;
        Ok(BegunGeneration {
            generation,
            history,
            preempted,
        })
    }

    /// Finalize an in-flight `generation` record. Returns its `seq` when updated.
    pub async fn complete_generation(
        &self,
        completion: &GenerationCompletion,
    ) -> Result<Option<u64>> {
        let conn = self.db.connection();
        let guard = conn.lock().await;
        finalize_generation_tx(&guard, &self.session_id, completion)
    }

    /// Record a Talker `ToolRequest` (`req_...`). If `rejected_error` is `Some`,
    /// marks the request `'failed'` and inserts an inline failed `ToolResult` (`res_...`)
    /// so continuation lookup does not dispatch.
    pub async fn record_tool_request(
        &self,
        generation_id: &str,
        tool_name: &str,
        args_json: &str,
        rejected_error: Option<&str>,
    ) -> Result<(RecordedEvent, Option<RecordedEvent>)> {
        let req_id = ids::tool_request_id();
        let now = now_ms();
        let req_payload = serde_json::to_string(&ToolRequestPayload {
            tool_name: tool_name.to_string(),
            args_json: args_json.to_string(),
        })?;

        let conn = self.db.connection();
        let mut guard = conn.lock().await;
        let tx = guard.transaction()?;
        let req_outcome = rejected_error.map(|_| EventOutcome::Failed.as_str());
        let req_completed = rejected_error.map(|_| now);
        tx.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'tool_request', ?3, NULL, NULL, ?4, ?5, ?6, ?7)",
            params![
                req_id,
                self.session_id,
                generation_id,
                req_outcome,
                req_payload,
                now,
                req_completed
            ],
        )?;
        let req_seq = tx.last_insert_rowid() as u64;

        let rejected = if let Some(err) = rejected_error {
            let res_id = ids::tool_result_id();
            let res_payload = serde_json::to_string(&ToolResultPayload {
                tool_name: tool_name.to_string(),
            })?;
            tx.execute(
                "INSERT INTO event_records (
                    id, session_id, kind, parent_id, client_msg_id, content,
                    outcome, payload_json, created_at_ms, completed_at_ms
                 ) VALUES (?1, ?2, 'tool_result', ?3, NULL, ?4, ?5, ?6, ?7, ?7)",
                params![
                    res_id,
                    self.session_id,
                    req_id,
                    err,
                    EventOutcome::Failed.as_str(),
                    res_payload,
                    now
                ],
            )?;
            let res_seq = tx.last_insert_rowid() as u64;
            Some(RecordedEvent {
                seq: res_seq,
                id: res_id,
            })
        } else {
            None
        };

        tx.commit()?;
        Ok((
            RecordedEvent {
                seq: req_seq,
                id: req_id,
            },
            rejected,
        ))
    }

    pub async fn record_tool_result(
        &self,
        request_id: &str,
        tool_name: &str,
        content: &str,
    ) -> Result<Option<RecordedEvent>> {
        let res_id = ids::tool_result_id();
        let now = now_ms();
        let payload = serde_json::to_string(&ToolResultPayload {
            tool_name: tool_name.to_string(),
        })?;

        let conn = self.db.connection();
        let mut guard = conn.lock().await;
        let tx = guard.transaction()?;
        let updated = tx.execute(
            "UPDATE event_records
             SET outcome = ?1, completed_at_ms = ?2
             WHERE id = ?3 AND session_id = ?4 AND outcome IS NULL",
            params![
                EventOutcome::Completed.as_str(),
                now,
                request_id,
                self.session_id
            ],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'tool_result', ?3, NULL, ?4, ?5, ?6, ?7, ?7)",
            params![
                res_id,
                self.session_id,
                request_id,
                content,
                EventOutcome::Completed.as_str(),
                payload,
                now
            ],
        )?;
        let seq = tx.last_insert_rowid() as u64;
        tx.commit()?;
        Ok(Some(RecordedEvent { seq, id: res_id }))
    }

    pub async fn record_task_started(
        &self,
        generation_id: &str,
        description: &str,
    ) -> Result<RecordedEvent> {
        let task_id = ids::task_id();
        let now = now_ms();
        let conn = self.db.connection();
        let guard = conn.lock().await;
        guard.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'task', ?3, NULL, ?4, NULL, '{}', ?5, NULL)",
            params![task_id, self.session_id, generation_id, description, now],
        )?;
        let seq = guard.last_insert_rowid() as u64;
        Ok(RecordedEvent { seq, id: task_id })
    }

    pub async fn record_reasoner_step(
        &self,
        task_id: &str,
        description: &str,
    ) -> Result<RecordedEvent> {
        let event_id = ids::reasoner_event_id();
        let now = now_ms();
        let conn = self.db.connection();
        let guard = conn.lock().await;
        guard.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'reasoner_step', ?3, NULL, ?4, ?5, '{}', ?6, ?6)",
            params![
                event_id,
                self.session_id,
                task_id,
                description,
                EventOutcome::Completed.as_str(),
                now
            ],
        )?;
        let seq = guard.last_insert_rowid() as u64;
        Ok(RecordedEvent { seq, id: event_id })
    }

    pub async fn record_reasoner_completed(
        &self,
        task_id: &str,
        summary: &str,
    ) -> Result<Option<RecordedEvent>> {
        let event_id = ids::reasoner_event_id();
        let now = now_ms();
        let conn = self.db.connection();
        let mut guard = conn.lock().await;
        let tx = guard.transaction()?;
        let updated = tx.execute(
            "UPDATE event_records
             SET outcome = ?1, completed_at_ms = ?2
             WHERE id = ?3 AND session_id = ?4 AND outcome IS NULL",
            params![
                EventOutcome::Completed.as_str(),
                now,
                task_id,
                self.session_id
            ],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'reasoner_result', ?3, NULL, ?4, ?5, '{}', ?6, ?6)",
            params![
                event_id,
                self.session_id,
                task_id,
                summary,
                EventOutcome::Completed.as_str(),
                now
            ],
        )?;
        let seq = tx.last_insert_rowid() as u64;
        tx.commit()?;
        Ok(Some(RecordedEvent { seq, id: event_id }))
    }

    pub async fn record_reasoner_failed(
        &self,
        task_id: &str,
        code: i32,
        message: &str,
    ) -> Result<Option<RecordedEvent>> {
        let event_id = ids::reasoner_event_id();
        let now = now_ms();
        let payload = serde_json::to_string(&ReasonerFailurePayload { code })?;
        let conn = self.db.connection();
        let mut guard = conn.lock().await;
        let tx = guard.transaction()?;
        let updated = tx.execute(
            "UPDATE event_records
             SET outcome = ?1, completed_at_ms = ?2
             WHERE id = ?3 AND session_id = ?4 AND outcome IS NULL",
            params![EventOutcome::Failed.as_str(), now, task_id, self.session_id],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'reasoner_failure', ?3, NULL, ?4, ?5, ?6, ?7, ?7)",
            params![
                event_id,
                self.session_id,
                task_id,
                message,
                EventOutcome::Failed.as_str(),
                payload,
                now
            ],
        )?;
        let seq = tx.last_insert_rowid() as u64;
        tx.commit()?;
        Ok(Some(RecordedEvent { seq, id: event_id }))
    }

    pub async fn interrupt_active_tasks(&self) -> Result<usize> {
        let now = now_ms();
        let conn = self.db.connection();
        let guard = conn.lock().await;
        let updated = guard.execute(
            "UPDATE event_records
             SET outcome = ?1, completed_at_ms = ?2
             WHERE session_id = ?3 AND kind IN ('task', 'tool_request') AND outcome IS NULL",
            params![EventOutcome::Interrupted.as_str(), now, self.session_id],
        )?;
        Ok(updated)
    }

    pub async fn record_silence_trigger(
        &self,
        duration_ms: u64,
        tier: Option<&str>,
        armed_by_generation_id: Option<&str>,
    ) -> Result<RecordedEvent> {
        let id = ids::silence_trigger_id();
        let now = now_ms();
        let payload = serde_json::to_string(&SilenceTriggerPayload {
            duration_ms,
            tier: tier.map(str::to_string),
            armed_by_generation_id: armed_by_generation_id.map(str::to_string),
        })?;
        let conn = self.db.connection();
        let guard = conn.lock().await;
        guard.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'silence_trigger', NULL, NULL, NULL, ?3, ?4, ?5, ?5)",
            params![
                id,
                self.session_id,
                EventOutcome::Completed.as_str(),
                payload,
                now
            ],
        )?;
        let seq = guard.last_insert_rowid() as u64;
        Ok(RecordedEvent { seq, id })
    }

    pub async fn record_compaction_summary(
        &self,
        through_seq: u64,
        summary: &str,
    ) -> Result<RecordedEvent> {
        let id = ids::compaction_summary_id();
        let now = now_ms();
        let payload = serde_json::to_string(&CompactionSummaryPayload { through_seq })?;
        let conn = self.db.connection();
        let guard = conn.lock().await;
        guard.execute(
            "INSERT INTO event_records (
                id, session_id, kind, parent_id, client_msg_id, content,
                outcome, payload_json, created_at_ms, completed_at_ms
             ) VALUES (?1, ?2, 'compaction_summary', NULL, NULL, ?3, ?4, ?5, ?6, ?6)",
            params![
                id,
                self.session_id,
                summary,
                EventOutcome::Completed.as_str(),
                payload,
                now
            ],
        )?;
        let seq = guard.last_insert_rowid() as u64;
        Ok(RecordedEvent { seq, id })
    }

    pub async fn triggers_for_generation(&self, generation_id: &str) -> Result<Vec<TriggerRecord>> {
        let conn = self.db.connection();
        let guard = conn.lock().await;
        let mut stmt = guard.prepare(
            "SELECT er.id, er.kind, er.content
             FROM generation_triggers gt
             JOIN event_records er ON er.id = gt.trigger_id
             WHERE gt.generation_id = ?1
             ORDER BY gt.ordinal ASC",
        )?;
        let mut rows = stmt.query(params![generation_id])?;
        let mut triggers = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let kind_raw: String = row.get(1)?;
            let content: Option<String> = row.get(2)?;
            triggers.push(TriggerRecord {
                id,
                kind: TriggerKind::from_db_str(&kind_raw)?,
                content,
            });
        }
        Ok(triggers)
    }

    /// Project the prompt history window from `event_records`: latest non-deleted
    /// `compaction_summary` (if present) followed by non-deleted conversation rows after
    /// its `through_seq` capped at `max_recent_messages`.
    pub async fn recent_for_prompt(
        &self,
        before_seq: Option<u64>,
    ) -> Result<Vec<proto::ChatMessage>> {
        let conn = self.db.connection();
        let guard = conn.lock().await;
        query_recent_for_prompt(
            &guard,
            &self.session_id,
            self.max_recent_messages,
            before_seq,
        )
    }

    /// Soft-delete one `event_records` row (`deleted_at_ms = now`) and delete any
    /// derived `memories` row whose linked `memory_sources` records are ALL now
    /// soft-deleted (`embeddings` cascades via `ON DELETE CASCADE`). Returns the
    /// number of deleted `memories` rows.
    pub async fn soft_delete_record(&self, record_id: &str) -> Result<usize> {
        let now = now_ms();
        let conn = self.db.connection();
        let mut guard = conn.lock().await;
        let tx = guard.transaction()?;
        tx.execute(
            "UPDATE event_records
             SET deleted_at_ms = ?1
             WHERE id = ?2 AND session_id = ?3 AND deleted_at_ms IS NULL",
            params![now, record_id, self.session_id],
        )?;
        let deleted_memories = tx.execute(
            "DELETE FROM memories
             WHERE id IN (
                 SELECT memory_id FROM memory_sources WHERE record_id = ?1
             )
             AND NOT EXISTS (
                 SELECT 1
                 FROM memory_sources ms
                 JOIN event_records er ON er.id = ms.record_id
                 WHERE ms.memory_id = memories.id
                   AND er.deleted_at_ms IS NULL
             )",
            params![record_id],
        )?;
        tx.commit()?;
        Ok(deleted_memories)
    }

    /// Snapshot transcript entries (`user_input` & `generation`) after `since_seq`
    /// under one lock acquisition so WebSocket replay aligns cleanly with live events.
    pub async fn transcript_replay(&self, since_seq: u64) -> Result<TranscriptReplay> {
        let conn = self.db.connection();
        let guard = conn.lock().await;

        let up_to_seq: u64 = guard
            .query_row(
                "SELECT COALESCE(MAX(seq), 0)
                 FROM event_records
                 WHERE session_id = ?1",
                params![self.session_id],
                |row| row.get::<_, i64>(0),
            )?
            .max(0) as u64;

        let mut trig_stmt = guard.prepare(
            "SELECT er.id, er.kind
             FROM generation_triggers gt
             JOIN event_records er ON er.id = gt.trigger_id
             WHERE gt.generation_id = ?1
             ORDER BY gt.ordinal ASC",
        )?;

        let mut row_stmt = guard.prepare(
            "SELECT seq, id, kind, content, outcome, payload_json, created_at_ms, completed_at_ms
             FROM event_records
             WHERE session_id = ?1
               AND deleted_at_ms IS NULL
               AND seq > ?2
               AND seq <= ?3
               AND kind IN ('user_input', 'generation')
             ORDER BY seq ASC",
        )?;

        let mut rows =
            row_stmt.query(params![self.session_id, since_seq as i64, up_to_seq as i64])?;
        let mut entries = Vec::new();
        let mut terminal_generation_ids = HashSet::new();
        while let Some(row) = rows.next()? {
            let seq = row.get::<_, i64>(0)? as u64;
            let id: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let content: Option<String> = row.get(3)?;
            let outcome_raw: Option<String> = row.get(4)?;
            let payload_json: String = row.get(5)?;
            let created_at_ms: i64 = row.get(6)?;
            let completed_at_ms: Option<i64> = row.get(7)?;

            match kind.as_str() {
                "user_input" => {
                    let channel = serde_json::from_str::<UserInputPayload>(&payload_json)
                        .map(|payload| payload.channel)
                        .unwrap_or(UserInputChannel::Typed);
                    entries.push(ReplayEntry::UserInput {
                        seq,
                        input_id: id,
                        text: content.unwrap_or_default(),
                        channel,
                        created_at_ms,
                    });
                }
                "generation" => {
                    let outcome = outcome_raw
                        .as_deref()
                        .map(EventOutcome::from_db_str)
                        .transpose()?;
                    if outcome.is_some() {
                        terminal_generation_ids.insert(id.clone());
                    }
                    let emotions = serde_json::from_str::<GenerationPayload>(&payload_json)
                        .map(|payload| payload.emotions)
                        .unwrap_or_default();
                    let triggered_by = load_trigger_refs(&mut trig_stmt, &id)?;
                    entries.push(ReplayEntry::Generation {
                        seq,
                        generation_id: id,
                        triggered_by,
                        content,
                        emotions,
                        outcome,
                        created_at_ms,
                        completed_at_ms,
                    });
                }
                _ => {}
            }
        }

        Ok(TranscriptReplay {
            up_to_seq,
            entries,
            terminal_generation_ids,
        })
    }
}

fn insert_generation_tx(
    conn: &rusqlite::Connection,
    session_id: &str,
    trigger_ids: &[String],
    retrieved_memory_ids: &[String],
) -> Result<RecordedEvent> {
    let id = ids::generation_id();
    let now = now_ms();
    let payload = serde_json::to_string(&GenerationPayload {
        unspoken_text: None,
        interrupt_reason: None,
        emotions: vec![],
        retrieved_memory_ids: retrieved_memory_ids.to_vec(),
    })?;
    conn.execute(
        "INSERT INTO event_records (
            id, session_id, kind, parent_id, client_msg_id, content,
            outcome, payload_json, created_at_ms, completed_at_ms
         ) VALUES (?1, ?2, 'generation', NULL, NULL, NULL, NULL, ?3, ?4, NULL)",
        params![id, session_id, payload, now],
    )?;
    let seq = conn.last_insert_rowid() as u64;
    for (ordinal, trigger_id) in trigger_ids.iter().enumerate() {
        conn.execute(
            "INSERT INTO generation_triggers (generation_id, trigger_id, ordinal)
             VALUES (?1, ?2, ?3)",
            params![id, trigger_id, ordinal as i64],
        )?;
    }
    Ok(RecordedEvent { seq, id })
}

fn finalize_generation_tx(
    conn: &rusqlite::Connection,
    session_id: &str,
    completion: &GenerationCompletion,
) -> Result<Option<u64>> {
    let now = now_ms();
    let payload = serde_json::to_string(&GenerationPayload {
        unspoken_text: completion
            .unspoken_text
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        interrupt_reason: completion.interrupt_reason.clone(),
        emotions: completion.emotions.clone(),
        retrieved_memory_ids: completion.retrieved_memory_ids.clone(),
    })?;
    let updated = conn.execute(
        "UPDATE event_records
         SET content = ?1, outcome = ?2, payload_json = ?3, completed_at_ms = ?4
         WHERE id = ?5 AND session_id = ?6 AND kind = 'generation' AND outcome IS NULL",
        params![
            completion.content,
            completion.outcome.as_str(),
            payload,
            now,
            completion.generation_id,
            session_id
        ],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    let seq: i64 = conn.query_row(
        "SELECT seq FROM event_records WHERE id = ?1",
        params![completion.generation_id],
        |row| row.get(0),
    )?;
    Ok(Some(seq as u64))
}

fn query_recent_for_prompt(
    conn: &rusqlite::Connection,
    session_id: &str,
    max_recent_messages: usize,
    before_seq: Option<u64>,
) -> Result<Vec<proto::ChatMessage>> {
    let before_i64 = before_seq.map(|s| s as i64);

    let compaction: Option<(String, String)> = conn
        .query_row(
            "SELECT content, payload_json
             FROM event_records
             WHERE session_id = ?1
               AND kind = 'compaction_summary'
               AND deleted_at_ms IS NULL
               AND content IS NOT NULL
               AND (?2 IS NULL OR seq < ?2)
             ORDER BY seq DESC
             LIMIT 1",
            params![session_id, before_i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    let mut through_seq: u64 = 0;
    let mut result = Vec::new();
    if let Some((summary_text, payload_json)) = compaction {
        if let Ok(payload) = serde_json::from_str::<CompactionSummaryPayload>(&payload_json) {
            through_seq = payload.through_seq;
        }
        if !summary_text.is_empty() {
            result.push(proto::ChatMessage {
                role: proto::Role::System as i32,
                content: summary_text,
                name: String::new(),
            });
        }
    }

    if max_recent_messages == 0 {
        return Ok(result);
    }

    let mut stmt = conn.prepare(
        "SELECT kind, parent_id, content, outcome, payload_json
         FROM event_records
         WHERE session_id = ?1
           AND deleted_at_ms IS NULL
           AND seq > ?2
           AND (?3 IS NULL OR seq < ?3)
           AND (
                kind IN ('user_input', 'tool_result', 'reasoner_result', 'reasoner_failure')
                OR (kind = 'generation'
                    AND outcome IN ('completed', 'interrupted')
                    AND content IS NOT NULL
                    AND content != '')
           )
         ORDER BY seq DESC
         LIMIT ?4",
    )?;

    struct RawRow {
        kind: String,
        parent_id: Option<String>,
        content: Option<String>,
        outcome: Option<String>,
        payload_json: String,
    }

    let mut rows: Vec<RawRow> = stmt
        .query_map(
            params![
                session_id,
                through_seq as i64,
                before_i64,
                max_recent_messages as i64
            ],
            |row| {
                Ok(RawRow {
                    kind: row.get(0)?,
                    parent_id: row.get(1)?,
                    content: row.get(2)?,
                    outcome: row.get(3)?,
                    payload_json: row.get(4)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    rows.reverse();
    for row in rows {
        let text = row.content.unwrap_or_default();
        match row.kind.as_str() {
            "user_input" => result.push(proto::ChatMessage {
                role: proto::Role::User as i32,
                content: text,
                name: String::new(),
            }),
            "generation" => {
                let content = if row.outcome.as_deref() == Some(EventOutcome::Interrupted.as_str())
                {
                    format!("{text} [interrupted]")
                } else {
                    text
                };
                result.push(proto::ChatMessage {
                    role: proto::Role::Assistant as i32,
                    content,
                    name: String::new(),
                });
            }
            "tool_result" => {
                let name = serde_json::from_str::<ToolResultPayload>(&row.payload_json)
                    .map(|payload| payload.tool_name)
                    .unwrap_or_else(|_| row.parent_id.unwrap_or_default());
                result.push(proto::ChatMessage {
                    role: proto::Role::Tool as i32,
                    content: text,
                    name,
                });
            }
            "reasoner_result" => {
                result.push(proto::ChatMessage {
                    role: proto::Role::Tool as i32,
                    content: text,
                    name: row.parent_id.unwrap_or_default(),
                });
            }
            "reasoner_failure" => {
                let code = serde_json::from_str::<ReasonerFailurePayload>(&row.payload_json)
                    .map(|payload| payload.code)
                    .unwrap_or(-1);
                result.push(proto::ChatMessage {
                    role: proto::Role::Tool as i32,
                    content: format!("Task failed ({code}): {text}"),
                    name: row.parent_id.unwrap_or_default(),
                });
            }
            _ => {}
        }
    }
    Ok(result)
}

fn load_trigger_refs(
    stmt: &mut rusqlite::Statement<'_>,
    generation_id: &str,
) -> Result<Vec<TriggerRef>> {
    let mut rows = stmt.query(params![generation_id])?;
    let mut refs = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let kind_raw: String = row.get(1)?;
        refs.push(TriggerRef {
            id,
            kind: TriggerKind::from_db_str(&kind_raw)?,
        });
    }
    Ok(refs)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rag::store::{MemoryEntry, MemoryType, RagStore};

    #[tokio::test]
    async fn payload_json_omits_redundant_dispatch_kind_and_client_msg_id() {
        let db = KaguyaDb::open_in_memory().unwrap();
        let store = EventStore::new(db.clone(), "sess-1".into(), 10);

        let inp = store
            .record_user_input(
                "hi",
                UserInputChannel::Voice,
                Some(0.95),
                Some(12345),
                Some("cmid-1"),
            )
            .await
            .unwrap();
        let gen = store
            .begin_generation(&[inp.id.clone()], &["mem-1".into()])
            .await
            .unwrap();
        store
            .complete_generation(&GenerationCompletion {
                generation_id: gen.id.clone(),
                outcome: EventOutcome::Completed,
                content: Some("hello back".into()),
                unspoken_text: None,
                interrupt_reason: None,
                emotions: vec!["joy".into()],
                retrieved_memory_ids: vec!["mem-1".into()],
            })
            .await
            .unwrap();

        let conn = db.connection();
        let guard = conn.lock().await;
        let inp_payload: String = guard
            .query_row(
                "SELECT payload_json FROM event_records WHERE id = ?1",
                params![inp.id],
                |row| row.get(0),
            )
            .unwrap();
        let inp_json: serde_json::Value = serde_json::from_str(&inp_payload).unwrap();
        assert_eq!(inp_json["channel"], "voice");
        assert!(inp_json["confidence"].as_f64().unwrap() > 0.9);
        assert_eq!(inp_json["source_timestamp_ms"], 12345);
        assert!(inp_json.get("client_msg_id").is_none());

        let gen_payload: String = guard
            .query_row(
                "SELECT payload_json FROM event_records WHERE id = ?1",
                params![gen.id],
                |row| row.get(0),
            )
            .unwrap();
        let gen_json: serde_json::Value = serde_json::from_str(&gen_payload).unwrap();
        assert!(gen_json.get("dispatch_kind").is_none());
        assert_eq!(gen_json["emotions"], serde_json::json!(["joy"]));
        assert_eq!(
            gen_json["retrieved_memory_ids"],
            serde_json::json!(["mem-1"])
        );
    }

    #[tokio::test]
    async fn duplicate_client_msg_id_echoes_existing_row_without_duplicating() {
        let db = KaguyaDb::open_in_memory().unwrap();
        let store = EventStore::new(db.clone(), "sess-1".into(), 10);

        let first = store
            .record_user_input(
                "deploy staging",
                UserInputChannel::Typed,
                None,
                None,
                Some("client-abc"),
            )
            .await
            .unwrap();
        assert!(!first.deduplicated);

        let second = store
            .record_user_input(
                "deploy staging",
                UserInputChannel::Typed,
                None,
                None,
                Some("client-abc"),
            )
            .await
            .unwrap();
        assert!(second.deduplicated);
        assert_eq!(second.id, first.id);
        assert_eq!(second.seq, first.seq);
    }

    #[tokio::test]
    async fn restart_abandonment_marks_only_in_flight_records_abandoned() {
        let dir = std::env::temp_dir().join(format!("kaguya-restart-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let db_path = dir.join("kaguya.db");

        let (completed_id, inflight_gen_id, inflight_task_id) = {
            let db = KaguyaDb::open(&db_path).unwrap();
            let store = EventStore::new(db, "sess-1".into(), 10);
            let u1 = store
                .record_user_input("first", UserInputChannel::Typed, None, None, None)
                .await
                .unwrap();
            let g1 = store.begin_generation(&[u1.id], &[]).await.unwrap();
            store
                .complete_generation(&GenerationCompletion {
                    generation_id: g1.id.clone(),
                    outcome: EventOutcome::Completed,
                    content: Some("done".into()),
                    unspoken_text: None,
                    interrupt_reason: None,
                    emotions: vec![],
                    retrieved_memory_ids: vec![],
                })
                .await
                .unwrap();

            let u2 = store
                .record_user_input("second", UserInputChannel::Voice, None, None, None)
                .await
                .unwrap();
            let g2 = store.begin_generation(&[u2.id], &[]).await.unwrap();
            let t1 = store
                .record_task_started(&g1.id, "background task")
                .await
                .unwrap();
            (g1.id, g2.id, t1.id)
        };

        let reopened = KaguyaDb::open(&db_path).unwrap();
        let store = EventStore::new(reopened.clone(), "sess-1".into(), 10);
        let abandoned = store.abandon_in_flight_records().await.unwrap();
        assert_eq!(abandoned, 2);

        let conn = reopened.connection();
        let guard = conn.lock().await;
        let g1_outcome: String = guard
            .query_row(
                "SELECT outcome FROM event_records WHERE id = ?1",
                params![completed_id],
                |row| row.get(0),
            )
            .unwrap();
        let g2_outcome: String = guard
            .query_row(
                "SELECT outcome FROM event_records WHERE id = ?1",
                params![inflight_gen_id],
                |row| row.get(0),
            )
            .unwrap();
        let t1_outcome: String = guard
            .query_row(
                "SELECT outcome FROM event_records WHERE id = ?1",
                params![inflight_task_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(g1_outcome, EventOutcome::Completed.as_str());
        assert_eq!(g2_outcome, EventOutcome::Abandoned.as_str());
        assert_eq!(t1_outcome, EventOutcome::Abandoned.as_str());

        drop(guard);
        drop(conn);
        drop(store);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn compaction_summary_and_max_recent_messages_bound_prompt_without_deleting_rows() {
        let db = KaguyaDb::open_in_memory().unwrap();
        let store = EventStore::new(db, "sess-1".into(), 2);

        let u1 = store
            .record_user_input("m1", UserInputChannel::Typed, None, None, None)
            .await
            .unwrap();
        let g1 = store.begin_generation(&[u1.id], &[]).await.unwrap();
        store
            .complete_generation(&GenerationCompletion {
                generation_id: g1.id.clone(),
                outcome: EventOutcome::Completed,
                content: Some("a1".into()),
                unspoken_text: None,
                interrupt_reason: None,
                emotions: vec![],
                retrieved_memory_ids: vec![],
            })
            .await
            .unwrap();
        let _cmp = store
            .record_compaction_summary(g1.seq, "Summary of earlier context")
            .await
            .unwrap();

        let u2 = store
            .record_user_input("m2", UserInputChannel::Typed, None, None, None)
            .await
            .unwrap();
        let g2 = store.begin_generation(&[u2.id], &[]).await.unwrap();
        store
            .complete_generation(&GenerationCompletion {
                generation_id: g2.id.clone(),
                outcome: EventOutcome::Interrupted,
                content: Some("a2".into()),
                unspoken_text: Some("rest".into()),
                interrupt_reason: Some("vad_barge_in".into()),
                emotions: vec![],
                retrieved_memory_ids: vec![],
            })
            .await
            .unwrap();
        let _u3 = store
            .record_user_input("m3", UserInputChannel::Typed, None, None, None)
            .await
            .unwrap();

        let prompt = store.recent_for_prompt(None).await.unwrap();
        assert_eq!(prompt.len(), 3);
        assert_eq!(prompt[0].role, proto::Role::System as i32);
        assert_eq!(prompt[0].content, "Summary of earlier context");
        assert_eq!(prompt[1].content, "a2 [interrupted]");
        assert_eq!(prompt[2].content, "m3");

        // All rows remain retained for full transcript replay.
        let replay = store.transcript_replay(0).await.unwrap();
        assert_eq!(replay.entries.len(), 5);
    }

    #[tokio::test]
    async fn soft_delete_hides_rows_and_deletes_derived_memory_only_when_all_sources_soft_deleted()
    {
        let db = KaguyaDb::open_in_memory().unwrap();
        let events = EventStore::new(db.clone(), "sess-1".into(), 10);
        let rag = RagStore::from_db(db.clone());

        let u1 = events
            .record_user_input("I prefer Rust", UserInputChannel::Typed, None, None, None)
            .await
            .unwrap();
        let g1 = events
            .begin_generation(&[u1.id.clone()], &[])
            .await
            .unwrap();
        events
            .complete_generation(&GenerationCompletion {
                generation_id: g1.id.clone(),
                outcome: EventOutcome::Completed,
                content: Some("Noted.".into()),
                unspoken_text: None,
                interrupt_reason: None,
                emotions: vec![],
                retrieved_memory_ids: vec![],
            })
            .await
            .unwrap();

        let mem = MemoryEntry {
            id: "mem-1".into(),
            content: "User preference: I prefer Rust".into(),
            memory_type: MemoryType::Preference,
            created_at: 1000,
        };
        rag.insert_memory_with_sources(&mem, &[u1.id.clone(), g1.id.clone()])
            .await
            .unwrap();
        rag.store_embedding("mem-1", &[1.0, 0.0], "local")
            .await
            .unwrap();

        // Deleting only u1 keeps memory + embedding because g1 is still live.
        assert_eq!(events.soft_delete_record(&u1.id).await.unwrap(), 0);
        assert!(rag.get_memory("mem-1").await.is_some());
        assert_eq!(rag.all_embeddings().await.len(), 1);
        assert_eq!(events.recent_for_prompt(None).await.unwrap().len(), 1);
        assert_eq!(events.transcript_replay(0).await.unwrap().entries.len(), 1);

        // Deleting g1 leaves zero non-deleted sources -> cascades memory + embedding + FTS.
        assert_eq!(events.soft_delete_record(&g1.id).await.unwrap(), 1);
        assert!(rag.get_memory("mem-1").await.is_none());
        assert!(rag.all_embeddings().await.is_empty());
        assert!(rag.search_bm25("Rust", 5).await.is_empty());
        assert!(events.recent_for_prompt(None).await.unwrap().is_empty());
        assert!(events
            .transcript_replay(0)
            .await
            .unwrap()
            .entries
            .is_empty());
    }

    #[tokio::test]
    async fn late_tool_and_reasoner_results_are_ignored_after_interrupt_active_tasks() {
        let db = KaguyaDb::open_in_memory().unwrap();
        let store = EventStore::new(db.clone(), "sess-1".into(), 10);

        let u1 = store
            .record_user_input("run tools", UserInputChannel::Typed, None, None, None)
            .await
            .unwrap();
        let g1 = store.begin_generation(&[u1.id], &[]).await.unwrap();
        let (req, _) = store
            .record_tool_request(&g1.id, "read_file", "{}", None)
            .await
            .unwrap();
        let t1 = store.record_task_started(&g1.id, "task 1").await.unwrap();
        let t2 = store.record_task_started(&g1.id, "task 2").await.unwrap();

        assert_eq!(store.interrupt_active_tasks().await.unwrap(), 3);

        assert!(store
            .record_tool_result(&req.id, "read_file", "{}")
            .await
            .unwrap()
            .is_none());
        assert!(store
            .record_reasoner_completed(&t1.id, "done")
            .await
            .unwrap()
            .is_none());
        assert!(store
            .record_reasoner_failed(&t2.id, -1, "err")
            .await
            .unwrap()
            .is_none());

        let conn = db.connection();
        let guard = conn.lock().await;
        let child_rows: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM event_records WHERE kind IN ('tool_result', 'reasoner_result', 'reasoner_failure')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(child_rows, 0);
    }
}
