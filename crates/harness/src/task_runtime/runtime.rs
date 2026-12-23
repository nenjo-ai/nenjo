use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::store::{
    CancellationOutcome, ContinuationOutcome, EnqueueOutcome, OccurrenceOutcome, TaskRuntimeStore,
};
use super::types::{
    TaskExecutionState, TaskExecutorOutcome, TaskInboxAction, TaskInboxItem, TaskRejection,
    TaskRuntimeEvent, TaskSchedule, TaskSubmission, TaskTerminalReason, TaskTrigger,
};

/// Durable inbox, shared concurrency gate, and local schedule coordinator.
pub struct TaskRuntime<S, Execute> {
    inner: Arc<TaskRuntimeInner<S, Execute>>,
}

struct TaskRuntimeInner<S, Execute> {
    store: Arc<S>,
    execute: Execute,
    semaphore: Arc<Semaphore>,
    dispatch_tx: mpsc::UnboundedSender<TaskInboxItem>,
    dispatch_rx: tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<TaskInboxItem>>>,
    events_tx: mpsc::UnboundedSender<TaskRuntimeEvent>,
    events_rx: tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<TaskRuntimeEvent>>>,
    shutdown: CancellationToken,
    running: Mutex<HashMap<uuid::Uuid, CancellationToken>>,
    started: AtomicBool,
}

pub(super) struct PreparedScheduleOccurrence {
    pub(super) schedule_id: uuid::Uuid,
    pub(super) scheduled_for: DateTime<Utc>,
    pub(super) next_run_at: Option<DateTime<Utc>>,
    pub(super) item: TaskInboxItem,
    pub(super) rejection: Option<TaskRejection>,
}

impl<S, Execute> Clone for TaskRuntime<S, Execute> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<S, Execute, ExecuteFuture> TaskRuntime<S, Execute>
where
    S: TaskRuntimeStore + 'static,
    Execute: Fn(TaskSubmission, TaskInboxAction, CancellationToken) -> ExecuteFuture
        + Send
        + Sync
        + 'static,
    ExecuteFuture: Future<Output = Result<TaskExecutorOutcome>> + Send + 'static,
{
    /// Construct an always-active task runtime with a bounded execution limit.
    pub fn new(store: Arc<S>, execute: Execute, max_concurrency: usize) -> Self {
        let (dispatch_tx, dispatch_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        Self {
            inner: Arc::new(TaskRuntimeInner {
                store,
                execute,
                semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
                dispatch_tx,
                dispatch_rx: tokio::sync::Mutex::new(Some(dispatch_rx)),
                events_tx,
                events_rx: tokio::sync::Mutex::new(Some(events_rx)),
                shutdown: CancellationToken::new(),
                running: Mutex::new(HashMap::new()),
                started: AtomicBool::new(false),
            }),
        }
    }

    /// Take the lossless lifecycle stream. A runtime has one host event bridge.
    pub async fn events(&self) -> Result<mpsc::UnboundedReceiver<TaskRuntimeEvent>> {
        self.inner
            .events_rx
            .lock()
            .await
            .take()
            .context("task runtime lifecycle receiver was already taken")
    }

    /// Recover interrupted work and start inbox and schedule coordination.
    pub async fn start(&self) -> Result<()> {
        if self.inner.started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let mut receiver = self
            .inner
            .dispatch_rx
            .lock()
            .await
            .take()
            .context("task runtime dispatch receiver is unavailable")?;
        for item in self.inner.store.recoverable().await? {
            self.emit(item.clone());
            self.inner
                .dispatch_tx
                .send(item)
                .map_err(|_| anyhow!("task runtime stopped during recovery"))?;
        }

        let runtime = self.clone();
        tokio::spawn(async move {
            let mut executions = JoinSet::new();
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    Some(item) = receiver.recv() => {
                        let runtime = runtime.clone();
                        executions.spawn(async move { runtime.execute_item(item).await });
                    }
                    _ = tick.tick() => {
                        if let Err(error) = runtime.evaluate_schedules(Utc::now()).await {
                            warn!(%error, "Failed to evaluate task schedules");
                        }
                    }
                    joined = executions.join_next(), if !executions.is_empty() => {
                        match joined {
                            Some(Ok(Err(error))) => {
                                warn!(%error, "Task inbox execution failed");
                            }
                            Some(Err(error)) => {
                                warn!(%error, "Task inbox execution panicked");
                            }
                            Some(Ok(Ok(()))) | None => {}
                        }
                    }
                    _ = runtime.inner.shutdown.cancelled() => break,
                }
            }
            executions.abort_all();
            while executions.join_next().await.is_some() {}
        });
        Ok(())
    }

    /// Persist a manual or retry submission before returning to its transport.
    pub async fn submit(&self, submission: TaskSubmission) -> Result<EnqueueOutcome> {
        let outcome = self
            .inner
            .store
            .enqueue(TaskInboxItem::queued(submission, Utc::now()))
            .await?;
        if let EnqueueOutcome::Inserted(item) = &outcome {
            self.emit(item.as_ref().clone());
            self.inner
                .dispatch_tx
                .send(item.as_ref().clone())
                .map_err(|_| anyhow!("task runtime is stopped"))?;
        } else if let EnqueueOutcome::Cancelled(item) = &outcome {
            self.emit(item.as_ref().clone());
        }
        Ok(outcome)
    }

    /// Cancel a queued receipt immediately or signal its running host execution.
    pub async fn cancel(&self, execution_run_id: uuid::Uuid) -> Result<()> {
        match self.inner.store.cancel(execution_run_id).await? {
            CancellationOutcome::Queued(item) => self.emit(*item),
            CancellationOutcome::Running(item) => {
                self.emit(*item);
                if let Some(cancellation) =
                    self.running_executions()?.get(&execution_run_id).cloned()
                {
                    cancellation.cancel();
                }
            }
            CancellationOutcome::Recorded | CancellationOutcome::Inactive => {}
        }
        Ok(())
    }

    /// Persist and queue one human-review continuation before transport ACK.
    pub async fn continue_execution(
        &self,
        execution_run_id: uuid::Uuid,
        request_id: uuid::Uuid,
        resolution_revision: u64,
    ) -> Result<ContinuationOutcome> {
        let outcome = self
            .inner
            .store
            .enqueue_continuation(
                execution_run_id,
                TaskInboxAction::Continue {
                    request_id,
                    resolution_revision,
                },
            )
            .await?;
        if let ContinuationOutcome::Queued(item) = &outcome {
            self.emit(item.as_ref().clone());
            self.inner
                .dispatch_tx
                .send(item.as_ref().clone())
                .map_err(|_| anyhow!("task runtime is stopped"))?;
        }
        Ok(outcome)
    }

    /// Replace hydrated definitions while retaining locally advanced unchanged schedules.
    pub async fn replace_schedules(
        &self,
        schedules: Vec<super::types::TaskSchedule>,
    ) -> Result<()> {
        self.inner.store.replace_schedules(schedules).await
    }

    /// Stop local scheduling and queued execution dispatch.
    pub fn shutdown(&self) {
        self.inner.shutdown.cancel();
    }

    fn emit(&self, item: TaskInboxItem) {
        let _ = self.inner.events_tx.send(TaskRuntimeEvent { item });
    }

    async fn execute_item(&self, item: TaskInboxItem) -> Result<()> {
        let _permit = self
            .inner
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .context("task execution semaphore closed")?;
        let execution_run_id = item.submission.execution_run_id;
        let cancellation = CancellationToken::new();
        self.running_executions()?
            .insert(execution_run_id, cancellation.clone());
        let running = match self
            .inner
            .store
            .transition(execution_run_id, TaskExecutionState::Running)
            .await
        {
            Ok(Some(item)) => item,
            Ok(None) => {
                self.remove_running(execution_run_id)?;
                return Ok(());
            }
            Err(error) => {
                self.remove_running(execution_run_id)?;
                return Err(error).context("start queued task");
            }
        };
        self.emit(running.clone());
        let result =
            (self.inner.execute)(running.submission.clone(), running.action, cancellation).await;
        self.remove_running(execution_run_id)?;
        let state = state_from_executor_result(result);
        if let Some(item) = self.inner.store.transition(execution_run_id, state).await? {
            self.emit(item)
        }
        Ok(())
    }

    fn running_executions(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, HashMap<uuid::Uuid, CancellationToken>>> {
        self.inner
            .running
            .lock()
            .map_err(|_| anyhow!("task cancellation registry is poisoned"))
    }

    fn remove_running(&self, execution_run_id: uuid::Uuid) -> Result<()> {
        self.running_executions()?.remove(&execution_run_id);
        Ok(())
    }

    async fn evaluate_schedules(&self, now: DateTime<Utc>) -> Result<()> {
        for schedule in self.inner.store.schedules().await? {
            let schedule_id = schedule.id;
            let task_id = schedule.task_id;
            let occurrences = match prepare_schedules(schedule, now) {
                Ok(occurrences) => occurrences,
                Err(error) => {
                    warn!(
                        %schedule_id,
                        %task_id,
                        %error,
                        "Skipping invalid task schedule"
                    );
                    continue;
                }
            };
            for occurrence in occurrences {
                self.materialize_schedule(occurrence).await?;
            }
        }
        Ok(())
    }

    async fn materialize_schedule(&self, occurrence: PreparedScheduleOccurrence) -> Result<()> {
        match self
            .inner
            .store
            .materialize_occurrence(
                occurrence.schedule_id,
                occurrence.scheduled_for,
                occurrence.next_run_at,
                occurrence.item,
                occurrence.rejection,
            )
            .await?
        {
            OccurrenceOutcome::Enqueued(item) => {
                self.emit(item.as_ref().clone());
                self.inner
                    .dispatch_tx
                    .send(*item)
                    .map_err(|_| anyhow!("task runtime is stopped"))?;
            }
            OccurrenceOutcome::Rejected(item) => self.emit(*item),
            OccurrenceOutcome::Duplicate | OccurrenceOutcome::Stale => {}
        }
        Ok(())
    }
}

/// Expand the due occurrences for one schedule and classify each occurrence as
/// runnable or missed. The most recent due occurrence may run as the single
/// `run_once` catch-up; all earlier occurrences are recorded as missed rows.
/// When a stall outlasts the catch-up cap, every retained occurrence is missed
/// and the schedule advances to the first occurrence after `now` so stale
/// slots cannot be replayed on every tick.
pub(super) fn prepare_schedules(
    schedule: TaskSchedule,
    now: DateTime<Utc>,
) -> Result<Vec<PreparedScheduleOccurrence>> {
    const MAX_CATCH_UP_OCCURRENCES: usize = 512;

    if !schedule.enabled || schedule.next_run_at > now {
        return Ok(Vec::new());
    }
    let timezone: chrono_tz::Tz = schedule
        .definition
        .timezone
        .parse()
        .context("task schedule has an invalid organization timezone")?;
    let mut due = Vec::new();
    let mut scheduled_for = schedule.next_run_at;
    let mut occurrence_count = schedule.occurrence_count;
    let mut truncated = false;
    loop {
        if due.len() >= MAX_CATCH_UP_OCCURRENCES {
            truncated = true;
            break;
        }
        let next_run_at = schedule
            .definition
            .next_after(scheduled_for, occurrence_count.saturating_add(1))
            .context("evaluate task schedule definition")?;
        due.push((scheduled_for, next_run_at));
        let Some(next) = next_run_at else {
            break;
        };
        if next > now {
            break;
        }
        scheduled_for = next;
        occurrence_count = occurrence_count.saturating_add(1);
    }

    let catch_up_next_run_at = if truncated {
        schedule
            .definition
            .next_after(now, occurrence_count.saturating_add(1))
            .context("evaluate task schedule definition")?
    } else {
        None
    };

    let last_index = due.len().saturating_sub(1);
    let mut occurrences = Vec::with_capacity(due.len());
    for (index, (scheduled_for, next_run_at)) in due.into_iter().enumerate() {
        let is_last = index == last_index;
        let next_run_at = if truncated && is_last {
            catch_up_next_run_at
        } else {
            next_run_at
        };
        let execution_run_id =
            uuid::Uuid::new_v5(&schedule.id, scheduled_for.to_rfc3339().as_bytes());
        let submission = TaskSubmission {
            requested_by: schedule.authorized_by,
            task_id: schedule.task_id,
            execution_run_id,
            project: schedule.project.clone(),
            target: schedule.target.clone(),
            content: schedule.content.clone(),
            trigger: TaskTrigger::Schedule {
                schedule_id: schedule.id,
                scheduled_for,
                next_run_at,
                assignment_revision: schedule.revision.clone(),
            },
            timezone,
        };
        let item = TaskInboxItem::queued(submission, now);
        let rejection = if truncated || index < last_index {
            Some(TaskRejection {
                reason: "missed scheduled occurrence (misfire policy run_once)".to_string(),
                terminal_reason: TaskTerminalReason::ScheduleMissed,
            })
        } else {
            (!schedule.runnable).then(|| TaskRejection {
                reason: "task is not runnable".to_string(),
                terminal_reason: TaskTerminalReason::WorkerInboxRejected,
            })
        };
        occurrences.push(PreparedScheduleOccurrence {
            schedule_id: schedule.id,
            scheduled_for,
            next_run_at,
            item,
            rejection,
        });
    }
    Ok(occurrences)
}

fn state_from_executor_result(result: Result<TaskExecutorOutcome>) -> TaskExecutionState {
    match result {
        Ok(TaskExecutorOutcome::Completed) => TaskExecutionState::Completed,
        Ok(TaskExecutorOutcome::Failed {
            error,
            terminal_reason,
        }) => TaskExecutionState::Failed {
            error,
            terminal_reason,
        },
        Ok(TaskExecutorOutcome::Cancelled) => TaskExecutionState::Cancelled,
        Ok(TaskExecutorOutcome::WaitingForHuman) => TaskExecutionState::WaitingForHuman,
        Err(error) => {
            let error = error_chain(&error);
            let terminal_reason = crate::task_session::classify_failure(&error, true);
            TaskExecutionState::Failed {
                error,
                terminal_reason,
            }
        }
    }
}

fn error_chain(error: &anyhow::Error) -> String {
    error
        .chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}
