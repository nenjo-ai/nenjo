use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use nenjo_models::{ConversationMessage, RuntimeContextAuthority, RuntimeContextScope};
use nenjo_sessions::{
    ChatSessionUpsert, CheckpointQuery, DomainSessionUpsert, SessionCheckpoint,
    SessionCheckpointUpdate, SessionKind, SessionLeaseGrant, SessionLeaseRequest, SessionOwnerKind,
    SessionRecord, SessionRefs, SessionRuntime, SessionRuntimeEvent, SessionTranscriptAppend,
    SessionTranscriptEvent, SessionTranscriptEventPayload, SessionTranscriptRecord,
    SessionTransition, SessionUpsert, SessionWriteOutcome, TaskSessionUpsert, TokenUsage,
    TraceEvent, TracePhase, TranscriptQuery,
};
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

use crate::{HarnessError, Result};

const PREVIEW_CHAR_LIMIT: usize = 2_000;

/// Compatibility alias for older harness builders.
pub type SessionEventLocks = Arc<DashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>;

enum SessionEventTarget {
    Granted(SessionLeaseGrant),
    BestEffort {
        session_id: Uuid,
        owner_kind: SessionOwnerKind,
    },
}

impl SessionEventTarget {
    fn session_id(&self) -> Uuid {
        match self {
            Self::Granted(grant) => grant.session_id,
            Self::BestEffort { session_id, .. } => *session_id,
        }
    }
}

struct SessionEventBatch {
    target: SessionEventTarget,
    events: Vec<SessionRuntimeEvent>,
    ack: Option<oneshot::Sender<std::result::Result<SessionWriteOutcome, String>>>,
}

/// Handle for the harness-owned session event writer task.
#[derive(Clone)]
pub(crate) struct SessionEventWriter {
    tx: mpsc::UnboundedSender<SessionEventBatch>,
}

impl SessionEventWriter {
    pub(crate) fn spawn<Runtime>(runtime: Arc<Runtime>) -> Self
    where
        Runtime: SessionRuntime + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<SessionEventBatch>();

        tokio::spawn(async move {
            while let Some(batch) = rx.recv().await {
                let session_id = batch.target.session_id();
                let outcome = match batch.target {
                    SessionEventTarget::Granted(grant) => {
                        if batch.events.is_empty() {
                            Ok(SessionWriteOutcome { applied: 0 })
                        } else {
                            runtime
                                .record_batch(&grant, batch.events)
                                .await
                                .map_err(|error| error.to_string())
                        }
                    }
                    SessionEventTarget::BestEffort {
                        session_id,
                        owner_kind,
                    } => {
                        let request = SessionLeaseRequest {
                            session_id,
                            worker_id: "harness".to_string(),
                            owner_kind,
                            ttl: Duration::from_secs(120),
                        };
                        match runtime.acquire_session_lease(request).await {
                            Ok(grant) => {
                                let outcome = if batch.events.is_empty() {
                                    Ok(SessionWriteOutcome { applied: 0 })
                                } else {
                                    runtime
                                        .record_batch(&grant, batch.events)
                                        .await
                                        .map_err(|error| error.to_string())
                                };
                                if let Err(error) = runtime.release_session_lease(grant).await {
                                    warn!(
                                        error = %error,
                                        session_id = %session_id,
                                        "Failed to release best-effort session lease"
                                    );
                                }
                                outcome
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };

                if let Err(error) = &outcome {
                    warn!(
                        error,
                        session_id = %session_id,
                        "Failed to record session event batch"
                    );
                }
                if let Some(ack) = batch.ack {
                    let _ = ack.send(outcome);
                }
            }
        });

        Self { tx }
    }

    pub(crate) fn record_events(&self, grant: SessionLeaseGrant, events: Vec<SessionRuntimeEvent>) {
        if events.is_empty() {
            return;
        }

        let session_id = grant.session_id;
        if self
            .tx
            .send(SessionEventBatch {
                target: SessionEventTarget::Granted(grant),
                events,
                ack: None,
            })
            .is_err()
        {
            warn!(
                session_id = %session_id,
                "Failed to enqueue session events because the writer task stopped"
            );
        }
    }

    /// Enqueue a best-effort batch behind every batch already queued.
    ///
    /// The writer task acquires the lease itself, so per-session event order
    /// follows enqueue order instead of racing spawned lease acquisitions.
    pub(crate) fn record_events_best_effort(
        &self,
        session_id: Uuid,
        owner_kind: SessionOwnerKind,
        events: Vec<SessionRuntimeEvent>,
    ) {
        if events.is_empty() {
            return;
        }
        if self
            .tx
            .send(SessionEventBatch {
                target: SessionEventTarget::BestEffort {
                    session_id,
                    owner_kind,
                },
                events,
                ack: None,
            })
            .is_err()
        {
            warn!(
                session_id = %session_id,
                "Failed to enqueue best-effort session events because the writer task stopped"
            );
        }
    }

    pub(crate) async fn record_events_and_wait(
        &self,
        grant: SessionLeaseGrant,
        events: Vec<SessionRuntimeEvent>,
    ) -> Result<SessionWriteOutcome> {
        let session_id = grant.session_id;
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .tx
            .send(SessionEventBatch {
                target: SessionEventTarget::Granted(grant),
                events,
                ack: Some(ack_tx),
            })
            .is_err()
        {
            warn!(
                session_id = %session_id,
                "Failed to enqueue session events because the writer task stopped"
            );
            return Err(HarnessError::session_runtime(anyhow::anyhow!(
                "session event writer stopped"
            )));
        }

        ack_rx
            .await
            .map_err(|_| {
                HarnessError::session_runtime(anyhow::anyhow!("session event writer stopped"))
            })?
            .map_err(|error| HarnessError::session_runtime(anyhow::anyhow!(error)))
    }
}

/// Facade around the configured session runtime and queued event writer.
pub struct HarnessSessions<Runtime>
where
    Runtime: SessionRuntime,
{
    runtime: Arc<Runtime>,
    event_writer: SessionEventWriter,
}

impl<Runtime> Clone for HarnessSessions<Runtime>
where
    Runtime: SessionRuntime,
{
    fn clone(&self) -> Self {
        Self {
            runtime: self.runtime.clone(),
            event_writer: self.event_writer.clone(),
        }
    }
}

impl<Runtime> HarnessSessions<Runtime>
where
    Runtime: SessionRuntime,
{
    pub(crate) fn new(runtime: Arc<Runtime>, event_writer: SessionEventWriter) -> Self {
        Self {
            runtime,
            event_writer,
        }
    }

    pub async fn acquire_lease(
        &self,
        session_id: Uuid,
        worker_id: impl Into<String>,
        owner_kind: SessionOwnerKind,
    ) -> Result<SessionLeaseGrant> {
        self.runtime
            .acquire_session_lease(SessionLeaseRequest {
                session_id,
                worker_id: worker_id.into(),
                owner_kind,
                ttl: Duration::from_secs(120),
            })
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub async fn release_lease(&self, grant: SessionLeaseGrant) -> Result<()> {
        self.runtime
            .release_session_lease(grant)
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub async fn renew_lease(&self, grant: &SessionLeaseGrant) -> Result<bool> {
        self.runtime
            .renew_session_lease(grant, Duration::from_secs(120))
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub fn spawn_lease_renewer(&self, grant: SessionLeaseGrant) -> CancellationToken
    where
        Runtime: 'static,
    {
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let sessions = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {
                        match sessions.renew_lease(&grant).await {
                            Ok(true) => {}
                            Ok(false) => {
                                warn!(
                                    session_id = %grant.session_id,
                                    worker_id = %grant.worker_id,
                                    lease_token = %grant.lease_token,
                                    "Session lease renewal lost ownership"
                                );
                                break;
                            }
                            Err(error) => {
                                warn!(
                                    error = %error,
                                    session_id = %grant.session_id,
                                    worker_id = %grant.worker_id,
                                    lease_token = %grant.lease_token,
                                    "Failed to renew session lease"
                                );
                                break;
                            }
                        }
                    }
                }
            }
        });
        cancel
    }

    pub async fn record_batch(
        &self,
        grant: &SessionLeaseGrant,
        events: Vec<SessionRuntimeEvent>,
    ) -> Result<SessionWriteOutcome> {
        self.runtime
            .record_batch(grant, events)
            .await
            .map_err(HarnessError::session_runtime)
    }

    /// Record a human-readable session title.
    ///
    /// Returns whether the runtime applied the title. Failures are logged and
    /// swallowed: a missing local title must never fail the chat turn.
    pub async fn set_title(&self, session_id: Uuid, title: &str) -> bool {
        match self.runtime.set_session_title(session_id, title).await {
            Ok(applied) => applied,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    session_id = %session_id,
                    "Failed to persist session title"
                );
                false
            }
        }
    }

    pub async fn record(&self, event: SessionRuntimeEvent) -> Result<()> {
        let session_id = event.session_id();
        let grant = self
            .acquire_lease(session_id, "harness", SessionOwnerKind::Chat)
            .await?;
        let result = self.record_batch(&grant, vec![event]).await;
        let release_result = self.release_lease(grant).await;
        result?;
        release_result?;
        Ok(())
    }

    pub async fn get(&self, session_id: Uuid) -> Result<Option<SessionRecord>> {
        self.runtime
            .get_session(session_id)
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub async fn list(&self) -> Result<Vec<SessionRecord>> {
        self.runtime
            .list_sessions()
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub async fn delete(&self, session_id: Uuid) -> Result<()> {
        self.runtime
            .delete_session(session_id)
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub async fn read_transcript(
        &self,
        session_id: Uuid,
        query: TranscriptQuery,
    ) -> Result<Vec<SessionTranscriptEvent>> {
        self.runtime
            .read_transcript(session_id, query)
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub async fn append_transcript(
        &self,
        append: SessionTranscriptAppend,
    ) -> Result<Option<SessionTranscriptEvent>> {
        let session_id = append.session_id;
        let grant = self
            .acquire_lease(session_id, "harness", SessionOwnerKind::Chat)
            .await?;
        let result = self
            .record_batch(&grant, vec![SessionRuntimeEvent::TranscriptAppend(append)])
            .await;
        let release_result = self.release_lease(grant).await;
        result?;
        release_result?;
        Ok(None)
    }

    pub async fn latest_checkpoint(
        &self,
        session_id: Uuid,
        query: CheckpointQuery,
    ) -> Result<Option<SessionCheckpoint>> {
        self.runtime
            .load_latest_checkpoint(session_id, query)
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub async fn update_checkpoint(&self, update: SessionCheckpointUpdate) -> Result<bool> {
        let session_id = update.session_id;
        let grant = self
            .acquire_lease(session_id, "harness", SessionOwnerKind::Task)
            .await?;
        let result = self
            .record_batch(&grant, vec![SessionRuntimeEvent::CheckpointUpdate(update)])
            .await;
        let release_result = self.release_lease(grant).await;
        result?;
        release_result?;
        Ok(true)
    }

    pub async fn transition(&self, transition: SessionTransition) -> Result<bool> {
        let session_id = transition.session_id;
        let grant = self
            .acquire_lease(session_id, "harness", SessionOwnerKind::Task)
            .await?;
        let result = self
            .record_batch(&grant, vec![SessionRuntimeEvent::Transition(transition)])
            .await;
        let release_result = self.release_lease(grant).await;
        result?;
        release_result?;
        Ok(true)
    }

    pub async fn upsert_chat(&self, upsert: ChatSessionUpsert) -> Result<bool> {
        let session_id = upsert.session_id;
        let grant = self
            .acquire_lease(session_id, "harness", SessionOwnerKind::Chat)
            .await?;
        let result = self
            .record_batch(&grant, vec![chat_session_upsert_event(upsert)])
            .await;
        let release_result = self.release_lease(grant).await;
        result?;
        release_result?;
        Ok(true)
    }

    pub async fn upsert_task(&self, upsert: TaskSessionUpsert) -> Result<bool> {
        let session_id = upsert.session_id;
        let grant = self
            .acquire_lease(session_id, "harness", SessionOwnerKind::Task)
            .await?;
        let result = self
            .record_batch(&grant, vec![task_session_upsert_event(upsert)])
            .await;
        let release_result = self.release_lease(grant).await;
        result?;
        release_result?;
        Ok(true)
    }

    pub async fn upsert_domain(&self, upsert: DomainSessionUpsert) -> Result<bool> {
        let session_id = upsert.session_id;
        let grant = self
            .acquire_lease(session_id, "harness", SessionOwnerKind::Domain)
            .await?;
        let result = self
            .record_batch(&grant, vec![SessionRuntimeEvent::DomainUpsert(upsert)])
            .await;
        let release_result = self.release_lease(grant).await;
        result?;
        release_result?;
        Ok(true)
    }

    pub async fn memory_namespace(&self, session_id: Uuid) -> Result<Option<String>> {
        self.runtime
            .session_memory_namespace(session_id)
            .await
            .map_err(HarnessError::session_runtime)
    }

    pub fn record_events(&self, grant: SessionLeaseGrant, events: Vec<SessionRuntimeEvent>) {
        self.event_writer.record_events(grant, events);
    }

    pub async fn record_events_and_wait(
        &self,
        grant: SessionLeaseGrant,
        events: Vec<SessionRuntimeEvent>,
    ) -> Result<SessionWriteOutcome> {
        self.event_writer
            .record_events_and_wait(grant, events)
            .await
    }

    pub async fn flush_events(&self, grant: SessionLeaseGrant) -> Result<()> {
        self.record_events_and_wait(grant, Vec::new()).await?;
        Ok(())
    }

    pub fn record_events_best_effort(
        &self,
        session_id: Uuid,
        owner_kind: SessionOwnerKind,
        events: Vec<SessionRuntimeEvent>,
    ) {
        self.event_writer
            .record_events_best_effort(session_id, owner_kind, events);
    }
}

pub fn chat_session_upsert_event(upsert: ChatSessionUpsert) -> SessionRuntimeEvent {
    SessionRuntimeEvent::SessionUpsert(SessionUpsert {
        session_id: upsert.session_id,
        kind: SessionKind::Chat,
        status: upsert.status,
        agent: Some(upsert.agent),
        project: upsert.project,
        task_id: None,
        routine: None,
        execution_run_id: None,
        parent_session_id: None,
        lease: None,
        memory_namespace: upsert.memory_namespace.clone(),
        refs: SessionRefs {
            memory_namespace: upsert.memory_namespace,
            ..Default::default()
        },
        metadata: upsert.metadata,
    })
}

pub fn task_session_upsert_event(upsert: TaskSessionUpsert) -> SessionRuntimeEvent {
    SessionRuntimeEvent::SessionUpsert(SessionUpsert {
        session_id: upsert.session_id,
        kind: SessionKind::Task,
        status: upsert.status,
        agent: upsert.agent,
        project: upsert.project,
        task_id: Some(upsert.task_id),
        routine: upsert.routine,
        execution_run_id: Some(upsert.execution_run_id),
        parent_session_id: None,
        lease: None,
        memory_namespace: upsert.memory_namespace.clone(),
        refs: SessionRefs {
            memory_namespace: upsert.memory_namespace,
            ..Default::default()
        },
        metadata: upsert.metadata,
    })
}

fn domain_activated_to_message(domain_command: &str, domain_name: &str) -> ConversationMessage {
    ConversationMessage::developer(format!(
        "Domain activated: {domain_command} ({domain_name}). The user explicitly activated this domain at this point in the conversation. Continue with this domain's guidance, capabilities, and permissions active."
    ))
}

fn domain_deactivated_to_message(domain_command: &str, domain_name: &str) -> ConversationMessage {
    ConversationMessage::developer(format!(
        "Domain deactivated: {domain_command} ({domain_name}). The user explicitly exited this domain at this point in the conversation. Continue without this domain's expanded permissions active."
    ))
}

#[derive(Clone)]
struct RuntimeContextSnapshot {
    scope: RuntimeContextScope,
    control: Option<nenjo_models::RuntimeContextMessage>,
    data: Option<nenjo_models::RuntimeContextMessage>,
}

impl RuntimeContextSnapshot {
    fn new(scope: RuntimeContextScope) -> Self {
        Self {
            scope,
            control: None,
            data: None,
        }
    }

    fn insert(&mut self, context: nenjo_models::RuntimeContextMessage) {
        if context.scope() != self.scope {
            return;
        }
        match context.authority() {
            RuntimeContextAuthority::Control => self.control = Some(context),
            RuntimeContextAuthority::Data => self.data = Some(context),
        }
    }

    fn messages(&self) -> impl Iterator<Item = ConversationMessage> + '_ {
        self.contexts().map(ConversationMessage::runtime_context)
    }

    fn contexts(&self) -> impl Iterator<Item = nenjo_models::RuntimeContextMessage> + '_ {
        self.control.iter().chain(self.data.iter()).cloned()
    }
}

pub(crate) fn canonical_turn_runtime_contexts(
    events: &[SessionTranscriptEvent],
    turn_id: Uuid,
) -> Vec<nenjo_models::RuntimeContextMessage> {
    let mut snapshot = RuntimeContextSnapshot::new(RuntimeContextScope::Turn);
    for event in events {
        if event.turn_id != Some(turn_id) {
            continue;
        }
        if let SessionTranscriptEventPayload::ConversationMessage {
            message: ConversationMessage::RuntimeContext(context),
        } = &event.payload
        {
            snapshot.insert(context.clone());
        }
    }
    snapshot.contexts().collect()
}

pub fn replay_transcript_history(events: &[SessionTranscriptEvent]) -> Vec<ConversationMessage> {
    let mut session_contexts = RuntimeContextSnapshot::new(RuntimeContextScope::Session);
    let mut turn_contexts = HashMap::<Uuid, RuntimeContextSnapshot>::new();
    for event in events {
        match (&event.turn_id, &event.payload) {
            (
                None,
                SessionTranscriptEventPayload::ConversationMessage {
                    message: ConversationMessage::RuntimeContext(context),
                },
            ) if context.scope() == RuntimeContextScope::Session => {
                session_contexts.insert(context.clone());
            }
            (
                Some(turn_id),
                SessionTranscriptEventPayload::ConversationMessage {
                    message: ConversationMessage::RuntimeContext(context),
                },
            ) if context.scope() == RuntimeContextScope::Turn => {
                turn_contexts
                    .entry(*turn_id)
                    .or_insert_with(|| RuntimeContextSnapshot::new(RuntimeContextScope::Turn))
                    .insert(context.clone());
            }
            _ => {}
        }
    }
    let mut inserted_turn_contexts = HashSet::new();
    let mut history = session_contexts.messages().collect::<Vec<_>>();

    for event in events {
        if let SessionTranscriptEventPayload::HistoryCompacted { messages, .. } = &event.payload {
            // A compaction level rewrote the history mid-turn; the carried
            // message list is authoritative from this point on. Replace the
            // accumulated history wholesale so every level (including
            // drops and summaries) survives resume.
            history = messages.clone();
            continue;
        }
        let message = match &event.payload {
            SessionTranscriptEventPayload::ConversationMessage { message } => Some(message.clone()),
            SessionTranscriptEventPayload::DomainActivated {
                domain_command,
                domain_name,
                ..
            } => Some(domain_activated_to_message(domain_command, domain_name)),
            SessionTranscriptEventPayload::DomainDeactivated {
                domain_command,
                domain_name,
                ..
            } => Some(domain_deactivated_to_message(domain_command, domain_name)),
            SessionTranscriptEventPayload::TurnInterrupted { reason } => Some(
                ConversationMessage::developer(format!("Previous turn was interrupted: {reason}")),
            ),
            SessionTranscriptEventPayload::SessionFailed { code, summary } => {
                Some(ConversationMessage::developer(format!(
                    "Previous session failed: {code}: {summary}"
                )))
            }
            _ => None,
        };
        let Some(message) = message else {
            continue;
        };
        if matches!(message, ConversationMessage::RuntimeContext(_)) {
            continue;
        }
        if let Some(turn_id) = event.turn_id
            && inserted_turn_contexts.insert(turn_id)
            && let Some(contexts) = turn_contexts.get(&turn_id)
        {
            history.extend(contexts.messages());
        }
        history.push(message);
    }

    history
}

#[derive(Debug, Clone)]
pub struct TurnEventContext {
    pub session_id: Uuid,
    pub turn_id: Option<Uuid>,
    pub recorded_at: DateTime<Utc>,
    pub agent_id: Option<Uuid>,
    pub agent_name: Option<String>,
}

impl TurnEventContext {
    pub fn new(session_id: Uuid) -> Self {
        Self {
            session_id,
            turn_id: None,
            recorded_at: Utc::now(),
            agent_id: None,
            agent_name: None,
        }
    }
}

pub fn session_runtime_events_from_turn_event(
    context: &TurnEventContext,
    event: &nenjo::TurnEvent,
) -> Vec<SessionRuntimeEvent> {
    let mut events = Vec::new();
    events.extend(
        transcript_payloads_from_turn_event(event)
            .into_iter()
            .map(|payload| {
                let turn_id = match &payload {
                    SessionTranscriptEventPayload::SessionStarted { .. } => None,
                    SessionTranscriptEventPayload::ConversationMessage {
                        message: ConversationMessage::RuntimeContext(runtime_context),
                    } if runtime_context.scope() == RuntimeContextScope::Session => None,
                    SessionTranscriptEventPayload::ConversationMessage { .. }
                    | SessionTranscriptEventPayload::DomainActivated { .. }
                    | SessionTranscriptEventPayload::DomainDeactivated { .. }
                    | SessionTranscriptEventPayload::ToolCalls { .. }
                    | SessionTranscriptEventPayload::ToolResult { .. }
                    | SessionTranscriptEventPayload::AbilityStarted { .. }
                    | SessionTranscriptEventPayload::AbilityCompleted { .. }
                    | SessionTranscriptEventPayload::DelegationStarted { .. }
                    | SessionTranscriptEventPayload::DelegationCompleted { .. }
                    | SessionTranscriptEventPayload::TurnCompleted { .. }
                    | SessionTranscriptEventPayload::TurnInterrupted { .. }
                    | SessionTranscriptEventPayload::SessionFailed { .. }
                    | SessionTranscriptEventPayload::HistoryCompacted { .. } => context.turn_id,
                };
                SessionRuntimeEvent::Transcript(SessionTranscriptRecord {
                    session_id: context.session_id,
                    turn_id,
                    payload,
                })
            }),
    );
    events.extend(
        trace_events_from_turn_event(context, event)
            .into_iter()
            .map(SessionRuntimeEvent::Trace),
    );
    events
}

pub fn transcript_payloads_from_turn_event(
    event: &nenjo::TurnEvent,
) -> Vec<SessionTranscriptEventPayload> {
    match event {
        nenjo::TurnEvent::ModelRequestStarted { .. }
        | nenjo::TurnEvent::AssistantTextDelta { .. }
        | nenjo::TurnEvent::AssistantReasoningDelta { .. }
        | nenjo::TurnEvent::ResourceCapacityWaiting { .. }
        | nenjo::TurnEvent::ResourceCapacityAcquired { .. }
        | nenjo::TurnEvent::ModelCapacityWaiting { .. }
        | nenjo::TurnEvent::ModelCapacityAcquired { .. }
        | nenjo::TurnEvent::ProviderRetryScheduled { .. }
        | nenjo::TurnEvent::ModelCallInProgress { .. }
        | nenjo::TurnEvent::ModelRequestCompleted { .. } => Vec::new(),
        nenjo::TurnEvent::AbilityStarted {
            call_id,
            parent_operation_id,
            ability_tool_name,
            ability_name,
            task_input,
            ..
        } => vec![SessionTranscriptEventPayload::AbilityStarted {
            operation_id: call_id.clone(),
            parent_operation_id: parent_operation_id.clone(),
            ability_tool_name: ability_tool_name.clone(),
            ability_name: ability_name.clone(),
            task_input: task_input.clone(),
        }],
        nenjo::TurnEvent::ToolCallStart {
            batch_id: _,
            parent_tool_name,
            parent_operation_id,
            calls,
        } => vec![SessionTranscriptEventPayload::ToolCalls {
            parent_tool_name: parent_tool_name.clone(),
            parent_operation_id: parent_operation_id.clone(),
            tool_names: calls.iter().map(|call| call.tool_name.clone()).collect(),
            text_preview: calls
                .iter()
                .find_map(|call| call.text_preview.clone())
                .or_else(|| calls.first().map(|call| preview(&call.tool_args))),
        }],
        nenjo::TurnEvent::ToolCallEnd {
            parent_tool_name,
            parent_operation_id,
            tool_name,
            result,
            ..
        } => vec![SessionTranscriptEventPayload::ToolResult {
            parent_tool_name: parent_tool_name.clone(),
            parent_operation_id: parent_operation_id.clone(),
            tool_name: tool_name.clone(),
            success: result.success,
            output_preview: Some(preview(&result.output.text_content())),
            error_preview: result.error.as_deref().map(preview),
        }],
        nenjo::TurnEvent::AbilityCompleted {
            call_id,
            parent_operation_id,
            ability_tool_name,
            ability_name,
            success,
            final_output,
            ..
        } => vec![SessionTranscriptEventPayload::AbilityCompleted {
            operation_id: call_id.clone(),
            parent_operation_id: parent_operation_id.clone(),
            ability_tool_name: ability_tool_name.clone(),
            ability_name: ability_name.clone(),
            success: *success,
            final_output: final_output.clone(),
        }],
        nenjo::TurnEvent::TranscriptMessage { message } => {
            vec![SessionTranscriptEventPayload::ConversationMessage {
                message: message.clone(),
            }]
        }
        nenjo::TurnEvent::CompactionApplied {
            level,
            ai_assisted,
            messages_before,
            messages_after,
            estimated_tokens_before,
            estimated_tokens_after,
            messages,
            ..
        } => vec![SessionTranscriptEventPayload::HistoryCompacted {
            level: *level,
            ai_assisted: *ai_assisted,
            messages_before: *messages_before,
            messages_after: *messages_after,
            estimated_tokens_before: *estimated_tokens_before,
            estimated_tokens_after: *estimated_tokens_after,
            messages: messages.clone(),
        }],
        nenjo::TurnEvent::Done { output } => vec![SessionTranscriptEventPayload::TurnCompleted {
            // Persist the full final output so `session_read(full=true)` can
            // recover it; bounded previews live on the trace event instead.
            final_output: output.text.clone(),
        }],
        nenjo::TurnEvent::TurnInterrupted { reason } => {
            vec![SessionTranscriptEventPayload::TurnInterrupted {
                reason: reason.clone(),
            }]
        }
        nenjo::TurnEvent::HookActivated { .. }
        | nenjo::TurnEvent::HookStarted { .. }
        | nenjo::TurnEvent::HookCompleted { .. }
        | nenjo::TurnEvent::SubAgentEvent { .. }
        | nenjo::TurnEvent::SubAgentTranscript { .. }
        | nenjo::TurnEvent::AsyncOperationEvent { .. }
        | nenjo::TurnEvent::AsyncOperationTranscript { .. }
        | nenjo::TurnEvent::ContextUsage { .. }
        | nenjo::TurnEvent::Paused
        | nenjo::TurnEvent::Resumed => Vec::new(),
    }
}

pub fn trace_events_from_turn_event(
    context: &TurnEventContext,
    event: &nenjo::TurnEvent,
) -> Vec<TraceEvent> {
    match event {
        nenjo::TurnEvent::ModelRequestStarted { .. }
        | nenjo::TurnEvent::AssistantTextDelta { .. }
        | nenjo::TurnEvent::AssistantReasoningDelta { .. }
        | nenjo::TurnEvent::ResourceCapacityWaiting { .. }
        | nenjo::TurnEvent::ResourceCapacityAcquired { .. }
        | nenjo::TurnEvent::ModelCapacityWaiting { .. }
        | nenjo::TurnEvent::ModelCapacityAcquired { .. }
        | nenjo::TurnEvent::ProviderRetryScheduled { .. }
        | nenjo::TurnEvent::ModelCallInProgress { .. }
        | nenjo::TurnEvent::ModelRequestCompleted { .. } => Vec::new(),
        nenjo::TurnEvent::AbilityStarted {
            call_id,
            ability_tool_name,
            ability_name,
            task_input,
            caller_history,
            ..
        } => vec![trace_event(
            context,
            TracePhase::AbilityStarted,
            Some(ability_tool_name.clone()),
            None,
            Some(preview(task_input)),
            serde_json::json!({
                "call_id": call_id,
                "caller_history_snapshot": caller_history,
            }),
            TraceEventFields {
                ability_name: Some(ability_name.clone()),
                task_input: Some(task_input.clone()),
                ..TraceEventFields::default()
            },
        )],
        nenjo::TurnEvent::ToolCallStart {
            batch_id,
            parent_tool_name,
            parent_operation_id,
            calls,
        } => calls
            .iter()
            .map(|call| {
                trace_event(
                    context,
                    TracePhase::ToolStarted,
                    Some(call.tool_name.clone()),
                    None,
                    Some(preview(&call.tool_args)),
                    serde_json::json!({
                        "batch_id": batch_id,
                        "tool_call_id": call.tool_call_id,
                        "text_preview": call.text_preview,
                    }),
                    TraceEventFields {
                        parent_tool_name: parent_tool_name.clone(),
                        parent_operation_id: parent_operation_id.clone(),
                        tool_args: Some(call.tool_args.clone()),
                        ..TraceEventFields::default()
                    },
                )
            })
            .collect(),
        nenjo::TurnEvent::ToolCallEnd {
            batch_id,
            parent_tool_name,
            parent_operation_id,
            tool_call_id,
            tool_name,
            tool_args,
            result,
            ..
        } => vec![trace_event(
            context,
            TracePhase::ToolCompleted,
            Some(tool_name.clone()),
            Some(result.success),
            Some(preview(&result.output.text_content())),
            serde_json::json!({
                "batch_id": batch_id,
                "tool_call_id": tool_call_id,
            }),
            TraceEventFields {
                parent_tool_name: parent_tool_name.clone(),
                parent_operation_id: parent_operation_id.clone(),
                tool_args: Some(tool_args.clone()),
                error_preview: result.error.as_deref().map(preview),
                ..TraceEventFields::default()
            },
        )],
        nenjo::TurnEvent::AbilityCompleted {
            call_id,
            ability_tool_name,
            ability_name,
            success,
            final_output,
            ..
        } => vec![trace_event(
            context,
            TracePhase::AbilityCompleted,
            Some(ability_tool_name.clone()),
            Some(*success),
            Some(preview(final_output)),
            serde_json::json!({ "call_id": call_id }),
            TraceEventFields {
                ability_name: Some(ability_name.clone()),
                final_output: Some(final_output.clone()),
                ..TraceEventFields::default()
            },
        )],
        nenjo::TurnEvent::SubAgentEvent {
            slug,
            agent_name,
            kind,
            summary,
            model_visible,
        } => vec![trace_event(
            context,
            TracePhase::SubAgentEvent,
            None,
            None,
            Some(preview(summary)),
            serde_json::json!({
                "slug": slug,
                "agent_name": agent_name,
                "kind": kind,
                "model_visible": model_visible,
            }),
            TraceEventFields {
                target_agent_name: Some(agent_name.clone()),
                final_output: Some(summary.clone()),
                ..TraceEventFields::default()
            },
        )],
        nenjo::TurnEvent::SubAgentTranscript {
            slug,
            agent_name,
            event,
        } => vec![trace_event(
            context,
            TracePhase::SubAgentTranscript,
            event.tool_name().map(ToOwned::to_owned),
            event.success(),
            Some(preview(event.summary())),
            serde_json::json!({
                "slug": slug,
                "agent_name": agent_name,
                "kind": event.kind(),
            }),
            TraceEventFields {
                target_agent_name: Some(agent_name.clone()),
                final_output: Some(event.summary().to_string()),
                ..TraceEventFields::default()
            },
        )],
        nenjo::TurnEvent::AsyncOperationEvent {
            operation_id,
            kind,
            label,
            parent_operation_id,
            parent_tool_name,
            status,
            signal,
            summary,
            payload,
            model_visible,
        } => vec![trace_event(
            context,
            TracePhase::AsyncOperationEvent,
            parent_tool_name.clone(),
            None,
            summary.as_deref().map(preview),
            serde_json::json!({
                "operation_id": operation_id,
                "kind": kind,
                "label": label,
                "parent_operation_id": parent_operation_id,
                "status": status,
                "signal": signal,
                "payload": payload,
                "model_visible": model_visible,
            }),
            TraceEventFields {
                parent_tool_name: parent_tool_name.clone(),
                final_output: summary.clone(),
                ..TraceEventFields::default()
            },
        )],
        nenjo::TurnEvent::AsyncOperationTranscript {
            operation_id,
            kind,
            label,
            event,
        } => vec![trace_event(
            context,
            TracePhase::AsyncOperationTranscript,
            event.tool_name().map(ToOwned::to_owned),
            event.success(),
            Some(preview(event.summary())),
            serde_json::json!({
                "operation_id": operation_id,
                "kind": kind,
                "label": label,
                "event_kind": event.kind(),
            }),
            TraceEventFields {
                final_output: Some(event.summary().to_string()),
                ..TraceEventFields::default()
            },
        )],
        nenjo::TurnEvent::HookActivated { .. }
        | nenjo::TurnEvent::HookStarted { .. }
        | nenjo::TurnEvent::HookCompleted { .. } => Vec::new(),
        nenjo::TurnEvent::CompactionApplied {
            level,
            ai_assisted,
            messages_before,
            messages_after,
            estimated_tokens_before,
            estimated_tokens_after,
            percent_used,
            ..
        } => vec![trace_event(
            context,
            TracePhase::CompactionApplied,
            None,
            None,
            None,
            serde_json::json!({
                "level": level,
                "ai_assisted": ai_assisted,
                "messages_before": messages_before,
                "messages_after": messages_after,
                "estimated_tokens_before": estimated_tokens_before,
                "estimated_tokens_after": estimated_tokens_after,
                "percent_used": percent_used,
            }),
            TraceEventFields::default(),
        )],
        nenjo::TurnEvent::ContextUsage {
            request_id,
            used_tokens,
            window_tokens,
            percent_used,
            source,
        } => vec![trace_event(
            context,
            TracePhase::ContextUsage,
            None,
            None,
            None,
            serde_json::json!({
                "request_id": request_id,
                "used_tokens": used_tokens,
                "window_tokens": window_tokens,
                "percent_used": percent_used,
                "source": source,
            }),
            TraceEventFields::default(),
        )],
        nenjo::TurnEvent::TranscriptMessage { message } => vec![trace_event(
            context,
            TracePhase::PromptRendered,
            None,
            None,
            conversation_message_preview(message),
            serde_json::json!({ "message_kind": conversation_message_kind(message) }),
            TraceEventFields::default(),
        )],
        nenjo::TurnEvent::Paused => vec![trace_event(
            context,
            TracePhase::Paused,
            None,
            None,
            None,
            serde_json::Value::Null,
            TraceEventFields::default(),
        )],
        nenjo::TurnEvent::Resumed => vec![trace_event(
            context,
            TracePhase::Resumed,
            None,
            None,
            None,
            serde_json::Value::Null,
            TraceEventFields::default(),
        )],
        nenjo::TurnEvent::Done { output } => vec![trace_event(
            context,
            TracePhase::Completed,
            None,
            Some(true),
            Some(preview(&output.text)),
            serde_json::json!({ "tool_calls": output.tool_calls }),
            TraceEventFields {
                final_output: Some(output.text.clone()),
                usage: TokenUsage {
                    input_tokens: output.input_tokens,
                    output_tokens: output.output_tokens,
                },
                ..TraceEventFields::default()
            },
        )],
        nenjo::TurnEvent::TurnInterrupted { reason } => {
            let reason_preview = preview(reason);
            vec![trace_event(
                context,
                TracePhase::Failed,
                None,
                Some(false),
                Some(reason_preview.clone()),
                serde_json::json!({ "reason": reason_preview.clone() }),
                TraceEventFields {
                    error_preview: Some(reason_preview),
                    ..TraceEventFields::default()
                },
            )]
        }
    }
}

fn trace_event(
    context: &TurnEventContext,
    phase: TracePhase,
    tool_name: Option<String>,
    success: Option<bool>,
    preview: Option<String>,
    metadata: serde_json::Value,
    rich: TraceEventFields,
) -> TraceEvent {
    TraceEvent {
        session_id: context.session_id,
        turn_id: context.turn_id,
        recorded_at: context.recorded_at,
        phase,
        agent_id: context.agent_id,
        agent_name: context.agent_name.clone(),
        tool_name,
        parent_tool_name: rich.parent_tool_name,
        parent_operation_id: rich.parent_operation_id,
        ability_name: rich.ability_name,
        target_agent_id: rich.target_agent_id,
        target_agent_name: rich.target_agent_name,
        success,
        usage: rich.usage,
        preview,
        task_input: rich.task_input,
        final_output: rich.final_output,
        tool_args: rich.tool_args,
        error_preview: rich.error_preview,
        metadata,
    }
}

#[derive(Default)]
struct TraceEventFields {
    parent_tool_name: Option<String>,
    parent_operation_id: Option<String>,
    ability_name: Option<String>,
    target_agent_id: Option<Uuid>,
    target_agent_name: Option<String>,
    task_input: Option<String>,
    final_output: Option<String>,
    tool_args: Option<String>,
    error_preview: Option<String>,
    usage: TokenUsage,
}

fn preview(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars().take(PREVIEW_CHAR_LIMIT) {
        out.push(ch);
    }
    out
}

fn conversation_message_kind(message: &ConversationMessage) -> &'static str {
    match message {
        ConversationMessage::Chat(_) => "chat",
        ConversationMessage::AssistantToolCalls { .. } => "assistant_tool_calls",
        ConversationMessage::ToolResults(_) => "tool_results",
        ConversationMessage::ArtifactAnalysis(_) => "artifact_analysis",
        ConversationMessage::RuntimeContext(_) => "runtime_context",
    }
}

fn conversation_message_preview(message: &ConversationMessage) -> Option<String> {
    let text = match message {
        ConversationMessage::Chat(chat) => chat.content.clone(),
        ConversationMessage::AssistantToolCalls { text, tool_calls } => text
            .clone()
            .unwrap_or_else(|| format!("{} tool call(s)", tool_calls.len())),
        ConversationMessage::ToolResults(results) => results
            .iter()
            .map(|result| result.output.text_content())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        ConversationMessage::ArtifactAnalysis(analysis) => analysis.text.clone(),
        ConversationMessage::RuntimeContext(_) => return None,
    };
    (!text.is_empty()).then(|| preview(&text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nenjo_models::{
        ArtifactId, ArtifactInput, ArtifactInputSource, ArtifactRef, ArtifactSize, MediaType,
        Sha256Digest, ToolResultMessage,
    };
    use nenjo_sessions::{
        SessionRuntimeEvent, SessionTranscriptEvent, SessionTranscriptEventPayload,
    };

    #[test]
    fn replay_honors_history_compacted_rewrite() {
        let session_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let recorded_at = Utc::now();
        let events = vec![
            SessionTranscriptEvent {
                session_id,
                seq: 1,
                recorded_at,
                turn_id: None,
                payload: SessionTranscriptEventPayload::ConversationMessage {
                    message: ConversationMessage::system("sys"),
                },
            },
            SessionTranscriptEvent {
                session_id,
                seq: 2,
                recorded_at,
                turn_id: Some(turn_id),
                payload: SessionTranscriptEventPayload::ConversationMessage {
                    message: ConversationMessage::user("very long user prompt"),
                },
            },
            SessionTranscriptEvent {
                session_id,
                seq: 3,
                recorded_at,
                turn_id: Some(turn_id),
                payload: SessionTranscriptEventPayload::HistoryCompacted {
                    level: nenjo_models::CompactionLevel::ToolResultsTruncated,
                    ai_assisted: false,
                    messages_before: 2,
                    messages_after: 2,
                    estimated_tokens_before: 500_000,
                    estimated_tokens_after: 120_000,
                    messages: vec![
                        ConversationMessage::system("sys"),
                        ConversationMessage::user("very long user prompt"),
                        ConversationMessage::assistant("[history summary]"),
                    ],
                },
            },
            SessionTranscriptEvent {
                session_id,
                seq: 4,
                recorded_at,
                turn_id: Some(turn_id),
                payload: SessionTranscriptEventPayload::ConversationMessage {
                    message: ConversationMessage::assistant("current answer"),
                },
            },
        ];

        let history = replay_transcript_history(&events);

        assert_eq!(
            history,
            vec![
                ConversationMessage::system("sys"),
                ConversationMessage::user("very long user prompt"),
                ConversationMessage::assistant("[history summary]"),
                ConversationMessage::assistant("current answer"),
            ]
        );
    }

    #[test]
    fn compaction_applied_produces_history_compacted_transcript_payload() {
        let session_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let context = TurnEventContext {
            session_id,
            turn_id: Some(turn_id),
            agent_id: None,
            agent_name: None,
            recorded_at: Utc::now(),
        };
        let messages = vec![
            ConversationMessage::system("sys"),
            ConversationMessage::assistant("[history summary]"),
        ];
        let event = nenjo::TurnEvent::<String>::CompactionApplied {
            level: nenjo_models::CompactionLevel::HistorySummarized,
            ai_assisted: true,
            messages_before: 30,
            messages_after: 2,
            estimated_tokens_before: 400_000,
            estimated_tokens_after: 12_000,
            percent_used: 2,
            messages: messages.clone(),
        };

        let events = session_runtime_events_from_turn_event(&context, &event);
        assert!(
            events.iter().any(|event| matches!(
                event,
                SessionRuntimeEvent::Trace(trace)
                    if trace.phase == nenjo_sessions::TracePhase::CompactionApplied
            )),
            "compaction should be recorded as a trace event"
        );

        let mut transcript = None;
        for event in events {
            match event {
                SessionRuntimeEvent::Transcript(record) => transcript = Some(record),
                SessionRuntimeEvent::Trace(_) => {}
                other => panic!("unexpected runtime event: {other:?}"),
            }
        }
        let record = transcript.expect("compaction should record a transcript event");
        assert_eq!(record.turn_id, Some(turn_id));
        match record.payload {
            SessionTranscriptEventPayload::HistoryCompacted {
                level,
                ai_assisted,
                messages_before,
                messages_after,
                estimated_tokens_before,
                estimated_tokens_after,
                messages: carried,
            } => {
                assert_eq!(level, nenjo_models::CompactionLevel::HistorySummarized);
                assert!(ai_assisted);
                assert_eq!(messages_before, 30);
                assert_eq!(messages_after, 2);
                assert_eq!(estimated_tokens_before, 400_000);
                assert_eq!(estimated_tokens_after, 12_000);
                assert_eq!(carried, messages);
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn context_usage_produces_no_transcript_payload() {
        let session_id = Uuid::new_v4();
        let context = TurnEventContext {
            session_id,
            turn_id: Some(Uuid::new_v4()),
            agent_id: None,
            agent_name: None,
            recorded_at: Utc::now(),
        };
        let event = nenjo::TurnEvent::<String>::ContextUsage {
            request_id: "req-1".to_string(),
            used_tokens: 120_000,
            window_tokens: 524_265,
            percent_used: 23,
            source: nenjo_models::ContextUsageSource::Reported,
        };

        let events = session_runtime_events_from_turn_event(&context, &event);

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SessionRuntimeEvent::Transcript(_))),
            "context usage must not persist transcript payloads"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                SessionRuntimeEvent::Trace(trace)
                    if trace.phase == nenjo_sessions::TracePhase::ContextUsage
            )),
            "context usage should be recorded as a trace event"
        );
    }

    #[test]
    fn turn_interrupted_produces_terminal_transcript_and_failed_trace() {
        let session_id = Uuid::new_v4();
        let context = TurnEventContext {
            session_id,
            turn_id: Some(Uuid::new_v4()),
            agent_id: None,
            agent_name: None,
            recorded_at: Utc::now(),
        };
        let event = nenjo::TurnEvent::<String>::TurnInterrupted {
            reason: "provider unavailable".to_string(),
        };

        let events = session_runtime_events_from_turn_event(&context, &event);

        assert!(events.iter().any(|event| matches!(
            event,
            SessionRuntimeEvent::Transcript(record)
                if matches!(
                    &record.payload,
                    SessionTranscriptEventPayload::TurnInterrupted { reason }
                        if reason == "provider unavailable"
                )
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            SessionRuntimeEvent::Trace(trace)
                if trace.phase == nenjo_sessions::TracePhase::Failed
                    && trace.success == Some(false)
        )));
    }

    #[test]
    fn turn_interrupted_trace_bounds_reason_preview() {
        let session_id = Uuid::new_v4();
        let context = TurnEventContext::new(session_id);
        let reason = "x".repeat(PREVIEW_CHAR_LIMIT + 123);
        let events = session_runtime_events_from_turn_event(
            &context,
            &nenjo::TurnEvent::<String>::TurnInterrupted {
                reason: reason.clone(),
            },
        );

        let transcript_reason = events
            .iter()
            .find_map(|event| match event {
                SessionRuntimeEvent::Transcript(record) => match &record.payload {
                    SessionTranscriptEventPayload::TurnInterrupted { reason } => {
                        Some(reason.clone())
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("turn interrupted transcript");
        assert_eq!(transcript_reason, reason);

        let trace = events
            .iter()
            .find_map(|event| match event {
                SessionRuntimeEvent::Trace(trace) => Some(trace),
                _ => None,
            })
            .expect("turn interrupted trace");
        let expected_preview = reason.chars().take(PREVIEW_CHAR_LIMIT).collect::<String>();
        assert_eq!(
            trace.error_preview.as_deref(),
            Some(expected_preview.as_str())
        );
        assert_eq!(trace.metadata["reason"], expected_preview);
    }

    #[test]
    fn replay_transcript_history_surfaces_interruption_to_agent() {
        let session_id = Uuid::new_v4();
        let events = vec![SessionTranscriptEvent {
            session_id,
            seq: 1,
            recorded_at: Utc::now(),
            turn_id: None,
            payload: SessionTranscriptEventPayload::TurnInterrupted {
                reason: "cancelled by user".to_string(),
            },
        }];

        let history = replay_transcript_history(&events);

        assert_eq!(history.len(), 1);
        let restored = history[0].as_chat().unwrap();
        assert_eq!(restored.role, nenjo_models::ChatRole::Developer);
        assert_eq!(
            restored.content,
            "Previous turn was interrupted: cancelled by user"
        );
    }

    #[test]
    fn replay_orders_runtime_context_before_the_turn_user_message() {
        let session_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let recorded_at = Utc::now();
        let event = |seq, turn_id, message| SessionTranscriptEvent {
            session_id,
            seq,
            recorded_at,
            turn_id,
            payload: SessionTranscriptEventPayload::ConversationMessage { message },
        };
        let events = vec![
            event(
                1,
                None,
                ConversationMessage::runtime_context(
                    nenjo_models::RuntimeContextMessage::session_control("session control bytes"),
                ),
            ),
            event(
                2,
                None,
                ConversationMessage::runtime_context(
                    nenjo_models::RuntimeContextMessage::session_data("session data bytes"),
                ),
            ),
            event(3, Some(turn_id), ConversationMessage::user("hello")),
            event(
                4,
                Some(turn_id),
                ConversationMessage::runtime_context(
                    nenjo_models::RuntimeContextMessage::turn_control("turn control bytes"),
                ),
            ),
            event(
                5,
                Some(turn_id),
                ConversationMessage::runtime_context(
                    nenjo_models::RuntimeContextMessage::turn_data("turn data bytes"),
                ),
            ),
            event(
                6,
                Some(turn_id),
                ConversationMessage::runtime_context(
                    nenjo_models::RuntimeContextMessage::turn_control("latest turn control bytes"),
                ),
            ),
            event(7, Some(turn_id), ConversationMessage::assistant("hi")),
        ];

        let history = replay_transcript_history(&events);

        assert!(matches!(
            history.as_slice(),
            [
                ConversationMessage::RuntimeContext(session_control),
                ConversationMessage::RuntimeContext(session_data),
                ConversationMessage::RuntimeContext(turn_control),
                ConversationMessage::RuntimeContext(turn_data),
                ConversationMessage::Chat(user),
                ConversationMessage::Chat(assistant),
            ] if session_control.content() == "session control bytes"
                && session_data.content() == "session data bytes"
                && turn_control.content() == "latest turn control bytes"
                && turn_data.content() == "turn data bytes"
                && user.content == "hello"
                && assistant.content == "hi"
        ));
    }

    #[test]
    fn transcript_roundtrip_preserves_artifact_refs_without_bytes() {
        let artifact = ArtifactRef::new(
            ArtifactId::parse(Uuid::new_v4()).unwrap(),
            Sha256Digest::parse(&format!("sha256:{}", "e".repeat(64))).unwrap(),
            MediaType::parse("image/png").unwrap(),
            ArtifactSize::new(99),
        );
        let original = ConversationMessage::chat(
            nenjo_models::ChatMessage::user("inspect this image").with_artifacts(vec![
                ArtifactInput::new(artifact, ArtifactInputSource::UserAttachment),
            ]),
        );

        let encoded = serde_json::to_value(&original).unwrap();
        let restored: ConversationMessage = serde_json::from_value(encoded.clone()).unwrap();

        assert_eq!(restored, original);
        assert!(encoded.get("bytes").is_none());
        assert!(encoded.to_string().find("base64").is_none());
    }

    #[test]
    fn transcript_replay_preserves_semantic_tool_results() {
        let event = SessionTranscriptEvent {
            session_id: Uuid::new_v4(),
            seq: 1,
            recorded_at: Utc::now(),
            turn_id: None,
            payload: SessionTranscriptEventPayload::ConversationMessage {
                message: ConversationMessage::tool_result(ToolResultMessage::text(
                    "call-1", "done",
                )),
            },
        };

        assert!(matches!(
            replay_transcript_history(&[event]).as_slice(),
            [ConversationMessage::ToolResults(results)] if results[0].tool_call_id == "call-1"
        ));
    }

    #[test]
    fn ability_events_are_audit_only_and_not_replayed_as_chat_history() {
        let session_id = Uuid::new_v4();
        let recorded_at = Utc::now();
        let payloads = vec![
            SessionTranscriptEventPayload::AbilityStarted {
                operation_id: "call-1".into(),
                parent_operation_id: None,
                ability_tool_name: "use_ability".into(),
                ability_name: "research".into(),
                task_input: "find the source".into(),
            },
            SessionTranscriptEventPayload::AbilityCompleted {
                operation_id: "call-1".into(),
                parent_operation_id: None,
                ability_tool_name: "use_ability".into(),
                ability_name: "research".into(),
                success: true,
                final_output: "found it".into(),
            },
            SessionTranscriptEventPayload::AbilityStarted {
                operation_id: "call-2".into(),
                parent_operation_id: None,
                ability_tool_name: "use_ability".into(),
                ability_name: "writer".into(),
                task_input: "draft a summary".into(),
            },
        ];
        let events = payloads
            .into_iter()
            .enumerate()
            .map(|(index, payload)| SessionTranscriptEvent {
                session_id,
                seq: index as u64 + 1,
                recorded_at,
                turn_id: None,
                payload,
            })
            .collect::<Vec<_>>();

        assert!(replay_transcript_history(&events).is_empty());
    }

    #[test]
    fn ability_transcript_payloads_preserve_full_history_content() {
        let long_input = "i".repeat(PREVIEW_CHAR_LIMIT + 100);
        let long_output = "o".repeat(PREVIEW_CHAR_LIMIT + 100);

        let started = transcript_payloads_from_turn_event(&nenjo::TurnEvent::AbilityStarted {
            call_id: "call-1".into(),
            ability_tool_name: "use_ability".into(),
            ability_name: "research".into(),
            task_input: long_input.clone(),
            caller_history: Vec::new(),
            parent_operation_id: None,
        });
        let completed = transcript_payloads_from_turn_event(&nenjo::TurnEvent::AbilityCompleted {
            call_id: "call-1".into(),
            ability_tool_name: "use_ability".into(),
            ability_name: "research".into(),
            success: true,
            final_output: long_output.clone(),
            parent_operation_id: None,
        });

        assert!(matches!(
            &started[0],
            SessionTranscriptEventPayload::AbilityStarted { task_input, .. }
                if task_input == &long_input
        ));
        assert!(matches!(
            &completed[0],
            SessionTranscriptEventPayload::AbilityCompleted { final_output, .. }
                if final_output == &long_output
        ));
    }

    #[test]
    fn turn_completed_payloads_preserve_full_final_output() {
        let long_output = "o".repeat(PREVIEW_CHAR_LIMIT + 2500);
        let completed = transcript_payloads_from_turn_event(&nenjo::TurnEvent::Done {
            output: nenjo::TurnOutput {
                task_id: None,
                text: long_output.clone(),
                input_tokens: 1,
                output_tokens: 2,
                tool_calls: 0,
                messages: Vec::new(),
            },
        });

        assert!(matches!(
            &completed[0],
            SessionTranscriptEventPayload::TurnCompleted { final_output }
                if final_output == &long_output
        ));
    }

    #[test]
    fn trace_events_preserve_rich_execution_fields() {
        let session_id = Uuid::new_v4();
        let context = TurnEventContext::new(session_id);

        let ability = trace_events_from_turn_event(
            &context,
            &nenjo::TurnEvent::AbilityStarted {
                call_id: "ability-call-1".to_string(),
                ability_tool_name: "ability.review".to_string(),
                ability_name: "Review".to_string(),
                task_input: "inspect this".to_string(),
                caller_history: vec![ConversationMessage::user("please inspect")],
                parent_operation_id: None,
            },
        )
        .remove(0);
        assert_eq!(ability.ability_name.as_deref(), Some("Review"));
        assert_eq!(ability.task_input.as_deref(), Some("inspect this"));
        assert!(ability.metadata["caller_history_snapshot"].is_array());

        let sub_agent = trace_events_from_turn_event(
            &context,
            &nenjo::TurnEvent::SubAgentEvent {
                slug: "specialist_review".to_string(),
                agent_name: "specialist".to_string(),
                kind: "completed".to_string(),
                summary: "done".to_string(),
                model_visible: false,
            },
        )
        .remove(0);
        assert_eq!(sub_agent.target_agent_name.as_deref(), Some("specialist"));
        assert_eq!(sub_agent.metadata["slug"], "specialist_review");
        assert_eq!(sub_agent.metadata["kind"], "completed");

        let sub_agent_transcript = trace_events_from_turn_event(
            &context,
            &nenjo::TurnEvent::SubAgentTranscript {
                slug: "specialist_review".to_string(),
                agent_name: "specialist".to_string(),
                event: nenjo::SubAgentTranscriptEvent::ToolResult {
                    tool: "search".to_string(),
                    success: true,
                    summary: "found relevant files".to_string(),
                },
            },
        )
        .remove(0);
        assert_eq!(sub_agent_transcript.phase, TracePhase::SubAgentTranscript);
        assert_eq!(
            sub_agent_transcript.target_agent_name.as_deref(),
            Some("specialist")
        );
        assert_eq!(sub_agent_transcript.tool_name.as_deref(), Some("search"));
        assert_eq!(sub_agent_transcript.success, Some(true));
        assert_eq!(sub_agent_transcript.metadata["slug"], "specialist_review");
        assert_eq!(sub_agent_transcript.metadata["kind"], "tool_result");

        let tool = trace_events_from_turn_event(
            &context,
            &nenjo::TurnEvent::ToolCallStart {
                batch_id: "batch-1".to_string(),
                parent_tool_name: Some("ability.review".to_string()),
                parent_operation_id: Some("call-ability".to_string()),
                calls: vec![nenjo::agents::ToolCall {
                    tool_call_id: Some("call-1".to_string()),
                    tool_name: "search".to_string(),
                    tool_args: "{\"q\":\"rust\"}".to_string(),
                    text_preview: Some("rust".to_string()),
                    metadata: None,
                }],
            },
        )
        .remove(0);
        assert_eq!(tool.parent_tool_name.as_deref(), Some("ability.review"));
        assert_eq!(tool.tool_args.as_deref(), Some("{\"q\":\"rust\"}"));

        let done = trace_events_from_turn_event(
            &context,
            &nenjo::TurnEvent::Done {
                output: nenjo::TurnOutput {
                    task_id: None,
                    text: "finished".to_string(),
                    input_tokens: 3,
                    output_tokens: 4,
                    tool_calls: 1,
                    messages: Vec::new(),
                },
            },
        )
        .remove(0);
        assert_eq!(done.final_output.as_deref(), Some("finished"));
        assert_eq!(done.usage.input_tokens, 3);
        assert_eq!(done.usage.output_tokens, 4);
    }
}
