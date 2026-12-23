use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use nenjo_models::{ChatRole, ConversationMessage};
use nenjo_sessions::{
    CheckpointQuery, CheckpointStore, DomainSessionUpsert, SessionCheckpoint,
    SessionCheckpointUpdate, SessionKind, SessionLease, SessionLeaseGrant, SessionLeaseRequest,
    SessionRecord, SessionRefs, SessionRuntime, SessionRuntimeEvent, SessionStatus, SessionStore,
    SessionSummary, SessionTerminal, SessionTranscriptAppend, SessionTranscriptEvent,
    SessionTranscriptEventPayload, SessionTransition, SessionUpsert, SessionWriteOutcome,
    TraceEvent, TraceStore, TranscriptQuery, TranscriptState, TranscriptStore,
};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::{info, warn};
use uuid::Uuid;

use super::event_store::FileSessionStores;
use super::lease_store::SessionLeaseStore;

#[async_trait]
/// Restores durable local sessions that were active when a process stopped.
///
/// `FileSessionRuntime` calls this hook during recovery for session kinds that
/// require host integration, such as domain runners. Embedded users can keep
/// the default no-op method when they only need persisted records, transcripts,
/// and traces.
pub trait SessionRecoveryHandler: Send + Sync {
    /// Recreate an in-memory domain session from a persisted domain record.
    async fn restore_domain_session(&self, _request: DomainSessionRecovery) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct DomainSessionRecovery {
    pub session_id: Uuid,
    pub project: Option<String>,
    pub agent: String,
    pub domain_command: String,
}

#[derive(Clone)]
pub struct FileSessionRuntime {
    records: Arc<dyn SessionStore>,
    transcripts: Arc<dyn TranscriptStore>,
    traces: Arc<dyn TraceStore>,
    checkpoints: Arc<dyn CheckpointStore>,
    lease_store: SessionLeaseStore,
    record_locks: Arc<DashMap<Uuid, Arc<Mutex<()>>>>,
    worker_id: String,
}

impl FileSessionRuntime {
    /// Create a local file-backed session runtime.
    ///
    /// This uses the default host id `"local"`. Use
    /// [`with_host`](Self::with_host) when persisted leases should identify a
    /// specific host or process.
    pub fn new(stores: FileSessionStores) -> Self {
        Self::with_host(stores, "local")
    }

    /// Create a local file-backed session runtime with an explicit host id.
    ///
    /// The host id is written into active session leases. A single-process app
    /// can usually use [`new`](Self::new); named services and workers should
    /// use this constructor.
    pub fn with_host(stores: FileSessionStores, host_id: impl Into<String>) -> Self {
        Self {
            records: Arc::new(stores.records),
            transcripts: Arc::new(stores.transcripts),
            traces: Arc::new(stores.traces),
            checkpoints: Arc::new(stores.checkpoints),
            lease_store: SessionLeaseStore::new(),
            record_locks: Arc::new(DashMap::new()),
            worker_id: host_id.into(),
        }
    }

    /// Stable identifier written into active session leases.
    pub fn host_id(&self) -> &str {
        &self.worker_id
    }

    #[cfg(test)]
    async fn record_guard(&self, session_id: Uuid) -> OwnedMutexGuard<()> {
        self.record_locks
            .entry(session_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
            .lock_owned()
            .await
    }

    fn try_record_guard(&self, session_id: Uuid) -> Option<OwnedMutexGuard<()>> {
        self.record_locks
            .entry(session_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
            .try_lock_owned()
            .ok()
    }

    async fn handle_session_upsert(
        &self,
        grant: &SessionLeaseGrant,
        upsert: SessionUpsert,
    ) -> Result<()> {
        let now = Utc::now();
        let existed = self.records.get(upsert.session_id)?.is_some();
        let mut record = self
            .records
            .get(upsert.session_id)?
            .unwrap_or(SessionRecord {
                session_id: upsert.session_id,
                kind: upsert.kind,
                status: upsert.status,
                project: upsert.project.clone(),
                agent: upsert.agent.clone(),
                task_id: upsert.task_id,
                routine: upsert.routine.clone(),
                execution_run_id: upsert.execution_run_id,
                parent_session_id: upsert.parent_session_id,
                version: 0,
                refs: SessionRefs::default(),
                lease: Default::default(),
                domain: None,
                summary: SessionSummary::default(),
                metadata: serde_json::Value::Null,
                created_at: now,
                updated_at: now,
                completed_at: None,
            });

        record.kind = upsert.kind;
        record.status = upsert.status;
        record.agent = upsert.agent;
        record.project = upsert.project;
        record.task_id = upsert.task_id;
        record.routine = upsert.routine;
        record.execution_run_id = upsert.execution_run_id;
        record.parent_session_id = upsert.parent_session_id;
        record.metadata = upsert.metadata.clone();
        if let Some(lease) = upsert.lease {
            record.lease = lease;
        } else {
            record.lease = self.lease_from_grant_for_status(grant, upsert.status, &record.lease);
        }
        record.version += 1;
        record.updated_at = now;
        record.completed_at = if Self::is_terminal_status(upsert.status) {
            Some(now)
        } else {
            None
        };
        record.refs.transcript_ref = upsert
            .refs
            .transcript_ref
            .or_else(|| Some(format!("transcripts/{}.jsonl", upsert.session_id)));
        record.refs.trace_ref = upsert
            .refs
            .trace_ref
            .or_else(|| Some(format!("traces/{}.jsonl", upsert.session_id)));
        if let Some(checkpoint_ref) = upsert.refs.checkpoint_ref {
            record.refs.checkpoint_ref = Some(checkpoint_ref);
        }
        record.refs.memory_namespace = upsert.refs.memory_namespace.or(upsert.memory_namespace);
        if let Some(progress) = upsert
            .metadata
            .get("progress")
            .and_then(serde_json::Value::as_str)
        {
            record.summary.last_progress_message = Some(progress.to_string());
        }
        if let Some(title) = upsert
            .metadata
            .get("title")
            .and_then(serde_json::Value::as_str)
        {
            record.summary.title = Some(SessionSummary::bounded(
                title,
                SessionSummary::TITLE_MAX_CHARS,
            ));
        }
        if let Some(code) = upsert
            .metadata
            .get("error_code")
            .and_then(serde_json::Value::as_str)
        {
            record.summary.last_error_code = Some(SessionSummary::bounded(
                code,
                SessionSummary::ERROR_SUMMARY_MAX_CHARS,
            ));
        }
        if let Some(summary) = upsert
            .metadata
            .get("error_summary")
            .and_then(serde_json::Value::as_str)
        {
            record.summary.last_error_summary = Some(SessionSummary::bounded(
                summary,
                SessionSummary::ERROR_SUMMARY_MAX_CHARS,
            ));
        }
        if matches!(
            upsert.status,
            SessionStatus::Completed | SessionStatus::Pending
        ) {
            record.summary.last_error_code = None;
            record.summary.last_error_summary = None;
        }

        self.records.put(&record)?;
        if !existed {
            self.append_transcript_record(SessionTranscriptAppend {
                session_id: record.session_id,
                turn_id: None,
                payload: SessionTranscriptEventPayload::SessionStarted {
                    title: record.summary.title.clone(),
                },
                transcript_state: TranscriptState::Clean,
            })
            .await?;
        }
        Ok(())
    }

    fn is_terminal_status(status: SessionStatus) -> bool {
        matches!(
            status,
            SessionStatus::Completed | SessionStatus::Cancelled | SessionStatus::Failed
        )
    }

    fn lease_from_grant_for_status(
        &self,
        grant: &SessionLeaseGrant,
        status: SessionStatus,
        existing: &SessionLease,
    ) -> SessionLease {
        // Pending sessions are not actively running; the admission path releases
        // the transient lease grant after flushing this batch.
        if status == SessionStatus::Pending {
            return SessionLease::default();
        }
        if Self::is_terminal_status(status) {
            if let Some(lease_token) = existing.lease_token {
                let _ = self.lease_store.release(grant.session_id, lease_token);
            }
            let _ = self
                .lease_store
                .release(grant.session_id, grant.lease_token);
            SessionLease::default()
        } else {
            SessionLease {
                worker_id: Some(grant.worker_id.clone()),
                lease_token: Some(grant.lease_token),
                lease_expires_at: Some(grant.lease_expires_at),
            }
        }
    }

    fn update_session_status(
        &self,
        session_id: Uuid,
        grant: &SessionLeaseGrant,
        status: SessionStatus,
    ) -> Result<bool> {
        let Some(mut record) = self.records.get(session_id)? else {
            return Ok(false);
        };
        let now = Utc::now();
        record.lease = self.lease_from_grant_for_status(grant, status, &record.lease);
        record.status = status;
        record.version += 1;
        record.updated_at = now;
        record.completed_at = if Self::is_terminal_status(status) {
            Some(now)
        } else {
            None
        };
        if matches!(status, SessionStatus::Completed | SessionStatus::Pending) {
            record.summary.last_error_code = None;
            record.summary.last_error_summary = None;
        }
        self.records.put(&record)?;
        Ok(true)
    }

    async fn handle_transcript(
        &self,
        record: nenjo_sessions::SessionTranscriptRecord,
    ) -> Result<()> {
        let _ = self
            .append_transcript_record(SessionTranscriptAppend {
                session_id: record.session_id,
                turn_id: record.turn_id,
                payload: record.payload,
                transcript_state: nenjo_sessions::TranscriptState::MidTurn,
            })
            .await?;
        Ok(())
    }

    async fn append_transcript_record(
        &self,
        append: SessionTranscriptAppend,
    ) -> Result<Option<SessionTranscriptEvent>> {
        const MAX_CAS_RETRIES: usize = 8;

        for _ in 0..MAX_CAS_RETRIES {
            let Some(record) = self.records.get(append.session_id)? else {
                return Ok(None);
            };

            let transcript_ref = record
                .refs
                .transcript_ref
                .clone()
                .unwrap_or_else(|| format!("transcripts/{}.jsonl", append.session_id));
            let event = SessionTranscriptEvent {
                session_id: append.session_id,
                seq: record.summary.last_transcript_seq + 1,
                recorded_at: Utc::now(),
                turn_id: append.turn_id,
                payload: append.payload.clone(),
            };

            let mut next = record.clone();
            next.refs.transcript_ref = Some(transcript_ref);
            next.summary.last_transcript_seq = event.seq;
            next.summary.transcript_state = append.transcript_state;
            if next.summary.first_user_prompt.is_none()
                && let SessionTranscriptEventPayload::ConversationMessage { message } =
                    &append.payload
                && let ConversationMessage::Chat(chat) = message
                && chat.role == ChatRole::User
            {
                next.summary.first_user_prompt = Some(SessionSummary::bounded(
                    &chat.content,
                    SessionSummary::FIRST_USER_PROMPT_MAX_CHARS,
                ));
            }
            next.version += 1;
            next.updated_at = event.recorded_at;

            if !self
                .records
                .compare_and_swap(append.session_id, record.version, &next)?
            {
                continue;
            }

            self.transcripts.append(event.clone()).await?;
            return Ok(Some(event));
        }

        anyhow::bail!("failed to append transcript event after compare-and-swap retries")
    }

    async fn handle_trace(&self, event: TraceEvent) -> Result<()> {
        if let Some(mut record) = self.records.get(event.session_id)?
            && record.refs.trace_ref.is_none()
        {
            record.refs.trace_ref = Some(format!("traces/{}.jsonl", event.session_id));
            record.version += 1;
            record.updated_at = event.recorded_at;
            self.records.put(&record)?;
        }

        self.traces.append(event).await
    }

    async fn update_checkpoint_record(&self, update: SessionCheckpointUpdate) -> Result<bool> {
        let Some(mut session) = self.records.get(update.session_id)? else {
            return Ok(false);
        };

        let saved_at = Utc::now();
        let seq = session.summary.last_checkpoint_seq + 1;
        let base = self
            .checkpoints
            .load_latest(update.session_id, Default::default())
            .await?
            .unwrap_or(SessionCheckpoint {
                session_id: update.session_id,
                seq,
                saved_at,
                current_phase: None,
                active_tool_name: None,
                worktree: None,
                state: None,
            });

        let checkpoint = SessionCheckpoint {
            session_id: update.session_id,
            seq,
            saved_at,
            current_phase: Some(update.phase),
            active_tool_name: update.active_tool_name.apply(base.active_tool_name),
            worktree: update.worktree.apply(base.worktree),
            state: update.state.apply(base.state),
        };

        self.checkpoints.save(checkpoint).await?;
        session.summary.last_checkpoint_seq = seq;
        session.refs.checkpoint_ref = Some(format!("checkpoints/{}.jsonl", update.session_id));
        session.version += 1;
        session.updated_at = saved_at;
        self.records.put(&session)?;
        Ok(true)
    }

    async fn save_checkpoint_record(
        &self,
        mut record: nenjo_sessions::CheckpointRecord,
    ) -> Result<()> {
        let latest_seq = self
            .checkpoints
            .load_latest(record.session_id, Default::default())
            .await?
            .map(|checkpoint| checkpoint.seq)
            .unwrap_or_default();
        record.checkpoint.seq = latest_seq + 1;
        record.checkpoint.saved_at = Utc::now();
        record.checkpoint.session_id = record.session_id;
        self.checkpoints.save(record.checkpoint.clone()).await?;
        if let Some(mut session) = self.records.get(record.session_id)? {
            session.summary.last_checkpoint_seq = latest_seq + 1;
            session.refs.checkpoint_ref = Some(format!("checkpoints/{}.jsonl", record.session_id));
            session.version += 1;
            session.updated_at = Utc::now();
            let _ = self.records.put(&session);
        }
        Ok(())
    }

    async fn transition_session_record(
        &self,
        grant: &SessionLeaseGrant,
        transition: SessionTransition,
    ) -> Result<bool> {
        if let Some(phase) = transition.phase {
            let _ = self
                .update_checkpoint_record(SessionCheckpointUpdate {
                    session_id: transition.session_id,
                    phase,
                    worktree: nenjo_sessions::CheckpointPatch::Preserve,
                    active_tool_name: nenjo_sessions::CheckpointPatch::Preserve,
                    state: if Self::is_terminal_status(transition.status) {
                        nenjo_sessions::CheckpointPatch::Clear
                    } else {
                        nenjo_sessions::CheckpointPatch::Preserve
                    },
                })
                .await?;
        }
        self.update_session_status(transition.session_id, grant, transition.status)
    }

    async fn handle_checkpoint(&self, record: nenjo_sessions::CheckpointRecord) -> Result<()> {
        self.save_checkpoint_record(record).await
    }

    async fn recover_reconcilable_session_record(&self, mut record: SessionRecord) -> Result<bool> {
        let checkpoint_phase = self
            .checkpoints
            .load_latest(record.session_id, Default::default())
            .await?
            .and_then(|checkpoint| checkpoint.current_phase);

        if let Some(lease_token) = record.lease.lease_token {
            let _ = self.lease_store.release(record.session_id, lease_token);
        }

        record.status = SessionStatus::Waiting;
        record.lease = SessionLease::default();
        record.version += 1;
        record.updated_at = Utc::now();
        record.completed_at = None;
        record.summary.last_progress_message = Some(match checkpoint_phase {
            Some(nenjo_sessions::ExecutionPhase::Preparing) => {
                "recoverable from preparing checkpoint".to_string()
            }
            Some(nenjo_sessions::ExecutionPhase::CallingModel) => {
                "recoverable from model call checkpoint".to_string()
            }
            Some(nenjo_sessions::ExecutionPhase::ExecutingTools) => {
                "recoverable from tool execution checkpoint".to_string()
            }
            Some(nenjo_sessions::ExecutionPhase::Waiting) => {
                "recoverable from waiting checkpoint".to_string()
            }
            Some(nenjo_sessions::ExecutionPhase::Finalizing) => {
                "recoverable from finalizing checkpoint".to_string()
            }
            None => "recoverable from persisted session state".to_string(),
        });
        self.records.put(&record)?;
        Ok(true)
    }

    async fn recover_record(
        &self,
        record: SessionRecord,
        handler: &(dyn SessionRecoveryHandler + Send + Sync),
    ) -> Result<()> {
        if !matches!(record.status, SessionStatus::Active | SessionStatus::Paused) {
            return Ok(());
        }

        match record.kind {
            SessionKind::Domain => {
                let Some(domain) = record.domain.clone() else {
                    return Ok(());
                };
                let Some(agent) = record.agent.clone() else {
                    return Ok(());
                };
                let request = DomainSessionRecovery {
                    session_id: record.session_id,
                    project: record.project.clone(),
                    agent,
                    domain_command: domain.domain_command,
                };
                if let Err(error) = handler.restore_domain_session(request).await {
                    warn!(session_id = %record.session_id, error = %error, "Failed to restore domain session");
                    let _ = self.records.delete(record.session_id);
                }
            }
            SessionKind::Chat | SessionKind::Task => {
                self.recover_reconcilable_session_record(record).await?;
            }
        }
        Ok(())
    }

    async fn upsert_domain_session_record(
        &self,
        grant: &SessionLeaseGrant,
        upsert: DomainSessionUpsert,
    ) -> Result<bool> {
        let now = Utc::now();
        let existed = self.records.get(upsert.session_id)?.is_some();
        let mut record = self
            .records
            .get(upsert.session_id)?
            .unwrap_or(SessionRecord {
                session_id: upsert.session_id,
                kind: SessionKind::Domain,
                status: upsert.status,
                project: upsert.project.clone(),
                agent: Some(upsert.agent.clone()),
                task_id: None,
                routine: None,
                execution_run_id: None,
                parent_session_id: None,
                version: 0,
                refs: SessionRefs::default(),
                lease: Default::default(),
                domain: None,
                summary: SessionSummary::default(),
                metadata: serde_json::Value::Null,
                created_at: now,
                updated_at: now,
                completed_at: None,
            });

        record.kind = SessionKind::Domain;
        record.status = upsert.status;
        record.project = upsert.project;
        record.agent = Some(upsert.agent);
        record.metadata = upsert.metadata;
        record.refs.memory_namespace = upsert.memory_namespace;
        record.domain = upsert.domain;
        record.version += 1;
        record.updated_at = now;
        record.completed_at = if Self::is_terminal_status(upsert.status) {
            Some(now)
        } else {
            None
        };
        record.lease = self.lease_from_grant_for_status(grant, upsert.status, &record.lease);
        self.records.put(&record)?;
        if !existed {
            self.append_transcript_record(SessionTranscriptAppend {
                session_id: record.session_id,
                turn_id: None,
                payload: SessionTranscriptEventPayload::SessionStarted {
                    title: record.summary.title.clone(),
                },
                transcript_state: TranscriptState::Clean,
            })
            .await?;
        }
        Ok(true)
    }

    async fn apply_session_event(
        &self,
        grant: &SessionLeaseGrant,
        event: SessionRuntimeEvent,
    ) -> Result<()> {
        match event {
            SessionRuntimeEvent::SessionUpsert(upsert) => {
                self.handle_session_upsert(grant, upsert).await
            }
            SessionRuntimeEvent::DomainUpsert(upsert) => {
                self.upsert_domain_session_record(grant, upsert).await?;
                Ok(())
            }
            SessionRuntimeEvent::Transcript(record) => self.handle_transcript(record).await,
            SessionRuntimeEvent::TranscriptAppend(append) => {
                let _ = self.append_transcript_record(append).await?;
                Ok(())
            }
            SessionRuntimeEvent::Trace(event) => self.handle_trace(event).await,
            SessionRuntimeEvent::Checkpoint(record) => self.handle_checkpoint(record).await,
            SessionRuntimeEvent::CheckpointUpdate(update) => {
                self.update_checkpoint_record(update).await?;
                Ok(())
            }
            SessionRuntimeEvent::Transition(transition) => {
                self.transition_session_record(grant, transition).await?;
                Ok(())
            }
            SessionRuntimeEvent::Terminal(terminal) => self.handle_terminal(grant, terminal).await,
        }
    }

    async fn handle_terminal(
        &self,
        grant: &SessionLeaseGrant,
        terminal: SessionTerminal,
    ) -> Result<()> {
        let Some(mut record) = self.records.get(terminal.session_id)? else {
            return Ok(());
        };
        let now = Utc::now();
        record.status = terminal.status;
        if terminal.status == SessionStatus::Completed {
            record.summary.last_error_code = None;
            record.summary.last_error_summary = None;
        } else {
            record.summary.last_error_code = Some(SessionSummary::bounded(
                &terminal.reason_code,
                SessionSummary::ERROR_SUMMARY_MAX_CHARS,
            ));
            record.summary.last_error_summary = Some(SessionSummary::bounded(
                &terminal.reason_summary,
                SessionSummary::ERROR_SUMMARY_MAX_CHARS,
            ));
        }
        record.version += 1;
        record.updated_at = now;
        record.completed_at = if Self::is_terminal_status(terminal.status) {
            Some(now)
        } else {
            None
        };
        record.lease = self.lease_from_grant_for_status(grant, terminal.status, &record.lease);
        self.records.put(&record)?;
        Ok(())
    }

    /// Backfill agent attribution on legacy task session rows where the routine
    /// identity is known.
    pub fn backfill_task_session_agents(&self) -> Result<usize> {
        const MAX_CAS_RETRIES: usize = 8;

        let mut updated = 0;
        for original in self.records.list()? {
            if original.kind != SessionKind::Task || original.agent.is_some() {
                continue;
            }
            let routine = original.routine.clone().or_else(|| {
                original
                    .metadata
                    .get("routine_slug")
                    .and_then(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
            });
            let agent = routine.map(|slug| format!("routine:{slug}")).or_else(|| {
                original
                    .metadata
                    .get("agent_slug")
                    .and_then(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
            });
            let Some(agent) = agent else {
                continue;
            };

            let mut current = original;
            for _ in 0..MAX_CAS_RETRIES {
                if current.kind != SessionKind::Task || current.agent.is_some() {
                    break;
                }
                let mut next = current.clone();
                next.agent = Some(agent.clone());
                next.version += 1;
                if self
                    .records
                    .compare_and_swap(current.session_id, current.version, &next)?
                {
                    updated += 1;
                    break;
                }
                let Some(latest) = self.records.get(current.session_id)? else {
                    break;
                };
                current = latest;
            }
        }
        Ok(updated)
    }

    /// Cancel waiting or abandoned pending sessions that were never resumed before `max_age`.
    pub async fn expire_waiting_sessions(&self, max_age: std::time::Duration) -> Result<usize> {
        const MAX_CAS_RETRIES: usize = 8;

        let max_age =
            chrono::Duration::from_std(max_age).unwrap_or_else(|_| chrono::Duration::days(365_000));
        let now = Utc::now();
        let mut expired = 0;
        for original in self.records.list()? {
            let expiring_status = match original.status {
                SessionStatus::Waiting => SessionStatus::Waiting,
                SessionStatus::Pending => SessionStatus::Pending,
                _ => continue,
            };
            if now.signed_duration_since(original.updated_at) < max_age {
                continue;
            }
            let status_label = if expiring_status == SessionStatus::Pending {
                "pending"
            } else {
                "waiting"
            };
            let summary = format!(
                "{status_label} session expired after {} seconds without resume (parked_timeout)",
                max_age.num_seconds()
            );
            let mut current = original;
            let mut transitioned = false;
            for _ in 0..MAX_CAS_RETRIES {
                if current.status != expiring_status {
                    break;
                }
                let mut next = current.clone();
                next.status = SessionStatus::Cancelled;
                next.version += 1;
                next.updated_at = now;
                next.completed_at = Some(now);
                next.lease = SessionLease::default();
                next.summary.last_error_code = Some("parked_timeout".to_string());
                next.summary.last_error_summary = Some(SessionSummary::bounded(
                    &summary,
                    SessionSummary::ERROR_SUMMARY_MAX_CHARS,
                ));
                if self
                    .records
                    .compare_and_swap(current.session_id, current.version, &next)?
                {
                    transitioned = true;
                    expired += 1;
                    break;
                }
                let Some(latest) = self.records.get(current.session_id)? else {
                    break;
                };
                current = latest;
            }
            if transitioned {
                let _ = self
                    .append_transcript_record(SessionTranscriptAppend {
                        session_id: current.session_id,
                        turn_id: None,
                        payload: SessionTranscriptEventPayload::TurnInterrupted {
                            reason: summary.clone(),
                        },
                        transcript_state: TranscriptState::Clean,
                    })
                    .await;
            }
        }
        Ok(expired)
    }

    pub async fn recover_reconcilable_sessions(
        &self,
        handler: &(dyn SessionRecoveryHandler + Send + Sync),
    ) -> Result<()> {
        match self.backfill_task_session_agents() {
            Ok(updated) if updated > 0 => {
                info!(updated, "Backfilled task session agent attribution");
            }
            Ok(_) => {}
            Err(error) => {
                warn!(%error, "Failed to backfill task session agent attribution");
            }
        }
        for record in self.records.list()? {
            if let Err(error) = self.recover_record(record.clone(), handler).await {
                warn!(session_id = %record.session_id, error = %error, "Failed to recover persisted session");
            }
        }
        Ok(())
    }
}

#[async_trait]
impl SessionRuntime for FileSessionRuntime {
    async fn acquire_session_lease(
        &self,
        request: SessionLeaseRequest,
    ) -> Result<SessionLeaseGrant> {
        self.lease_store
            .acquire(request.session_id, &request.worker_id, request.ttl)
    }

    async fn renew_session_lease(&self, grant: &SessionLeaseGrant, ttl: Duration) -> Result<bool> {
        Ok(self
            .lease_store
            .renew(grant.session_id, grant.lease_token, ttl)?
            .is_some())
    }

    async fn release_session_lease(&self, grant: SessionLeaseGrant) -> Result<()> {
        self.lease_store
            .release(grant.session_id, grant.lease_token)
    }

    async fn record_batch(
        &self,
        grant: &SessionLeaseGrant,
        events: Vec<SessionRuntimeEvent>,
    ) -> Result<SessionWriteOutcome> {
        if events.is_empty() {
            return Ok(SessionWriteOutcome { applied: 0 });
        }
        if events
            .iter()
            .any(|event| event.session_id() != grant.session_id)
        {
            anyhow::bail!(
                "session write batch contains event for a different session than lease {}",
                grant.session_id
            );
        }

        let Some(_guard) = self.try_record_guard(grant.session_id) else {
            warn!(
                session_id = %grant.session_id,
                worker_id = %grant.worker_id,
                lease_token = %grant.lease_token,
                "Skipping session write batch because session lock is busy"
            );
            anyhow::bail!("session {} lock is busy", grant.session_id);
        };
        let applied = events.len();
        for event in events {
            self.apply_session_event(grant, event).await?;
        }
        Ok(SessionWriteOutcome { applied })
    }

    async fn get_session(&self, session_id: Uuid) -> Result<Option<SessionRecord>> {
        self.records.get(session_id)
    }

    async fn list_sessions(&self) -> Result<Vec<SessionRecord>> {
        self.records.list()
    }

    async fn delete_session(&self, session_id: Uuid) -> Result<()> {
        self.records.delete(session_id)
    }

    async fn set_session_title(&self, session_id: Uuid, title: &str) -> Result<bool> {
        const MAX_CAS_RETRIES: usize = 8;
        let bounded = SessionSummary::bounded(title, SessionSummary::TITLE_MAX_CHARS);
        for _ in 0..MAX_CAS_RETRIES {
            let Some(record) = self.records.get(session_id)? else {
                return Ok(false);
            };
            let mut next = record.clone();
            next.summary.title = Some(bounded.clone());
            next.version += 1;
            if self
                .records
                .compare_and_swap(session_id, record.version, &next)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn read_transcript(
        &self,
        session_id: Uuid,
        query: TranscriptQuery,
    ) -> Result<Vec<SessionTranscriptEvent>> {
        if self.records.get(session_id)?.is_none() {
            return Ok(Vec::new());
        }
        self.transcripts.read(session_id, query).await
    }

    async fn load_latest_checkpoint(
        &self,
        session_id: Uuid,
        query: CheckpointQuery,
    ) -> Result<Option<SessionCheckpoint>> {
        self.checkpoints.load_latest(session_id, query).await
    }
}

#[async_trait::async_trait]
impl super::session_search::SessionSearchBackend for FileSessionRuntime {
    async fn search_corpus(
        &self,
    ) -> Result<(
        Vec<super::session_search::SessionSearchDoc>,
        super::session_search::SessionCorpusVersion,
    )> {
        use super::session_search::{SessionCorpusVersion, SessionSearchDoc};

        const EVENT_TEXT_MAX_CHARS: usize = 2_000;

        let records = self.records.list()?;
        let session_count = records.len();
        let max_updated_at = records.iter().map(|record| record.updated_at).max();
        let mut docs = Vec::new();
        for record in records {
            let kind = match record.kind {
                SessionKind::Chat => "chat",
                SessionKind::Task => "task",
                SessionKind::Domain => "domain",
            }
            .to_string();
            let title =
                record.summary.title.clone().unwrap_or_else(|| {
                    record.summary.first_user_prompt.clone().unwrap_or_default()
                });
            let mut summary_parts = Vec::new();
            if !title.is_empty() {
                summary_parts.push(title.clone());
            }
            if let Some(error) = record.summary.last_error_summary.as_ref()
                && !error.is_empty()
            {
                summary_parts.push(error.clone());
            }
            if let Some(progress) = record.summary.last_progress_message.as_ref()
                && !progress.is_empty()
            {
                summary_parts.push(progress.clone());
            }
            docs.push(SessionSearchDoc {
                session_id: record.session_id,
                seq: 0,
                kind: kind.clone(),
                title,
                role: "summary".to_string(),
                status: "summary".to_string(),
                body: summary_parts
                    .join("\n")
                    .chars()
                    .take(EVENT_TEXT_MAX_CHARS)
                    .collect(),
            });

            let events = self
                .transcripts
                .read(
                    record.session_id,
                    TranscriptQuery {
                        after_seq: None,
                        limit: None,
                    },
                )
                .await
                .unwrap_or_default();
            let start = events
                .len()
                .saturating_sub(super::session_search::MAX_EVENTS_PER_SESSION);
            for event in events.into_iter().skip(start) {
                let Some((role, status, text)) = session_search_event_text(&event.payload) else {
                    continue;
                };
                let text: String = text.chars().take(EVENT_TEXT_MAX_CHARS).collect();
                if text.trim().is_empty() {
                    continue;
                }
                docs.push(SessionSearchDoc {
                    session_id: record.session_id,
                    seq: event.seq,
                    kind: kind.clone(),
                    title: String::new(),
                    role,
                    status,
                    body: text,
                });
            }
        }
        Ok((
            docs,
            SessionCorpusVersion {
                session_count,
                max_updated_at,
                summaries_only: false,
            },
        ))
    }
}

/// Extract `(role, status, text)` from a transcript payload for indexing.
///
/// `status` is `ok` for successful events, `error` for failed tool results,
/// and `interrupted` for interrupted turns.
fn session_search_event_text(
    payload: &SessionTranscriptEventPayload,
) -> Option<(String, String, String)> {
    use SessionTranscriptEventPayload as Payload;
    match payload {
        Payload::SessionStarted { title } => title
            .as_ref()
            .map(|title| ("system".to_string(), "started".to_string(), title.clone())),
        Payload::ConversationMessage { message } => match message {
            nenjo_models::ConversationMessage::Chat(chat) => Some((
                match chat.role {
                    nenjo_models::ChatRole::User => "user",
                    nenjo_models::ChatRole::Assistant => "assistant",
                    _ => "system",
                }
                .to_string(),
                "ok".to_string(),
                chat.content.clone(),
            )),
            nenjo_models::ConversationMessage::AssistantToolCalls { text, .. } => Some((
                "assistant".to_string(),
                "ok".to_string(),
                text.clone().unwrap_or_default(),
            )),
            nenjo_models::ConversationMessage::ArtifactAnalysis(analysis) => Some((
                "assistant".to_string(),
                "ok".to_string(),
                analysis.text.clone(),
            )),
            _ => None,
        },
        Payload::ToolResult {
            tool_name,
            success,
            output_preview,
            error_preview,
            ..
        } => {
            let (text, status) = if *success {
                (output_preview.clone(), "ok")
            } else {
                (
                    error_preview.clone().or_else(|| output_preview.clone()),
                    "error",
                )
            };
            let text = text.unwrap_or_default();
            // Include the tool name so queries like "git push failed" recall
            // the failed call even when the error text omits it.
            let body = if text.trim().is_empty() {
                tool_name.clone()
            } else {
                format!("{tool_name} {text}")
            };
            Some(("tool".to_string(), status.to_string(), body))
        }
        Payload::AbilityCompleted {
            ability_name,
            success,
            final_output,
            ..
        } => Some((
            "assistant".to_string(),
            if *success { "ok" } else { "error" }.to_string(),
            format!("{ability_name} {final_output}"),
        )),
        Payload::DelegationCompleted {
            target_agent_name,
            success,
            final_output,
            ..
        } => Some((
            "assistant".to_string(),
            if *success { "ok" } else { "error" }.to_string(),
            format!("{target_agent_name} {final_output}"),
        )),
        Payload::TurnCompleted { final_output } => Some((
            "assistant".to_string(),
            "ok".to_string(),
            final_output.clone(),
        )),
        Payload::TurnInterrupted { reason } => Some((
            "system".to_string(),
            "interrupted".to_string(),
            reason.clone(),
        )),
        Payload::SessionFailed { code, summary } => Some((
            "system".to_string(),
            "error".to_string(),
            format!("{code}: {summary}"),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::Utc;
    use nenjo_sessions::{
        CheckpointStore, ExecutionPhase, SessionCheckpointUpdate, SessionKind, SessionLeaseRequest,
        SessionOwnerKind, SessionRecord, SessionRefs, SessionRuntime, SessionRuntimeEvent,
        SessionStatus, SessionStore, SessionSummary, SessionTranscriptAppend,
        SessionTranscriptEventPayload, SessionTransition, SessionUpsert, TokenUsage, TraceEvent,
        TracePhase, TranscriptQuery, TranscriptState, WorktreeSnapshot,
    };
    use tempfile::tempdir;
    use uuid::Uuid;

    use super::{FileSessionRuntime, SessionRecoveryHandler};
    use crate::local_runtime::FileSessionStores;

    fn test_record(session_id: Uuid, status: SessionStatus) -> SessionRecord {
        let now = Utc::now();
        SessionRecord {
            session_id,
            kind: SessionKind::Task,
            status,
            project: None,
            agent: None,
            task_id: Some(session_id),
            routine: None,
            execution_run_id: None,
            parent_session_id: None,
            version: 0,
            refs: SessionRefs {
                transcript_ref: Some(format!("transcripts/{session_id}.jsonl")),
                trace_ref: None,
                checkpoint_ref: Some(format!("checkpoints/{session_id}.jsonl")),
                memory_namespace: Some("agent_tester_core".to_string()),
            },
            lease: Default::default(),
            domain: None,
            summary: SessionSummary::default(),
            metadata: serde_json::Value::Null,
            created_at: now,
            updated_at: now,
            completed_at: None,
        }
    }

    fn lease_request(session_id: Uuid, worker_id: &str) -> SessionLeaseRequest {
        SessionLeaseRequest {
            session_id,
            worker_id: worker_id.to_string(),
            owner_kind: SessionOwnerKind::Chat,
            ttl: Duration::from_secs(30),
        }
    }

    fn trace_event(session_id: Uuid) -> SessionRuntimeEvent {
        SessionRuntimeEvent::Trace(TraceEvent {
            session_id,
            turn_id: None,
            recorded_at: Utc::now(),
            phase: TracePhase::Completed,
            agent_id: None,
            agent_name: None,
            tool_name: None,
            parent_tool_name: None,
            parent_operation_id: None,
            ability_name: None,
            target_agent_id: None,
            target_agent_name: None,
            success: Some(true),
            usage: TokenUsage::default(),
            preview: Some("done".to_string()),
            task_input: None,
            final_output: Some("done".to_string()),
            tool_args: None,
            error_preview: None,
            metadata: serde_json::Value::Null,
        })
    }

    #[tokio::test]
    async fn acquire_session_lease_rejects_different_active_worker() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();

        runtime
            .acquire_session_lease(lease_request(session_id, "worker-a"))
            .await
            .unwrap();

        let error = runtime
            .acquire_session_lease(lease_request(session_id, "worker-b"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("already leased by worker"));

        runtime
            .acquire_session_lease(lease_request(session_id, "worker-a"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn record_batch_rejects_events_outside_lease_session() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();
        let other_session_id = Uuid::new_v4();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "worker-a"))
            .await
            .unwrap();

        let error = runtime
            .record_batch(&grant, vec![trace_event(other_session_id)])
            .await
            .unwrap_err();

        assert!(error.to_string().contains("different session"));
    }

    #[tokio::test]
    async fn best_effort_events_preserve_enqueue_order() {
        use crate::session::{HarnessSessions, SessionEventWriter};

        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let runtime = std::sync::Arc::new(FileSessionRuntime::with_host(stores, "test"));
        let writer = SessionEventWriter::spawn(runtime.clone());
        let sessions = HarnessSessions::new(runtime.clone(), writer);
        let session_id = Uuid::new_v4();

        let grant = sessions
            .acquire_lease(session_id, "harness", SessionOwnerKind::Task)
            .await
            .unwrap();
        sessions
            .record_events_and_wait(
                grant.clone(),
                vec![SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                    session_id,
                    kind: SessionKind::Task,
                    status: SessionStatus::Active,
                    agent: Some("tester".to_string()),
                    project: Some("core".to_string()),
                    task_id: Some(session_id),
                    routine: None,
                    execution_run_id: Some(Uuid::new_v4()),
                    parent_session_id: None,
                    lease: None,
                    memory_namespace: None,
                    refs: SessionRefs::default(),
                    metadata: serde_json::Value::Null,
                })],
            )
            .await
            .unwrap();

        for index in 0..20 {
            sessions.record_events_best_effort(
                session_id,
                SessionOwnerKind::Task,
                vec![SessionRuntimeEvent::TranscriptAppend(
                    SessionTranscriptAppend {
                        session_id,
                        turn_id: None,
                        payload: SessionTranscriptEventPayload::TurnCompleted {
                            final_output: index.to_string(),
                        },
                        transcript_state: TranscriptState::Clean,
                    },
                )],
            );
        }

        // A granted empty batch is queued behind every best-effort batch, so
        // awaiting it drains the ordered writer.
        sessions
            .record_events_and_wait(grant.clone(), Vec::new())
            .await
            .unwrap();
        sessions.release_lease(grant).await.unwrap();

        let events = runtime
            .read_transcript(
                session_id,
                TranscriptQuery {
                    after_seq: None,
                    limit: None,
                },
            )
            .await
            .unwrap();
        let outputs: Vec<String> = events
            .iter()
            .filter_map(|event| match &event.payload {
                SessionTranscriptEventPayload::TurnCompleted { final_output } => {
                    Some(final_output.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            outputs,
            (0..20).map(|index| index.to_string()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn terminal_failure_records_reason_and_transcript_event() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "test"))
            .await
            .unwrap();
        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                    session_id,
                    kind: SessionKind::Task,
                    status: SessionStatus::Active,
                    agent: Some("tester".to_string()),
                    project: Some("core".to_string()),
                    task_id: Some(session_id),
                    routine: None,
                    execution_run_id: Some(Uuid::new_v4()),
                    parent_session_id: None,
                    lease: None,
                    memory_namespace: None,
                    refs: SessionRefs::default(),
                    metadata: serde_json::Value::Null,
                })],
            )
            .await
            .unwrap();
        runtime
            .record_batch(
                &grant,
                crate::task_session::session_failed_events(
                    session_id,
                    nenjo_events::TaskTerminalReason::ModelProviderError,
                    "provider returned 500",
                ),
            )
            .await
            .unwrap();

        let record = runtime.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(record.status, SessionStatus::Failed);
        assert_eq!(
            record.summary.last_error_code.as_deref(),
            Some("model_provider_error")
        );
        assert_eq!(
            record.summary.last_error_summary.as_deref(),
            Some("provider returned 500")
        );
        assert!(record.completed_at.is_some());

        let events = runtime
            .read_transcript(
                session_id,
                TranscriptQuery {
                    after_seq: None,
                    limit: None,
                },
            )
            .await
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            &event.payload,
            SessionTranscriptEventPayload::SessionFailed { code, .. }
                if code == "model_provider_error"
        )));
        runtime.release_session_lease(grant).await.unwrap();
    }

    #[tokio::test]
    async fn completed_session_clears_stale_error_summary() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "test"))
            .await
            .unwrap();
        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                    session_id,
                    kind: SessionKind::Chat,
                    status: SessionStatus::Active,
                    agent: None,
                    project: None,
                    task_id: None,
                    routine: None,
                    execution_run_id: None,
                    parent_session_id: None,
                    lease: None,
                    memory_namespace: None,
                    refs: SessionRefs::default(),
                    metadata: serde_json::Value::Null,
                })],
            )
            .await
            .unwrap();
        runtime
            .record_batch(
                &grant,
                crate::task_session::session_failed_events(
                    session_id,
                    nenjo_events::TaskTerminalReason::QueueTimeout,
                    "root executions: queue deadline exceeded after 300 seconds",
                ),
            )
            .await
            .unwrap();
        let record = runtime.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(record.status, SessionStatus::Failed);
        assert!(record.summary.last_error_summary.is_some());

        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::Transition(SessionTransition {
                    session_id,
                    worker_id: "harness".to_string(),
                    phase: None,
                    status: SessionStatus::Completed,
                })],
            )
            .await
            .unwrap();
        let record = runtime.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(record.status, SessionStatus::Completed);
        assert!(record.summary.last_error_code.is_none());
        assert!(record.summary.last_error_summary.is_none());

        runtime
            .record_batch(
                &grant,
                crate::task_session::session_failed_events(
                    session_id,
                    nenjo_events::TaskTerminalReason::ModelProviderError,
                    "provider returned 500",
                ),
            )
            .await
            .unwrap();
        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::Terminal(
                    nenjo_sessions::SessionTerminal {
                        session_id,
                        status: SessionStatus::Completed,
                        reason_code: "completed".to_string(),
                        reason_summary: "ok".to_string(),
                    },
                )],
            )
            .await
            .unwrap();
        let record = runtime.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(record.status, SessionStatus::Completed);
        assert!(record.summary.last_error_summary.is_none());
        runtime.release_session_lease(grant).await.unwrap();
    }

    #[tokio::test]
    async fn pending_session_clears_stale_error_summary() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "test"))
            .await
            .unwrap();
        let upsert = |status| {
            SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                session_id,
                kind: SessionKind::Chat,
                status,
                agent: None,
                project: None,
                task_id: None,
                routine: None,
                execution_run_id: None,
                parent_session_id: None,
                lease: None,
                memory_namespace: None,
                refs: SessionRefs::default(),
                metadata: serde_json::Value::Null,
            })
        };

        runtime
            .record_batch(&grant, vec![upsert(SessionStatus::Active)])
            .await
            .unwrap();
        runtime
            .record_batch(
                &grant,
                crate::task_session::session_failed_events(
                    session_id,
                    nenjo_events::TaskTerminalReason::QueueTimeout,
                    "root executions: queue deadline exceeded after 300 seconds",
                ),
            )
            .await
            .unwrap();
        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::Transition(SessionTransition {
                    session_id,
                    worker_id: "harness".to_string(),
                    phase: None,
                    status: SessionStatus::Pending,
                })],
            )
            .await
            .unwrap();
        let record = runtime.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(record.status, SessionStatus::Pending);
        assert!(record.summary.last_error_code.is_none());
        assert!(record.summary.last_error_summary.is_none());
        assert!(record.lease.lease_token.is_none());

        runtime
            .record_batch(
                &grant,
                crate::task_session::session_failed_events(
                    session_id,
                    nenjo_events::TaskTerminalReason::ModelProviderError,
                    "provider returned 500",
                ),
            )
            .await
            .unwrap();
        runtime
            .record_batch(&grant, vec![upsert(SessionStatus::Pending)])
            .await
            .unwrap();
        let record = runtime.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(record.status, SessionStatus::Pending);
        assert!(record.summary.last_error_code.is_none());
        assert!(record.summary.last_error_summary.is_none());
        assert!(record.lease.lease_token.is_none());

        runtime.release_session_lease(grant).await.unwrap();
    }

    #[tokio::test]
    async fn session_upsert_emits_started_and_duplicate_upsert_is_idempotent() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "test"))
            .await
            .unwrap();
        let upsert = SessionUpsert {
            session_id,
            kind: SessionKind::Task,
            status: SessionStatus::Active,
            agent: Some("tester".to_string()),
            project: Some("core".to_string()),
            task_id: Some(session_id),
            routine: None,
            execution_run_id: None,
            parent_session_id: None,
            lease: None,
            memory_namespace: None,
            refs: SessionRefs::default(),
            metadata: serde_json::json!({ "title": "Investigate checkout failures" }),
        };
        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::SessionUpsert(upsert.clone())],
            )
            .await
            .unwrap();
        let events = runtime
            .read_transcript(
                session_id,
                TranscriptQuery {
                    after_seq: None,
                    limit: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            events.first().map(|event| &event.payload),
            Some(SessionTranscriptEventPayload::SessionStarted { .. })
        ));
        assert_eq!(
            runtime
                .get_session(session_id)
                .await
                .unwrap()
                .unwrap()
                .summary
                .title
                .as_deref(),
            Some("Investigate checkout failures")
        );

        runtime
            .record_batch(&grant, vec![SessionRuntimeEvent::SessionUpsert(upsert)])
            .await
            .unwrap();
        let events = runtime
            .read_transcript(
                session_id,
                TranscriptQuery {
                    after_seq: None,
                    limit: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    &event.payload,
                    SessionTranscriptEventPayload::SessionStarted { .. }
                ))
                .count(),
            1
        );
        assert_eq!(runtime.list_sessions().await.unwrap().len(), 1);
        runtime.release_session_lease(grant).await.unwrap();
    }

    #[tokio::test]
    async fn record_batch_fails_fast_when_session_write_lock_is_busy() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();
        let _guard = runtime.record_guard(session_id).await;
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "worker-a"))
            .await
            .unwrap();

        let error = runtime
            .record_batch(&grant, vec![trace_event(session_id)])
            .await
            .unwrap_err();

        assert!(error.to_string().contains("lock is busy"));
    }

    #[tokio::test]
    async fn session_writes_preserve_existing_lease_grant() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "worker-a"))
            .await
            .unwrap();

        runtime
            .record_batch(
                &grant,
                vec![
                    SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                        session_id,
                        kind: SessionKind::Task,
                        status: SessionStatus::Active,
                        agent: Some("tester".to_string()),
                        project: Some("core".to_string()),
                        task_id: Some(session_id),
                        routine: None,
                        execution_run_id: Some(Uuid::new_v4()),
                        parent_session_id: None,
                        lease: None,
                        memory_namespace: None,
                        refs: SessionRefs::default(),
                        metadata: serde_json::Value::Null,
                    }),
                    SessionRuntimeEvent::Transition(SessionTransition {
                        session_id,
                        worker_id: "worker-a".to_string(),
                        phase: Some(ExecutionPhase::CallingModel),
                        status: SessionStatus::Active,
                    }),
                ],
            )
            .await
            .unwrap();

        assert!(
            runtime
                .renew_session_lease(&grant, Duration::from_secs(30))
                .await
                .unwrap()
        );
        let record = records.get(session_id).unwrap().unwrap();
        assert_eq!(record.lease.lease_token, Some(grant.lease_token));
    }

    #[tokio::test]
    async fn checkpoint_updates_advance_sequence_and_preserve_worktree() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let checkpoints = stores.checkpoints.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();

        records
            .put(&test_record(session_id, SessionStatus::Active))
            .unwrap();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "worker-a"))
            .await
            .unwrap();

        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::CheckpointUpdate(
                    SessionCheckpointUpdate {
                        session_id,
                        phase: ExecutionPhase::Preparing,
                        active_tool_name: nenjo_sessions::CheckpointPatch::Preserve,
                        worktree: nenjo_sessions::CheckpointPatch::Preserve,
                        state: nenjo_sessions::CheckpointPatch::Preserve,
                    },
                )],
            )
            .await
            .unwrap();

        let worktree = WorktreeSnapshot {
            repo_dir: "/repo".to_string(),
            work_dir: "/repo/worktree".to_string(),
            branch: "feature/test".to_string(),
            target_branch: Some("main".to_string()),
        };
        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::CheckpointUpdate(
                    SessionCheckpointUpdate {
                        session_id,
                        phase: ExecutionPhase::Finalizing,
                        active_tool_name: nenjo_sessions::CheckpointPatch::Preserve,
                        worktree: nenjo_sessions::CheckpointPatch::Replace(worktree.clone()),
                        state: nenjo_sessions::CheckpointPatch::Preserve,
                    },
                )],
            )
            .await
            .unwrap();

        let checkpoint = checkpoints
            .load_latest(session_id, Default::default())
            .await
            .unwrap()
            .expect("checkpoint should exist");
        assert_eq!(checkpoint.seq, 2);
        assert_eq!(checkpoint.current_phase, Some(ExecutionPhase::Finalizing));
        assert_eq!(checkpoint.worktree.unwrap().branch, worktree.branch);

        let record = records.get(session_id).unwrap().unwrap();
        assert_eq!(record.summary.last_checkpoint_seq, 2);
    }

    #[tokio::test]
    async fn transition_session_updates_phase_and_terminal_status() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let checkpoints = stores.checkpoints.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();

        records
            .put(&test_record(session_id, SessionStatus::Active))
            .unwrap();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "test"))
            .await
            .unwrap();

        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::Transition(SessionTransition {
                    session_id,
                    status: SessionStatus::Cancelled,
                    worker_id: "test".to_string(),
                    phase: Some(ExecutionPhase::Waiting),
                })],
            )
            .await
            .unwrap();

        let record = records.get(session_id).unwrap().unwrap();
        assert_eq!(record.status, SessionStatus::Cancelled);
        assert!(record.completed_at.is_some());
        assert!(record.lease.lease_token.is_none());

        let checkpoint = checkpoints
            .load_latest(session_id, Default::default())
            .await
            .unwrap()
            .expect("checkpoint should exist");
        assert_eq!(checkpoint.current_phase, Some(ExecutionPhase::Waiting));
    }

    #[tokio::test]
    async fn recover_reconcilable_sessions_moves_task_to_waiting() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let checkpoints = stores.checkpoints.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();

        records
            .put(&test_record(session_id, SessionStatus::Active))
            .unwrap();
        checkpoints
            .save(nenjo_sessions::SessionCheckpoint {
                session_id,
                seq: 1,
                saved_at: Utc::now(),
                current_phase: Some(ExecutionPhase::ExecutingTools),
                active_tool_name: None,
                worktree: None,
                state: None,
            })
            .await
            .unwrap();

        struct NoopRecovery;
        #[async_trait::async_trait]
        impl SessionRecoveryHandler for NoopRecovery {}

        runtime
            .recover_reconcilable_sessions(&NoopRecovery)
            .await
            .unwrap();

        let updated = records.get(session_id).unwrap().unwrap();
        assert_eq!(updated.status, SessionStatus::Waiting);
        assert_eq!(
            updated.summary.last_progress_message.as_deref(),
            Some("recoverable from tool execution checkpoint")
        );
        assert!(updated.completed_at.is_none());
    }

    #[tokio::test]
    async fn transcript_events_persist_and_read_back() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();

        records
            .put(&test_record(session_id, SessionStatus::Active))
            .unwrap();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "test"))
            .await
            .unwrap();

        runtime
            .record_batch(
                &grant,
                vec![
                    SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                        session_id,
                        turn_id: None,
                        payload: SessionTranscriptEventPayload::ConversationMessage {
                            message: nenjo_models::ConversationMessage::user("first"),
                        },
                        transcript_state: TranscriptState::MidTurn,
                    }),
                    SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                        session_id,
                        turn_id: None,
                        payload: SessionTranscriptEventPayload::ConversationMessage {
                            message: nenjo_models::ConversationMessage::assistant("second"),
                        },
                        transcript_state: TranscriptState::Clean,
                    }),
                ],
            )
            .await
            .unwrap();

        let events = runtime
            .read_transcript(session_id, TranscriptQuery::default())
            .await
            .unwrap();
        assert_eq!(events.len(), 2);

        let record = records.get(session_id).unwrap().unwrap();
        assert_eq!(
            record.refs.transcript_ref.as_deref(),
            Some(format!("transcripts/{session_id}.jsonl").as_str())
        );
        assert_eq!(record.summary.last_transcript_seq, 2);
        assert_eq!(record.summary.transcript_state, TranscriptState::Clean);
    }

    #[tokio::test]
    async fn trace_events_create_trace_ref_when_missing() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();

        records
            .put(&test_record(session_id, SessionStatus::Active))
            .unwrap();
        let grant = runtime
            .acquire_session_lease(lease_request(session_id, "test"))
            .await
            .unwrap();

        runtime
            .record_batch(
                &grant,
                vec![SessionRuntimeEvent::Trace(TraceEvent {
                    session_id,
                    turn_id: None,
                    recorded_at: Utc::now(),
                    phase: TracePhase::Completed,
                    agent_id: None,
                    agent_name: None,
                    tool_name: None,
                    parent_tool_name: None,
                    parent_operation_id: None,
                    ability_name: None,
                    target_agent_id: None,
                    target_agent_name: None,
                    success: Some(true),
                    usage: TokenUsage::default(),
                    preview: Some("done".to_string()),
                    task_input: None,
                    final_output: Some("done".to_string()),
                    tool_args: None,
                    error_preview: None,
                    metadata: serde_json::Value::Null,
                })],
            )
            .await
            .unwrap();

        let record = records.get(session_id).unwrap().unwrap();
        assert_eq!(
            record.refs.trace_ref.as_deref(),
            Some(format!("traces/{session_id}.jsonl").as_str())
        );
        assert!(
            dir.path()
                .join("events")
                .join("traces")
                .join(format!("{session_id}.jsonl"))
                .exists()
        );
    }

    #[tokio::test]
    async fn backfills_routine_agent_identity_on_legacy_task_sessions() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let session_id = Uuid::new_v4();
        let mut record = test_record(session_id, SessionStatus::Completed);
        record.routine = Some("pre-open".to_string());
        record.metadata = serde_json::json!({"source": "harness_task"});
        records.put(&record).unwrap();

        assert_eq!(runtime.backfill_task_session_agents().unwrap(), 1);
        assert_eq!(
            records.get(session_id).unwrap().unwrap().agent.as_deref(),
            Some("routine:pre-open")
        );
        assert_eq!(runtime.backfill_task_session_agents().unwrap(), 0);
    }

    #[tokio::test]
    async fn expired_waiting_sessions_become_cancelled_with_parked_timeout() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let expired_id = Uuid::new_v4();
        let recent_id = Uuid::new_v4();
        for (session_id, age) in [
            (expired_id, chrono::Duration::hours(25)),
            (recent_id, chrono::Duration::minutes(5)),
        ] {
            let mut record = test_record(session_id, SessionStatus::Waiting);
            record.updated_at = Utc::now() - age;
            record.summary.last_progress_message =
                Some("recoverable from persisted session state".to_string());
            records.put(&record).unwrap();
        }

        assert_eq!(
            runtime
                .expire_waiting_sessions(Duration::from_secs(24 * 60 * 60))
                .await
                .unwrap(),
            1
        );

        let expired = records.get(expired_id).unwrap().unwrap();
        assert_eq!(expired.status, SessionStatus::Cancelled);
        assert!(expired.completed_at.is_some());
        assert_eq!(
            expired.summary.last_error_code.as_deref(),
            Some("parked_timeout")
        );
        assert!(
            expired
                .summary
                .last_error_summary
                .as_deref()
                .is_some_and(|summary| summary.contains("parked_timeout"))
        );
        let transcript = runtime
            .read_transcript(expired_id, TranscriptQuery::default())
            .await
            .unwrap();
        assert!(matches!(
            transcript.last().map(|event| &event.payload),
            Some(SessionTranscriptEventPayload::TurnInterrupted { .. })
        ));
        assert_eq!(
            records.get(recent_id).unwrap().unwrap().status,
            SessionStatus::Waiting
        );
    }

    #[tokio::test]
    async fn expired_pending_sessions_become_cancelled_with_parked_timeout() {
        let dir = tempdir().unwrap();
        let stores = FileSessionStores::new(dir.path());
        let records = stores.records.clone();
        let runtime = FileSessionRuntime::with_host(stores, "test");
        let expired_id = Uuid::new_v4();
        let recent_id = Uuid::new_v4();
        for (session_id, age) in [
            (expired_id, chrono::Duration::hours(25)),
            (recent_id, chrono::Duration::minutes(5)),
        ] {
            let mut record = test_record(session_id, SessionStatus::Pending);
            record.updated_at = Utc::now() - age;
            records.put(&record).unwrap();
        }

        assert_eq!(
            runtime
                .expire_waiting_sessions(Duration::from_secs(24 * 60 * 60))
                .await
                .unwrap(),
            1
        );

        let expired = records.get(expired_id).unwrap().unwrap();
        assert_eq!(expired.status, SessionStatus::Cancelled);
        assert!(expired.completed_at.is_some());
        assert_eq!(
            expired.summary.last_error_code.as_deref(),
            Some("parked_timeout")
        );
        assert!(
            expired
                .summary
                .last_error_summary
                .as_deref()
                .is_some_and(|summary| summary.contains("pending session expired"))
        );
        let transcript = runtime
            .read_transcript(expired_id, TranscriptQuery::default())
            .await
            .unwrap();
        assert!(matches!(
            transcript.last().map(|event| &event.payload),
            Some(SessionTranscriptEventPayload::TurnInterrupted { .. })
        ));
        assert_eq!(
            records.get(recent_id).unwrap().unwrap().status,
            SessionStatus::Pending
        );
    }
}
