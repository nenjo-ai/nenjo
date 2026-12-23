//! Harness-owned session lifecycle helpers for task and routine-step execution.

use chrono::Utc;
use nenjo::memory::MemoryScope;
use nenjo::routines::human_materialization::RoutineCheckpoint;
use nenjo_events::TaskTerminalReason;
use nenjo_sessions::{
    CheckpointPatch, ExecutionPhase, SessionCheckpointUpdate, SessionKind, SessionOwnerKind,
    SessionRecord, SessionRefs, SessionRuntime, SessionRuntimeEvent, SessionStatus, SessionSummary,
    SessionTerminal, SessionTranscriptAppend, SessionTranscriptEventPayload, SessionTransition,
    SessionUpsert, TaskSessionUpsert, TranscriptQuery, TranscriptState, WorktreeSnapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::warn;
use uuid::Uuid;

use crate::session::{
    TurnEventContext, session_runtime_events_from_turn_event, task_session_upsert_event,
};
use crate::{Harness, ProviderRuntime};

/// Namespaced execution-owned payload stored in a generic session checkpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "state", rename_all = "snake_case")]
pub enum TaskCheckpointState {
    /// Human-capable routine scheduler checkpoint.
    RoutineCheckpointV1(RoutineCheckpoint),
}

impl TaskCheckpointState {
    /// Return the enclosed routine checkpoint.
    pub fn into_routine_checkpoint(self) -> RoutineCheckpoint {
        match self {
            Self::RoutineCheckpointV1(checkpoint) => checkpoint,
        }
    }
}

/// Derive the project memory namespace used by a task session.
pub fn task_memory_namespace(agent_name: Option<&str>, project_slug: &str) -> Option<String> {
    agent_name.map(|agent_name| {
        MemoryScope::new(
            agent_name,
            if project_slug.is_empty() {
                None
            } else {
                Some(project_slug)
            },
        )
        .project
    })
}

/// Identity and durable state for one task session upsert.
#[derive(Clone)]
pub struct TaskSessionRecord<'a> {
    /// Per-execution session id; `task_id` remains the parent task.
    pub session_id: Uuid,
    pub task_id: Uuid,
    pub memory_namespace: Option<&'a str>,
    pub execution_run_id: Uuid,
    pub status: SessionStatus,
    pub title: Option<&'a str>,
    pub error_code: Option<TaskTerminalReason>,
    pub error_summary: Option<&'a str>,
}

/// Build the terminal transcript and status events for a failed session.
pub fn session_failed_events(
    session_id: Uuid,
    code: TaskTerminalReason,
    summary: &str,
) -> Vec<SessionRuntimeEvent> {
    let summary = SessionSummary::bounded(summary, SessionSummary::ERROR_SUMMARY_MAX_CHARS);
    let code = code.as_str();
    vec![
        SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
            session_id,
            turn_id: None,
            payload: SessionTranscriptEventPayload::SessionFailed {
                code: code.to_string(),
                summary: summary.clone(),
            },
            transcript_state: TranscriptState::Clean,
        }),
        SessionRuntimeEvent::Terminal(SessionTerminal {
            session_id,
            status: SessionStatus::Failed,
            reason_code: code.to_string(),
            reason_summary: summary,
        }),
    ]
}

/// Classify a failure into a machine-readable code.
///
/// `has_turn_activity` is false when the transcript contains only the initial
/// `SessionStarted` event, which distinguishes a pre-start failure from a
/// mid-run failure.
pub fn classify_failure(message: &str, has_turn_activity: bool) -> TaskTerminalReason {
    let lower = message.to_ascii_lowercase();
    if lower.contains("queue deadline exceeded") {
        TaskTerminalReason::QueueTimeout
    } else if lower.contains("queue is full") {
        TaskTerminalReason::QueueFull
    } else if lower.contains("budget")
        || lower.contains("max_tokens")
        || lower.contains("token limit")
    {
        TaskTerminalReason::BudgetExhausted
    } else if lower.contains("provider")
        || lower.contains("openai")
        || lower.contains("anthropic")
        || lower.contains("model request")
        || lower.contains("model returned")
    {
        TaskTerminalReason::ModelProviderError
    } else if !has_turn_activity {
        TaskTerminalReason::FailedBeforeStart
    } else {
        TaskTerminalReason::Internal
    }
}

/// Classify a failure using the persisted transcript to decide whether any
/// turn activity happened before the failure.
pub async fn failure_code<SessionRt>(
    sessions: &crate::HarnessSessions<SessionRt>,
    session_id: Uuid,
    message: &str,
) -> TaskTerminalReason
where
    SessionRt: SessionRuntime + 'static,
{
    let has_turn_activity = match sessions
        .read_transcript(
            session_id,
            TranscriptQuery {
                after_seq: None,
                limit: Some(16),
            },
        )
        .await
    {
        Ok(events) => events.iter().any(|event| {
            !matches!(
                &event.payload,
                SessionTranscriptEventPayload::SessionStarted { .. }
            )
        }),
        Err(_) => true,
    };
    classify_failure(message, has_turn_activity)
}

/// Resolve the local task session row for an execution run.
///
/// New sessions are keyed by `execution_run_id`. Historical sessions were keyed
/// by the parent `task_id`; the task-keyed row is only used when it is either
/// legacy (`execution_run_id` unset) or already bound to this execution run.
pub async fn task_session_for_execution<SessionRt>(
    sessions: &crate::HarnessSessions<SessionRt>,
    execution_run_id: Uuid,
    task_id: Uuid,
) -> anyhow::Result<Option<SessionRecord>>
where
    SessionRt: SessionRuntime + 'static,
{
    if let Some(record) = sessions.get(execution_run_id).await?
        && (record.execution_run_id == Some(execution_run_id)
            || record.session_id == execution_run_id)
    {
        return Ok(Some(record));
    }
    if let Some(record) = sessions.get(task_id).await?
        && (record.execution_run_id.is_none() || record.execution_run_id == Some(execution_run_id))
        && (record.session_id == task_id || record.task_id == Some(task_id))
    {
        return Ok(Some(record));
    }
    Ok(sessions
        .list()
        .await?
        .into_iter()
        .find(|record| record.execution_run_id == Some(execution_run_id)))
}

/// Build the terminal transcript and status events for a cancelled session.
pub fn session_cancelled_events(session_id: Uuid, reason: &str) -> Vec<SessionRuntimeEvent> {
    vec![
        SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
            session_id,
            turn_id: None,
            payload: SessionTranscriptEventPayload::TurnInterrupted {
                reason: reason.to_string(),
            },
            transcript_state: TranscriptState::Clean,
        }),
        session_cancelled_terminal_event(session_id, reason),
    ]
}

/// Terminal lifecycle event for a cancelled session whose turn already
/// persisted its own `TurnInterrupted` transcript entry.
pub fn session_cancelled_terminal_event(session_id: Uuid, reason: &str) -> SessionRuntimeEvent {
    SessionRuntimeEvent::Terminal(SessionTerminal {
        session_id,
        status: SessionStatus::Cancelled,
        reason_code: "cancelled".to_string(),
        reason_summary: reason.to_string(),
    })
}

/// Whether a task-session write must finish before execution continues.
#[derive(Clone, Copy)]
pub enum SessionUpsertMode {
    Await,
    Spawn,
}

/// Resolve the session attribution for a task execution.
///
/// Routine runs have no single assigned agent at the task level, so they use a
/// stable system identity that remains filterable through `session_list`.
pub fn task_session_agent(agent_slug: Option<&str>, routine_slug: Option<&str>) -> Option<String> {
    agent_slug
        .map(ToString::to_string)
        .or_else(|| routine_slug.map(|slug| format!("routine:{slug}")))
}

/// Persist the canonical task session shape through the configured runtime.
pub async fn upsert_task_session<P, SessionRt>(
    harness: &Harness<P, SessionRt>,
    params: &TaskSessionRecord<'_>,
    routine_slug: Option<&str>,
    project_slug: &str,
    agent_name: Option<&str>,
    agent_slug: Option<&str>,
    mode: SessionUpsertMode,
) -> anyhow::Result<()>
where
    P: ProviderRuntime,
    SessionRt: nenjo_sessions::SessionRuntime + 'static,
{
    let upsert = TaskSessionUpsert {
        session_id: params.session_id,
        task_id: params.task_id,
        status: params.status,
        project: (!project_slug.is_empty()).then(|| project_slug.to_string()),
        agent: task_session_agent(agent_slug, routine_slug),
        routine: routine_slug.map(ToString::to_string),
        execution_run_id: params.execution_run_id,
        memory_namespace: params.memory_namespace.map(ToOwned::to_owned),
        metadata: json!({
            "source": "harness_task",
            "project_slug": project_slug,
            "agent_name": agent_name,
            "task_id": params.task_id,
            "title": params.title,
            "error_code": params.error_code.map(TaskTerminalReason::as_str),
            "error_summary": params.error_summary,
        }),
    };
    let mut events = vec![task_session_upsert_event(upsert.clone())];
    if params.status == SessionStatus::Failed {
        events.extend(session_failed_events(
            params.session_id,
            params.error_code.unwrap_or(TaskTerminalReason::Failed),
            params
                .error_summary
                .unwrap_or("task session failed without a recorded error"),
        ));
    }

    match mode {
        SessionUpsertMode::Await => {
            harness.sessions().upsert_task(upsert).await?;
            if params.status == SessionStatus::Failed {
                harness.sessions().record_events_best_effort(
                    params.session_id,
                    SessionOwnerKind::Task,
                    events.split_off(1),
                );
            }
        }
        SessionUpsertMode::Spawn => {
            harness.sessions().record_events_best_effort(
                params.session_id,
                SessionOwnerKind::Task,
                events,
            );
        }
    }
    Ok(())
}

/// Session identity for one agent-bearing routine step.
pub struct RoutineStepSessionRecord<'a> {
    pub parent_task_id: Uuid,
    pub step_run_id: Uuid,
    pub step_slug: &'a str,
    pub step_name: &'a str,
    pub project_slug: &'a str,
    pub routine_slug: Option<&'a str>,
    pub execution_run_id: Uuid,
    pub agent_slug: Option<&'a str>,
    pub agent_name: Option<&'a str>,
    pub memory_namespace: Option<&'a str>,
}

/// Build the routine-step upsert event shared by initial and streamed writes.
pub fn routine_step_session_upsert_event(
    params: &RoutineStepSessionRecord<'_>,
) -> SessionRuntimeEvent {
    SessionRuntimeEvent::SessionUpsert(SessionUpsert {
        session_id: params.step_run_id,
        kind: SessionKind::Task,
        status: SessionStatus::Active,
        agent: params.agent_slug.map(ToOwned::to_owned),
        project: (!params.project_slug.is_empty()).then(|| params.project_slug.to_string()),
        task_id: Some(params.parent_task_id),
        routine: params.routine_slug.map(ToOwned::to_owned),
        execution_run_id: Some(params.execution_run_id),
        parent_session_id: Some(params.parent_task_id),
        lease: None,
        memory_namespace: params.memory_namespace.map(ToOwned::to_owned),
        refs: SessionRefs {
            memory_namespace: params.memory_namespace.map(ToOwned::to_owned),
            ..Default::default()
        },
        metadata: json!({
            "source": "harness_routine_step",
            "project_slug": params.project_slug,
            "routine_slug": params.routine_slug,
            "parent_task_id": params.parent_task_id,
            "step_slug": params.step_slug,
            "step_run_id": params.step_run_id,
            "step_name": params.step_name,
            "agent_slug": params.agent_slug,
            "agent_name": params.agent_name,
        }),
    })
}

/// Record one routine-step turn event through the harness session writer.
pub fn record_routine_step_turn_event<P, SessionRt>(
    harness: &Harness<P, SessionRt>,
    params: &RoutineStepSessionRecord<'_>,
    agent_id: Option<Uuid>,
    event: &nenjo::TurnEvent,
    include_upsert: bool,
) where
    P: ProviderRuntime,
    SessionRt: nenjo_sessions::SessionRuntime + 'static,
{
    let context = TurnEventContext {
        session_id: params.step_run_id,
        turn_id: None,
        agent_id,
        agent_name: params.agent_name.map(ToOwned::to_owned),
        recorded_at: Utc::now(),
    };
    let mut events = Vec::new();
    if include_upsert {
        events.push(routine_step_session_upsert_event(params));
    }
    events.extend(session_runtime_events_from_turn_event(&context, event));
    harness.sessions().record_events_best_effort(
        params.step_run_id,
        SessionOwnerKind::Task,
        events,
    );
}

/// Build terminal failure events for a routine-step session, optionally
/// creating the session record for a lane that failed before its first turn.
pub fn routine_step_failure_events(
    params: &RoutineStepSessionRecord<'_>,
    include_upsert: bool,
    code: TaskTerminalReason,
    summary: &str,
) -> Vec<SessionRuntimeEvent> {
    let mut events = Vec::new();
    if include_upsert {
        events.push(routine_step_session_upsert_event(params));
    }
    events.extend(session_failed_events(params.step_run_id, code, summary));
    events
}

/// Mark a routine-step session failed with its structured reason and summary.
pub async fn fail_routine_step_session<P, SessionRt>(
    harness: &Harness<P, SessionRt>,
    params: &RoutineStepSessionRecord<'_>,
    include_upsert: bool,
    error: &str,
) where
    P: ProviderRuntime,
    SessionRt: nenjo_sessions::SessionRuntime + 'static,
{
    let code = failure_code(&harness.sessions(), params.step_run_id, error).await;
    let events = routine_step_failure_events(params, include_upsert, code, error);
    harness.sessions().record_events_best_effort(
        params.step_run_id,
        SessionOwnerKind::Task,
        events,
    );
}

/// A routine-step session that was active when its parent run was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelledRoutineStepSession {
    pub step_run_id: Uuid,
    /// True when a `TurnInterrupted` transcript entry was already recorded for
    /// this step, so cancellation must only append the terminal status event.
    pub turn_interrupted_recorded: bool,
}

/// Terminate routine-step sessions that were still active when their parent
/// routine run was cancelled. Uses the ordered best-effort session writer so
/// earlier buffered step events are persisted before the terminal events.
pub fn cancel_routine_step_sessions<SessionRt>(
    sessions: &crate::HarnessSessions<SessionRt>,
    step_sessions: impl IntoIterator<Item = CancelledRoutineStepSession>,
    reason: &str,
) where
    SessionRt: SessionRuntime + 'static,
{
    for step_session in step_sessions {
        let events = if step_session.turn_interrupted_recorded {
            vec![session_cancelled_terminal_event(
                step_session.step_run_id,
                reason,
            )]
        } else {
            session_cancelled_events(step_session.step_run_id, reason)
        };
        sessions.record_events_best_effort(
            step_session.step_run_id,
            SessionOwnerKind::Task,
            events,
        );
    }
}

/// Mark a routine-step session terminal without blocking stream processing.
pub fn transition_routine_step_session<P, SessionRt>(
    harness: &Harness<P, SessionRt>,
    step_run_id: Uuid,
    status: SessionStatus,
) where
    P: ProviderRuntime,
    SessionRt: nenjo_sessions::SessionRuntime + 'static,
{
    harness.sessions().record_events_best_effort(
        step_run_id,
        SessionOwnerKind::Task,
        vec![SessionRuntimeEvent::Transition(SessionTransition {
            session_id: step_run_id,
            worker_id: "harness".to_string(),
            phase: Some(ExecutionPhase::Finalizing),
            status,
        })],
    );
}

/// Persist a task checkpoint through the harness session runtime.
pub async fn update_task_checkpoint<P, SessionRt>(
    harness: &Harness<P, SessionRt>,
    session_id: Uuid,
    phase: ExecutionPhase,
    worktree: Option<WorktreeSnapshot>,
) where
    P: ProviderRuntime,
    SessionRt: nenjo_sessions::SessionRuntime + 'static,
{
    if let Err(error) = harness
        .sessions()
        .update_checkpoint(SessionCheckpointUpdate {
            session_id,
            phase,
            worktree: match worktree {
                Some(worktree) => CheckpointPatch::Replace(worktree),
                None if phase == ExecutionPhase::Preparing => CheckpointPatch::Clear,
                None => CheckpointPatch::Preserve,
            },
            active_tool_name: if phase == ExecutionPhase::Preparing {
                CheckpointPatch::Clear
            } else {
                CheckpointPatch::Preserve
            },
            state: if phase == ExecutionPhase::Preparing {
                CheckpointPatch::Clear
            } else {
                CheckpointPatch::Preserve
            },
        })
        .await
    {
        warn!(error = %error, session_id = %session_id, "Failed to update task checkpoint through session runtime");
    }
}

/// Persist versioned routine scheduler state alongside the operational task
/// checkpoint. The session runtime treats the value as opaque and preserves it
/// across unrelated phase updates.
pub async fn update_task_routine_checkpoint<P, SessionRt>(
    harness: &Harness<P, SessionRt>,
    session_id: Uuid,
    state: &RoutineCheckpoint,
) -> anyhow::Result<()>
where
    P: ProviderRuntime,
    SessionRt: nenjo_sessions::SessionRuntime + 'static,
{
    let state = serde_json::to_value(TaskCheckpointState::RoutineCheckpointV1(state.clone()))?;
    harness
        .sessions()
        .update_checkpoint(SessionCheckpointUpdate {
            session_id,
            phase: ExecutionPhase::Waiting,
            worktree: CheckpointPatch::Preserve,
            active_tool_name: CheckpointPatch::Preserve,
            state: CheckpointPatch::Replace(state),
        })
        .await
        .map(|_| ())
        .map_err(Into::into)
}

/// Persist a task pause, resume, cancellation, or terminal transition.
pub async fn transition_task_session<P, SessionRt>(
    harness: &Harness<P, SessionRt>,
    worker_id: &str,
    session_id: Uuid,
    phase: Option<ExecutionPhase>,
    status: SessionStatus,
) where
    P: ProviderRuntime,
    SessionRt: nenjo_sessions::SessionRuntime + 'static,
{
    let _ = harness
        .sessions()
        .transition(SessionTransition {
            session_id,
            worker_id: worker_id.to_string(),
            phase,
            status,
        })
        .await;
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use chrono::Utc;
    use nenjo_sessions::{
        SessionKind, SessionLease, SessionLeaseGrant, SessionLeaseRequest, SessionRecord,
        SessionRefs, SessionRuntime, SessionRuntimeEvent, SessionStatus, SessionSummary,
        SessionTerminal, SessionTranscriptAppend, SessionTranscriptEvent,
        SessionTranscriptEventPayload, SessionWriteOutcome, TranscriptQuery,
    };
    use uuid::Uuid;

    use super::{
        RoutineStepSessionRecord, TaskSessionUpsert, TaskTerminalReason, classify_failure,
        failure_code, routine_step_failure_events, routine_step_session_upsert_event,
        task_session_agent, task_session_for_execution, task_session_upsert_event,
    };

    fn session_record(
        session_id: Uuid,
        task_id: Uuid,
        execution_run_id: Option<Uuid>,
    ) -> SessionRecord {
        SessionRecord {
            session_id,
            kind: SessionKind::Task,
            status: SessionStatus::Active,
            project: None,
            agent: None,
            task_id: Some(task_id),
            routine: None,
            execution_run_id,
            parent_session_id: None,
            version: 1,
            refs: SessionRefs::default(),
            lease: SessionLease::default(),
            domain: None,
            summary: SessionSummary::default(),
            metadata: serde_json::Value::Null,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            completed_at: None,
        }
    }

    struct LookupStub {
        records: HashMap<Uuid, SessionRecord>,
    }

    #[async_trait]
    impl SessionRuntime for LookupStub {
        async fn acquire_session_lease(
            &self,
            request: SessionLeaseRequest,
        ) -> anyhow::Result<SessionLeaseGrant> {
            Ok(SessionLeaseGrant {
                session_id: request.session_id,
                worker_id: request.worker_id,
                lease_token: Uuid::new_v4(),
                lease_expires_at: Utc::now() + Duration::from_secs(60),
            })
        }

        async fn renew_session_lease(
            &self,
            _grant: &SessionLeaseGrant,
            _ttl: Duration,
        ) -> anyhow::Result<bool> {
            Ok(true)
        }

        async fn release_session_lease(&self, _grant: SessionLeaseGrant) -> anyhow::Result<()> {
            Ok(())
        }

        async fn record_batch(
            &self,
            _grant: &SessionLeaseGrant,
            _events: Vec<SessionRuntimeEvent>,
        ) -> anyhow::Result<SessionWriteOutcome> {
            Ok(SessionWriteOutcome { applied: 0 })
        }

        async fn get_session(&self, session_id: Uuid) -> anyhow::Result<Option<SessionRecord>> {
            Ok(self.records.get(&session_id).cloned())
        }

        async fn list_sessions(&self) -> anyhow::Result<Vec<SessionRecord>> {
            Ok(self.records.values().cloned().collect())
        }
    }

    struct TranscriptStub {
        transcripts: Mutex<HashMap<Uuid, Vec<SessionTranscriptEvent>>>,
    }

    #[async_trait]
    impl SessionRuntime for TranscriptStub {
        async fn acquire_session_lease(
            &self,
            request: SessionLeaseRequest,
        ) -> anyhow::Result<SessionLeaseGrant> {
            Ok(SessionLeaseGrant {
                session_id: request.session_id,
                worker_id: request.worker_id,
                lease_token: Uuid::new_v4(),
                lease_expires_at: Utc::now() + Duration::from_secs(60),
            })
        }

        async fn renew_session_lease(
            &self,
            _grant: &SessionLeaseGrant,
            _ttl: Duration,
        ) -> anyhow::Result<bool> {
            Ok(true)
        }

        async fn release_session_lease(&self, _grant: SessionLeaseGrant) -> anyhow::Result<()> {
            Ok(())
        }

        async fn record_batch(
            &self,
            _grant: &SessionLeaseGrant,
            _events: Vec<SessionRuntimeEvent>,
        ) -> anyhow::Result<SessionWriteOutcome> {
            Ok(SessionWriteOutcome { applied: 0 })
        }

        async fn read_transcript(
            &self,
            session_id: Uuid,
            _query: TranscriptQuery,
        ) -> anyhow::Result<Vec<SessionTranscriptEvent>> {
            Ok(self
                .transcripts
                .lock()
                .unwrap()
                .get(&session_id)
                .cloned()
                .unwrap_or_default())
        }
    }

    #[tokio::test]
    async fn task_session_lookup_uses_execution_run_and_falls_back_to_legacy_task_row() {
        let task_id = Uuid::new_v4();
        let execution_run_id = Uuid::new_v4();
        let new_stub = Arc::new(LookupStub {
            records: HashMap::from([(
                execution_run_id,
                session_record(execution_run_id, task_id, Some(execution_run_id)),
            )]),
        });
        let new_sessions = crate::HarnessSessions::new(
            new_stub.clone(),
            crate::session::SessionEventWriter::spawn(new_stub),
        );
        let found = task_session_for_execution(&new_sessions, execution_run_id, task_id)
            .await
            .unwrap()
            .expect("new execution-keyed session should resolve");
        assert_eq!(found.session_id, execution_run_id);

        let legacy_run_id = Uuid::new_v4();
        let legacy_stub = Arc::new(LookupStub {
            records: HashMap::from([(task_id, session_record(task_id, task_id, None))]),
        });
        let legacy_sessions = crate::HarnessSessions::new(
            legacy_stub.clone(),
            crate::session::SessionEventWriter::spawn(legacy_stub),
        );
        let found = task_session_for_execution(&legacy_sessions, legacy_run_id, task_id)
            .await
            .unwrap()
            .expect("legacy task-keyed session should still resolve");
        assert_eq!(found.session_id, task_id);
    }

    #[tokio::test]
    async fn task_session_lookup_prefers_new_execution_row_over_legacy_task_row() {
        let task_id = Uuid::new_v4();
        let execution_run_id = Uuid::new_v4();
        let stub = Arc::new(LookupStub {
            records: HashMap::from([
                (task_id, session_record(task_id, task_id, None)),
                (
                    execution_run_id,
                    session_record(execution_run_id, task_id, Some(execution_run_id)),
                ),
            ]),
        });
        let sessions = crate::HarnessSessions::new(
            stub.clone(),
            crate::session::SessionEventWriter::spawn(stub),
        );

        let found = task_session_for_execution(&sessions, execution_run_id, task_id)
            .await
            .unwrap()
            .expect("execution-keyed session should win");
        assert_eq!(found.session_id, execution_run_id);
        assert_eq!(found.execution_run_id, Some(execution_run_id));
    }

    #[tokio::test]
    async fn failure_code_reads_the_execution_run_transcript_not_the_parent_task() {
        let execution_run_id = Uuid::new_v4();
        let task_id = Uuid::new_v4();
        let stub = Arc::new(TranscriptStub {
            transcripts: Mutex::new(HashMap::from([(
                execution_run_id,
                vec![SessionTranscriptEvent {
                    session_id: execution_run_id,
                    turn_id: None,
                    seq: 1,
                    recorded_at: Utc::now(),
                    payload: SessionTranscriptEventPayload::ConversationMessage {
                        message: nenjo_models::ConversationMessage::chat(
                            nenjo_models::ChatMessage::user("work already started"),
                        ),
                    },
                }],
            )])),
        });
        let sessions = crate::HarnessSessions::new(
            stub.clone(),
            crate::session::SessionEventWriter::spawn(stub.clone()),
        );

        assert_eq!(
            failure_code(&sessions, execution_run_id, "boom").await,
            TaskTerminalReason::Internal
        );
        assert_eq!(
            failure_code(&sessions, task_id, "boom").await,
            TaskTerminalReason::FailedBeforeStart
        );
    }

    #[test]
    fn failure_classification_distinguishes_pre_start_and_provider_errors() {
        assert_eq!(
            classify_failure("boom", false),
            TaskTerminalReason::FailedBeforeStart
        );
        assert_eq!(classify_failure("boom", true), TaskTerminalReason::Internal);
        assert_eq!(
            classify_failure(
                "root executions: queue deadline exceeded after 300 seconds (capacity 5, waited 300038ms)",
                true
            ),
            TaskTerminalReason::QueueTimeout
        );
        assert_eq!(
            classify_failure(
                "root executions: queue is full (maximum 8 waiting requests)",
                true
            ),
            TaskTerminalReason::QueueFull
        );
        assert_eq!(
            classify_failure("model provider returned 500", true),
            TaskTerminalReason::ModelProviderError
        );
        assert_eq!(
            classify_failure("token budget exhausted", true),
            TaskTerminalReason::BudgetExhausted
        );
    }

    #[test]
    fn task_session_upsert_uses_execution_run_id_as_session_identity() {
        let task_id = Uuid::new_v4();
        let first_run = Uuid::new_v4();
        let second_run = Uuid::new_v4();
        let upsert = |session_id| {
            task_session_upsert_event(TaskSessionUpsert {
                session_id,
                task_id,
                status: SessionStatus::Active,
                project: Some("core".to_string()),
                agent: Some("tester".to_string()),
                routine: None,
                execution_run_id: session_id,
                memory_namespace: None,
                metadata: serde_json::Value::Null,
            })
        };
        let first = upsert(first_run);
        let second = upsert(second_run);
        let session_id = |event: &SessionRuntimeEvent| match event {
            SessionRuntimeEvent::SessionUpsert(upsert) => upsert.session_id,
            _ => panic!("expected session upsert"),
        };
        assert_eq!(session_id(&first), first_run);
        assert_eq!(session_id(&second), second_run);
        assert_ne!(session_id(&first), session_id(&second));
        match first {
            SessionRuntimeEvent::SessionUpsert(upsert) => {
                assert_eq!(upsert.task_id, Some(task_id));
                assert_eq!(upsert.execution_run_id, Some(first_run));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn routine_step_session_uses_step_run_id_with_parent_task_metadata() {
        let parent_task_id = Uuid::new_v4();
        let step_run_id = Uuid::new_v4();
        let execution_run_id = Uuid::new_v4();
        let event = routine_step_session_upsert_event(&RoutineStepSessionRecord {
            parent_task_id,
            step_run_id,
            step_slug: "agent_step",
            step_name: "Agent Step",
            project_slug: "demo",
            routine_slug: Some("daily_routine"),
            execution_run_id,
            agent_slug: Some("nenji"),
            agent_name: Some("Nenji"),
            memory_namespace: Some("demo-memory"),
        });

        let SessionRuntimeEvent::SessionUpsert(upsert) = event else {
            panic!("expected routine step session upsert");
        };
        assert_eq!(upsert.session_id, step_run_id);
        assert_eq!(upsert.task_id, Some(parent_task_id));
        assert_eq!(upsert.parent_session_id, Some(parent_task_id));
        assert_eq!(upsert.execution_run_id, Some(execution_run_id));
        assert_eq!(upsert.agent.as_deref(), Some("nenji"));
        assert_eq!(upsert.routine.as_deref(), Some("daily_routine"));
        assert_eq!(
            upsert.metadata["parent_task_id"],
            parent_task_id.to_string()
        );
        assert_eq!(upsert.metadata["step_run_id"], step_run_id.to_string());
        assert_eq!(upsert.metadata["step_slug"], "agent_step");
    }

    #[test]
    fn routine_run_sessions_receive_a_filterable_system_agent_identity() {
        assert_eq!(
            task_session_agent(None, Some("pre-open")).as_deref(),
            Some("routine:pre-open")
        );
        assert_eq!(
            task_session_agent(Some("analyst"), Some("pre-open")).as_deref(),
            Some("analyst")
        );
    }

    #[test]
    fn routine_step_failure_events_carry_the_structured_reason_and_summary() {
        let event = routine_step_failure_events(
            &RoutineStepSessionRecord {
                parent_task_id: Uuid::new_v4(),
                step_run_id: Uuid::new_v4(),
                step_slug: "research_edgar",
                step_name: "Research EDGAR",
                project_slug: "demo",
                routine_slug: Some("daily"),
                execution_run_id: Uuid::new_v4(),
                agent_slug: Some("analyst"),
                agent_name: Some("Analyst"),
                memory_namespace: None,
            },
            false,
            TaskTerminalReason::QueueTimeout,
            "root executions: queue deadline exceeded after 300 seconds (capacity 5, waited 300038ms)",
        );
        assert!(matches!(
            event[0],
            SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                payload: SessionTranscriptEventPayload::SessionFailed { ref code, ref summary },
                ..
            }) if code == "queue_timeout" && summary.contains("capacity 5")
        ));
        assert!(matches!(
            event[1],
            SessionRuntimeEvent::Terminal(SessionTerminal {
                status: SessionStatus::Failed,
                ref reason_code,
                ref reason_summary,
                ..
            }) if reason_code == "queue_timeout" && reason_summary.contains("waited 300038ms")
        ));
    }
}
