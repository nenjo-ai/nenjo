//! Runtime observation for executions owned by this worker.
//!
//! Two durable sources are covered:
//!
//! - the local routine engine (per-step progress for routine-targeted
//!   executions), and
//! - the local task-runtime inbox (`TaskExecutionState` transitions for manual,
//!   retry, and scheduled invocations, whatever their target).
//!
//! Both surface the same `watch_execution_run` tool and `task_execution`
//! operation kind. Watches only follow active runs owned by this worker;
//! unavailable runs fail with a typed error naming `queued`,
//! `already_terminal`, or `not_owned`.

use std::collections::HashSet;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use crate::agents::{StartAsyncOperation, current_async_operation_runtime};
use crate::tools::{AsyncControl, AsyncControls, AsyncOperationKind, AsyncOperationStartReceipt};
use crate::{RoutineEvent, Slug, Tool, ToolCategory, ToolOrigin, ToolResult};

static WATCH_OPERATION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Current lifecycle state for a runtime execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeExecutionStatus {
    Running,
    Completed,
    Failed,
}

impl RuntimeExecutionStatus {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

/// Latest routine event included with a runtime progress snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeExecutionEvent {
    Started,
    StepStarted {
        step_slug: Slug,
        step_name: String,
        step_run_id: Uuid,
    },
    StepCompleted {
        step_slug: Slug,
        step_run_id: Uuid,
        duration_ms: u64,
    },
    StepFailed {
        step_slug: Slug,
        step_name: String,
        step_run_id: Uuid,
        error: String,
        duration_ms: u64,
    },
    Finished {
        passed: bool,
    },
    ExecutionQueued {
        title: String,
    },
    ExecutionStarted {
        title: String,
    },
    WaitingForHuman {
        title: String,
    },
    ExecutionFinished {
        title: String,
        passed: bool,
    },
    ExecutionFailed {
        title: String,
        error: String,
    },
    ExecutionCancelled {
        title: String,
    },
}

/// Progress information sufficient for an agent to estimate work remaining.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeExecutionProgress {
    pub execution_run_id: Uuid,
    pub routine: Slug,
    pub status: RuntimeExecutionStatus,
    pub total_steps: usize,
    pub completed_steps: usize,
    pub active_steps: usize,
    pub remaining_steps: usize,
    pub failed_attempts: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_reason: Option<String>,
    pub event: RuntimeExecutionEvent,
}

#[derive(Debug, Serialize)]
struct RuntimeExecutionWatchStarted {
    #[serde(rename = "type")]
    result_type: &'static str,
    #[serde(flatten)]
    operation: AsyncOperationStartReceipt,
    execution_run_id: Uuid,
    progress: RuntimeExecutionProgress,
}

fn terminal_reason(status: RuntimeExecutionStatus) -> String {
    match status {
        RuntimeExecutionStatus::Completed => "completed".to_string(),
        RuntimeExecutionStatus::Failed => "failed".to_string(),
        RuntimeExecutionStatus::Running => "running".to_string(),
    }
}

impl RuntimeExecutionProgress {
    fn summary(&self) -> String {
        match &self.event {
            RuntimeExecutionEvent::Started => format!(
                "Routine {} started with {} steps remaining",
                self.routine, self.remaining_steps
            ),
            RuntimeExecutionEvent::StepStarted { step_name, .. } => format!(
                "Started {step_name}; {} of {} steps complete, {} remaining",
                self.completed_steps, self.total_steps, self.remaining_steps
            ),
            RuntimeExecutionEvent::StepCompleted { step_slug, .. } => format!(
                "Completed {step_slug}; {} of {} steps complete, {} remaining",
                self.completed_steps, self.total_steps, self.remaining_steps
            ),
            RuntimeExecutionEvent::StepFailed { step_name, .. } => format!(
                "Step {step_name} failed; {} steps remain",
                self.remaining_steps
            ),
            RuntimeExecutionEvent::Finished { passed: true } => {
                format!("Routine {} completed", self.routine)
            }
            RuntimeExecutionEvent::Finished { passed: false } => {
                format!("Routine {} failed", self.routine)
            }
            RuntimeExecutionEvent::ExecutionQueued { title } => {
                format!("Task {title} is queued")
            }
            RuntimeExecutionEvent::ExecutionStarted { title } => {
                format!("Task {title} started")
            }
            RuntimeExecutionEvent::WaitingForHuman { title } => {
                format!("Task {title} is waiting for human input")
            }
            RuntimeExecutionEvent::ExecutionFinished {
                title,
                passed: true,
            } => {
                format!("Task {title} completed")
            }
            RuntimeExecutionEvent::ExecutionFinished {
                title,
                passed: false,
            } => {
                format!("Task {title} failed")
            }
            RuntimeExecutionEvent::ExecutionFailed { title, error } => {
                format!("Task {title} failed: {error}")
            }
            RuntimeExecutionEvent::ExecutionCancelled { title } => {
                format!("Task {title} was cancelled")
            }
        }
    }
}

/// Durable state of a local task invocation as observed by watches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskExecutionWatchState {
    /// Inbox receipt exists but execution has not started.
    Queued,
    /// Execution started and has not reached a terminal state.
    Running,
    /// Execution is suspended awaiting a committed human resolution.
    WaitingForHuman,
    /// Execution finished successfully.
    Completed,
    /// Execution failed.
    Failed { error: String },
    /// Execution was cancelled before or during execution.
    Cancelled,
    /// The inbox rejected the invocation (not runnable or overlapping).
    Rejected { reason: String },
}

/// Point-in-time snapshot of one local task invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskExecutionWatch {
    /// Durable execution-run id carried by the task inbox receipt.
    pub execution_run_id: Uuid,
    /// Task title carried by the submission payload.
    pub title: String,
    /// Slug used for progress identification.
    pub label: Slug,
    /// Current lifecycle state of the invocation.
    pub state: TaskExecutionWatchState,
}

/// Transition published when a local task invocation changes state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskExecutionUpdate {
    /// Durable execution-run id carried by the task inbox receipt.
    pub execution_run_id: Uuid,
    /// Task title carried by the submission payload.
    pub title: String,
    /// Slug used for progress identification.
    pub label: Slug,
    /// New durable state.
    pub state: TaskExecutionWatchState,
}

/// Read source for durable local task invocations, attached at startup.
///
/// The worker implements this over its file-backed task-runtime store so
/// watches can resolve the current state when they subscribe. The pump that
/// observes task-runtime transitions feeds ongoing updates through
/// [`LocalRuntimeExecutionWatcher::publish_task_transition`].
#[async_trait]
pub trait TaskRuntimeWatchSource: Send + Sync {
    /// Return the current snapshot for `execution_run_id`, or `None` when this
    /// worker has no task-runtime receipt for the run.
    async fn lookup(&self, execution_run_id: Uuid) -> Result<Option<TaskExecutionWatch>>;
}

/// A point-in-time runtime snapshot followed by latest-state notifications.
pub struct RuntimeExecutionSubscription {
    pub initial: RuntimeExecutionProgress,
    pub updates: watch::Receiver<RuntimeExecutionProgress>,
}

/// Runtime-agnostic source for active execution progress.
#[async_trait]
pub trait RuntimeExecutionWatcher: Send + Sync {
    async fn subscribe(&self, execution_run_id: Uuid) -> Result<RuntimeExecutionSubscription>;

    /// Operation id of a watch already started for this run, if one is active.
    fn watched(&self, _execution_run_id: Uuid) -> Option<String> {
        None
    }

    /// Record that a watch operation was started for this run.
    fn mark_watched(&self, _execution_run_id: Uuid, _operation_id: &str) {}

    /// Record that the watch operation for this run ended.
    fn clear_watched(&self, _execution_run_id: Uuid) {}
}

/// Agent tool that watches executions through one concrete runtime watcher.
pub struct WatchExecutionRunTool<W> {
    watcher: W,
}

impl<W> WatchExecutionRunTool<W> {
    pub fn new(watcher: W) -> Self {
        Self { watcher }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchExecutionRunArgs {
    execution_run_id: Uuid,
}

#[async_trait]
impl<W> Tool for WatchExecutionRunTool<W>
where
    W: RuntimeExecutionWatcher + Clone + 'static,
{
    fn name(&self) -> &str {
        "watch_execution_run"
    }

    fn description(&self) -> &str {
        "Start a model-visible async watch for an active execution (routine or task) owned by this worker. Execution progress is recorded without waking the agent; completion, failure, cancellation, or a human-input request wakes the agent."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_run_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "An active local execution run ID (routine or task) returned by dispatch_task or retry_execution_run."
                }
            },
            "required": ["execution_run_id"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let args: WatchExecutionRunArgs =
            serde_json::from_value(args).context("invalid watch_execution_run arguments")?;
        let output =
            start_runtime_execution_watch(Some(&self.watcher), args.execution_run_id).await?;
        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&output)?.into(),
            error: None,
        })
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Read
    }

    fn origin(&self) -> ToolOrigin {
        ToolOrigin::Host
    }
}

/// Concrete watcher for executions owned by this worker.
///
/// Routine executions are tracked through the routine engine registry; task
/// invocations are tracked through the task-runtime source registered by the
/// worker. Watches prefer the routine registry (per-step progress) and fall
/// back to the task-runtime source.
#[derive(Clone, Default)]
pub struct LocalRuntimeExecutionWatcher {
    routine_entries: Arc<DashMap<Uuid, Arc<LocalRoutineExecutionEntry>>>,
    task_entries: Arc<DashMap<Uuid, Arc<LocalTaskExecutionEntry>>>,
    task_source: Arc<Mutex<Option<Arc<dyn TaskRuntimeWatchSource>>>>,
    watched: Arc<DashMap<Uuid, String>>,
}

struct LocalRoutineExecutionEntry {
    state: Mutex<LocalRoutineExecutionState>,
    updates: watch::Sender<RuntimeExecutionProgress>,
}

struct LocalTaskExecutionEntry {
    state: Mutex<LocalTaskExecutionState>,
    updates: watch::Sender<RuntimeExecutionProgress>,
}

struct LocalTaskExecutionState {
    execution_run_id: Uuid,
    title: String,
    label: Slug,
    status: RuntimeExecutionStatus,
}

impl LocalTaskExecutionState {
    fn snapshot(&self, event: RuntimeExecutionEvent) -> RuntimeExecutionProgress {
        let terminal = self.status.is_terminal();
        let terminal_reason = terminal.then(|| terminal_reason(self.status));
        RuntimeExecutionProgress {
            execution_run_id: self.execution_run_id,
            routine: self.label.clone(),
            status: self.status,
            total_steps: 1,
            completed_steps: usize::from(self.status == RuntimeExecutionStatus::Completed),
            active_steps: usize::from(self.status == RuntimeExecutionStatus::Running),
            remaining_steps: usize::from(!terminal),
            failed_attempts: 0,
            terminal_reason,
            event,
        }
    }
}

struct LocalRoutineExecutionState {
    execution_run_id: Uuid,
    routine: Slug,
    total_steps: usize,
    completed: HashSet<Slug>,
    active: HashSet<Uuid>,
    failed_attempts: usize,
    status: RuntimeExecutionStatus,
}

/// Publisher retained for the lifetime of one local routine execution.
pub struct LocalRuntimeExecutionRegistration {
    execution_run_id: Uuid,
    entry: Arc<LocalRoutineExecutionEntry>,
    registry: Weak<DashMap<Uuid, Arc<LocalRoutineExecutionEntry>>>,
}

/// Map durable task state to the progress DTO and lifecycle status.
fn task_transition(
    update: &TaskExecutionUpdate,
) -> (RuntimeExecutionStatus, RuntimeExecutionEvent) {
    let title = update.title.clone();
    match &update.state {
        TaskExecutionWatchState::Queued => (
            RuntimeExecutionStatus::Running,
            RuntimeExecutionEvent::ExecutionQueued { title },
        ),
        TaskExecutionWatchState::Running => (
            RuntimeExecutionStatus::Running,
            RuntimeExecutionEvent::ExecutionStarted { title },
        ),
        TaskExecutionWatchState::WaitingForHuman => (
            RuntimeExecutionStatus::Running,
            RuntimeExecutionEvent::WaitingForHuman { title },
        ),
        TaskExecutionWatchState::Completed => (
            RuntimeExecutionStatus::Completed,
            RuntimeExecutionEvent::ExecutionFinished {
                title,
                passed: true,
            },
        ),
        TaskExecutionWatchState::Failed { error } => (
            RuntimeExecutionStatus::Failed,
            RuntimeExecutionEvent::ExecutionFailed {
                title,
                error: error.clone(),
            },
        ),
        TaskExecutionWatchState::Cancelled => (
            RuntimeExecutionStatus::Failed,
            RuntimeExecutionEvent::ExecutionCancelled { title },
        ),
        TaskExecutionWatchState::Rejected { reason } => (
            RuntimeExecutionStatus::Failed,
            RuntimeExecutionEvent::ExecutionFailed {
                title,
                error: reason.clone(),
            },
        ),
    }
}

/// Typed unavailability reasons surfaced in watch errors.
fn watch_unavailable(reason: &str, detail: &str) -> anyhow::Error {
    anyhow!("watch_execution_run unavailable [{reason}]: {detail}")
}

impl LocalRuntimeExecutionWatcher {
    pub fn start(
        &self,
        execution_run_id: Uuid,
        routine: Slug,
        total_steps: usize,
    ) -> LocalRuntimeExecutionRegistration {
        let state = LocalRoutineExecutionState {
            execution_run_id,
            routine,
            total_steps,
            completed: HashSet::new(),
            active: HashSet::new(),
            failed_attempts: 0,
            status: RuntimeExecutionStatus::Running,
        };
        let initial = state.snapshot(RuntimeExecutionEvent::Started);
        let (updates, _) = watch::channel(initial);
        let entry = Arc::new(LocalRoutineExecutionEntry {
            state: Mutex::new(state),
            updates,
        });
        self.routine_entries.insert(execution_run_id, entry.clone());
        LocalRuntimeExecutionRegistration {
            execution_run_id,
            entry,
            registry: Arc::downgrade(&self.routine_entries),
        }
    }

    /// Attach the worker's durable task-runtime source used at subscribe time.
    pub fn attach_task_source(&self, source: Arc<dyn TaskRuntimeWatchSource>) {
        *self.task_source.lock() = Some(source);
    }

    /// Publish one durable task-runtime transition to any active watch.
    pub fn publish_task_transition(&self, update: TaskExecutionUpdate) {
        let Some(entry) = self
            .task_entries
            .get(&update.execution_run_id)
            .map(|entry| entry.clone())
        else {
            return;
        };
        let previous = {
            let mut state = entry.state.lock();
            let (status, event) = task_transition(&update);
            state.title = update.title.clone();
            state.label = update.label.clone();
            state.status = status;
            state.snapshot(event)
        };
        entry.updates.send_replace(previous);
        if matches!(
            update.state,
            TaskExecutionWatchState::Completed
                | TaskExecutionWatchState::Failed { .. }
                | TaskExecutionWatchState::Cancelled
                | TaskExecutionWatchState::Rejected { .. }
        ) {
            self.task_entries.remove(&update.execution_run_id);
        }
    }

    fn task_source(&self) -> Option<Arc<dyn TaskRuntimeWatchSource>> {
        self.task_source.lock().clone()
    }

    pub(crate) fn watched_operation(&self, execution_run_id: Uuid) -> Option<String> {
        self.watched
            .get(&execution_run_id)
            .map(|op| op.value().clone())
    }

    fn mark_watched_operation(&self, execution_run_id: Uuid, operation_id: &str) {
        self.watched
            .insert(execution_run_id, operation_id.to_string());
    }

    fn clear_watched_operation(&self, execution_run_id: Uuid) {
        self.watched.remove(&execution_run_id);
    }

    async fn subscribe_task(
        &self,
        watch: TaskExecutionWatch,
    ) -> Result<RuntimeExecutionSubscription> {
        let id = watch.execution_run_id;
        match &watch.state {
            TaskExecutionWatchState::Queued => {
                return Err(watch_unavailable(
                    "queued",
                    &format!(
                        "task execution {id} is queued and has not started yet; watch_execution_run follows active runs"
                    ),
                ));
            }
            TaskExecutionWatchState::Completed
            | TaskExecutionWatchState::Failed { .. }
            | TaskExecutionWatchState::Cancelled
            | TaskExecutionWatchState::Rejected { .. } => {
                return Err(watch_unavailable(
                    "already_terminal",
                    &format!(
                        "task execution {id} is already terminal; runtime watches only follow active runs"
                    ),
                ));
            }
            TaskExecutionWatchState::Running | TaskExecutionWatchState::WaitingForHuman => {}
        }
        let update = TaskExecutionUpdate {
            execution_run_id: id,
            title: watch.title.clone(),
            label: watch.label.clone(),
            state: watch.state,
        };
        let state = LocalTaskExecutionState {
            execution_run_id: id,
            title: update.title.clone(),
            label: update.label.clone(),
            status: task_transition(&update).0,
        };
        let initial = state.snapshot(task_transition(&update).1);
        let (updates_tx, updates) = watch::channel(initial);
        self.task_entries.insert(
            id,
            Arc::new(LocalTaskExecutionEntry {
                state: Mutex::new(state),
                updates: updates_tx,
            }),
        );
        let initial = updates.borrow().clone();
        Ok(RuntimeExecutionSubscription { initial, updates })
    }
}

impl LocalRuntimeExecutionRegistration {
    pub fn publish(&self, event: &RoutineEvent) {
        let mut state = self.entry.state.lock();
        let event = match event {
            RoutineEvent::StepStarted {
                step_slug,
                step_run_id,
                step_name,
                ..
            } => {
                state.active.insert(*step_run_id);
                RuntimeExecutionEvent::StepStarted {
                    step_slug: step_slug.clone(),
                    step_name: step_name.clone(),
                    step_run_id: *step_run_id,
                }
            }
            RoutineEvent::StepCompleted {
                step_slug,
                step_run_id,
                duration_ms,
                ..
            } => {
                state.active.remove(step_run_id);
                state.completed.insert(step_slug.clone());
                RuntimeExecutionEvent::StepCompleted {
                    step_slug: step_slug.clone(),
                    step_run_id: *step_run_id,
                    duration_ms: *duration_ms,
                }
            }
            RoutineEvent::StepFailed {
                step_slug,
                step_run_id,
                step_name,
                error,
                duration_ms,
                ..
            } => {
                state.active.remove(step_run_id);
                state.failed_attempts = state.failed_attempts.saturating_add(1);
                RuntimeExecutionEvent::StepFailed {
                    step_slug: step_slug.clone(),
                    step_name: step_name.clone(),
                    step_run_id: *step_run_id,
                    error: error.clone(),
                    duration_ms: *duration_ms,
                }
            }
            RoutineEvent::Done { result, .. } => {
                state.active.clear();
                state.status = if result.passed {
                    RuntimeExecutionStatus::Completed
                } else {
                    RuntimeExecutionStatus::Failed
                };
                RuntimeExecutionEvent::Finished {
                    passed: result.passed,
                }
            }
            RoutineEvent::AgentEvent { .. } => return,
        };
        let progress = state.snapshot(event);
        drop(state);
        self.entry.updates.send_replace(progress);
    }
}

impl LocalRoutineExecutionState {
    fn snapshot(&self, event: RuntimeExecutionEvent) -> RuntimeExecutionProgress {
        let completed_steps = self.completed.len().min(self.total_steps);
        let remaining_steps = if self.status == RuntimeExecutionStatus::Running {
            self.total_steps.saturating_sub(completed_steps)
        } else {
            0
        };
        RuntimeExecutionProgress {
            execution_run_id: self.execution_run_id,
            routine: self.routine.clone(),
            status: self.status,
            total_steps: self.total_steps,
            completed_steps,
            active_steps: self.active.len(),
            remaining_steps,
            failed_attempts: self.failed_attempts,
            terminal_reason: self
                .status
                .is_terminal()
                .then(|| terminal_reason(self.status)),
            event,
        }
    }
}

impl Drop for LocalRuntimeExecutionRegistration {
    fn drop(&mut self) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        if let Some(entry) = registry.get(&self.execution_run_id)
            && Arc::ptr_eq(entry.value(), &self.entry)
        {
            drop(entry);
            registry.remove(&self.execution_run_id);
        }
    }
}

#[async_trait]
impl RuntimeExecutionWatcher for LocalRuntimeExecutionWatcher {
    async fn subscribe(&self, execution_run_id: Uuid) -> Result<RuntimeExecutionSubscription> {
        if let Some(entry) = self.routine_entries.get(&execution_run_id) {
            let updates = entry.updates.subscribe();
            let initial = updates.borrow().clone();
            if initial.status.is_terminal() {
                return Err(watch_unavailable(
                    "already_terminal",
                    &format!(
                        "routine execution {execution_run_id} is already terminal; runtime watches only follow active runs"
                    ),
                ));
            }
            return Ok(RuntimeExecutionSubscription { initial, updates });
        }
        if let Some(source) = self.task_source() {
            let watch = source.lookup(execution_run_id).await.with_context(|| {
                format!("failed to look up task execution {execution_run_id} in the local task runtime store")
            })?;
            if let Some(watch) = watch {
                let requested = watch.state.clone();
                let subscription = self.subscribe_task(watch).await?;
                // Close the gap between the lookup and entry registration:
                // publish any durable transition that raced this subscribe.
                if let Ok(Some(refreshed)) = source.lookup(execution_run_id).await
                    && refreshed.state != requested
                {
                    self.publish_task_transition(TaskExecutionUpdate {
                        execution_run_id,
                        title: refreshed.title,
                        label: refreshed.label,
                        state: refreshed.state,
                    });
                }
                return Ok(subscription);
            }
        }
        Err(watch_unavailable(
            "not_owned",
            &format!(
                "no local task inbox item and no active local routine execution for run {execution_run_id}; it may be queued, assigned to another worker, already terminal, or target a direct agent outside this worker's task runtime"
            ),
        ))
    }

    fn watched(&self, execution_run_id: Uuid) -> Option<String> {
        self.watched_operation(execution_run_id)
    }

    fn mark_watched(&self, execution_run_id: Uuid, operation_id: &str) {
        self.mark_watched_operation(execution_run_id, operation_id);
    }

    fn clear_watched(&self, execution_run_id: Uuid) {
        self.clear_watched_operation(execution_run_id);
    }
}

/// Register one runtime execution stream as a model-visible async operation.
pub async fn start_runtime_execution_watch<W: RuntimeExecutionWatcher + Clone + Send + 'static>(
    watcher: Option<&W>,
    execution_run_id: Uuid,
) -> Result<Value> {
    let watcher = watcher.context(
        "watch_execution_run is unavailable because this worker has no runtime execution watcher",
    )?;
    if let Some(operation_id) = watcher.watched(execution_run_id) {
        return Ok(json!({
            "result_type": "already_watching",
            "operation_id": operation_id,
            "execution_run_id": execution_run_id,
        }));
    }
    let subscription = watcher.subscribe(execution_run_id).await?;
    let runtime = current_async_operation_runtime().context(
        "watch_execution_run must run inside an agent turn with async operations enabled",
    )?;
    let initial = subscription.initial;
    if initial.status.is_terminal() {
        return Ok(json!({
            "result_type": "already_terminal",
            "execution_run_id": execution_run_id,
            "status": initial.status,
            "terminal_reason": terminal_reason(initial.status),
            "progress": initial,
        }));
    }

    let sequence = WATCH_OPERATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let operation_id = format!("task_execution_{execution_run_id}_{sequence}");
    let controls = AsyncControls::new(AsyncControl::Inspect)
        .with(AsyncControl::Stop)
        .with(AsyncControl::Wait);
    let handle = runtime
        .start(StartAsyncOperation {
            id: operation_id.clone(),
            kind: AsyncOperationKind::TaskExecution,
            label: format!("{} ({execution_run_id})", initial.routine),
            parent_operation_id: None,
            parent_tool_name: Some("watch_execution_run".to_string()),
            started_summary: initial.summary(),
            model_visible: true,
            controls,
        })
        .await;
    watcher.mark_watched(execution_run_id, &operation_id);

    if let RuntimeExecutionEvent::WaitingForHuman { title } = &initial.event {
        handle
            .needs_input(
                format!("Task {title} is waiting for human input"),
                Some(format!("execution_run_id={execution_run_id}")),
            )
            .await;
    }

    let mut updates = subscription.updates;
    let bridge = handle.clone();
    let watch_bridge = watcher.clone();
    let join = tokio::spawn(async move {
        let cancellation = bridge.cancel_token();
        loop {
            tokio::select! {
                _ = cancellation.cancelled() => break,
                changed = updates.changed() => {
                    if changed.is_err() {
                        bridge.fail(format!(
                            "Runtime execution {execution_run_id} ended before a terminal event; it may have been cancelled or the worker stopped"
                        )).await;
                        break;
                    }
                    let progress = updates.borrow_and_update().clone();
                    let output = serde_json::to_value(&progress).ok();
                    match progress.status {
                        RuntimeExecutionStatus::Running => {
                            match &progress.event {
                                RuntimeExecutionEvent::WaitingForHuman { title } => {
                                    bridge
                                        .needs_input(
                                            format!(
                                                "Task {title} is waiting for human input"
                                            ),
                                            Some(format!("execution_run_id={execution_run_id}")),
                                        )
                                        .await;
                                }
                                _ => {
                                    bridge
                                        .progress(
                                            progress.summary(),
                                            serde_json::to_string(&progress).ok(),
                                        )
                                        .await;
                                }
                            }
                        }
                        RuntimeExecutionStatus::Completed => {
                            bridge.complete(progress.summary(), output).await;
                            break;
                        }
                        RuntimeExecutionStatus::Failed => {
                            bridge.fail(progress.summary()).await;
                            break;
                        }
                    }
                }
            }
        }
        watch_bridge.clear_watched(execution_run_id);
    });
    handle.attach_join(join).await;

    Ok(serde_json::to_value(RuntimeExecutionWatchStarted {
        result_type: "operation_started",
        operation: AsyncOperationStartReceipt::new(
            operation_id,
            AsyncOperationKind::TaskExecution,
            controls,
        ),
        execution_run_id,
        progress: initial,
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::async_ops::AsyncOpWaitFilter;
    use crate::agents::{AsyncOpManager, AsyncOperationRuntime, scope_async_operation_runtime};
    use crate::routines::StepResult;
    use crate::tools::AsyncOperationKind;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    #[test]
    fn terminal_reason_distinguishes_completed_and_failed_runs() {
        assert_eq!(
            terminal_reason(RuntimeExecutionStatus::Completed),
            "completed"
        );
        assert_eq!(terminal_reason(RuntimeExecutionStatus::Failed), "failed");
        assert_eq!(terminal_reason(RuntimeExecutionStatus::Running), "running");
    }

    #[derive(Default)]
    struct MockTaskSource {
        items: StdMutex<HashMap<Uuid, TaskExecutionWatch>>,
    }

    impl MockTaskSource {
        fn insert(&self, item: TaskExecutionWatch) {
            self.items
                .lock()
                .unwrap()
                .insert(item.execution_run_id, item);
        }
    }

    #[async_trait]
    impl TaskRuntimeWatchSource for MockTaskSource {
        async fn lookup(&self, execution_run_id: Uuid) -> Result<Option<TaskExecutionWatch>> {
            Ok(self.items.lock().unwrap().get(&execution_run_id).cloned())
        }
    }

    fn task_watch(
        execution_run_id: Uuid,
        title: &str,
        state: TaskExecutionWatchState,
    ) -> TaskExecutionWatch {
        TaskExecutionWatch {
            execution_run_id,
            title: title.to_string(),
            label: Slug::parse("weekly-gmail-inbox-sweep").unwrap(),
            state,
        }
    }

    fn attach(watcher: &LocalRuntimeExecutionWatcher, source: &Arc<MockTaskSource>) {
        watcher.attach_task_source(source.clone());
    }

    #[tokio::test]
    async fn local_watcher_reports_step_counts_and_a_clear_missing_run_error() {
        let watcher = LocalRuntimeExecutionWatcher::default();
        let run_id = Uuid::new_v4();
        let error = watcher.subscribe(run_id).await.err().unwrap();
        assert!(error.to_string().contains("not_owned"), "{error}");

        let registration = watcher.start(run_id, Slug::parse("release-check").unwrap(), 2);
        let mut subscription = watcher.subscribe(run_id).await.unwrap();
        registration.publish(&RoutineEvent::StepCompleted {
            step_slug: Slug::parse("test").unwrap(),
            step_run_id: Uuid::new_v4(),
            result: StepResult::default(),
            duration_ms: 12,
        });
        subscription.updates.changed().await.unwrap();
        let progress = subscription.updates.borrow_and_update().clone();
        assert_eq!(progress.completed_steps, 1);
        assert_eq!(progress.remaining_steps, 1);
    }

    #[tokio::test]
    async fn subscribe_prefers_routine_registry_when_both_sources_have_the_run() {
        let source = Arc::new(MockTaskSource::default());
        let watcher = LocalRuntimeExecutionWatcher::default();
        attach(&watcher, &source);
        let run_id = Uuid::new_v4();
        source.insert(task_watch(
            run_id,
            "Weekly sweep",
            TaskExecutionWatchState::Running,
        ));
        let registration = watcher.start(run_id, Slug::parse("release-check").unwrap(), 2);
        let subscription = watcher.subscribe(run_id).await.unwrap();
        let step_run_id = Uuid::new_v4();
        registration.publish(&RoutineEvent::StepCompleted {
            step_slug: Slug::parse("lint").unwrap(),
            step_run_id,
            result: StepResult::default(),
            duration_ms: 4,
        });
        // Step-level progress comes from the routine engine, not the inbox.
        let mut subscription = subscription;
        subscription.updates.changed().await.unwrap();
        let progress = subscription.updates.borrow_and_update().clone();
        assert_eq!(progress.total_steps, 2);
        assert_eq!(
            progress.event,
            RuntimeExecutionEvent::StepCompleted {
                step_slug: Slug::parse("lint").unwrap(),
                step_run_id,
                duration_ms: 4,
            }
        );
        drop(registration);
    }

    #[tokio::test]
    async fn task_subscribe_maps_states() {
        let source = Arc::new(MockTaskSource::default());
        let watcher = LocalRuntimeExecutionWatcher::default();
        attach(&watcher, &source);

        // Running subscribes; progress carries a task-shaped event.
        let run_id = Uuid::new_v4();
        source.insert(task_watch(
            run_id,
            "Weekly Gmail sweep",
            TaskExecutionWatchState::Running,
        ));
        let subscription = watcher.subscribe(run_id).await.unwrap();
        assert_eq!(subscription.initial.total_steps, 1);
        assert_eq!(subscription.initial.remaining_steps, 1);
        assert!(matches!(
            subscription.initial.event,
            RuntimeExecutionEvent::ExecutionStarted { .. }
        ));

        // WaitingForHuman subscribes too.
        let waiting_id = Uuid::new_v4();
        source.insert(task_watch(
            waiting_id,
            "Weekly Gmail sweep",
            TaskExecutionWatchState::WaitingForHuman,
        ));
        let subscription = watcher.subscribe(waiting_id).await.unwrap();
        assert!(matches!(
            subscription.initial.event,
            RuntimeExecutionEvent::WaitingForHuman { .. }
        ));

        // Queued and terminal receipts are typed errors, not subscriptions.
        let queued_id = Uuid::new_v4();
        source.insert(task_watch(
            queued_id,
            "Queued sweep",
            TaskExecutionWatchState::Queued,
        ));
        let error = watcher.subscribe(queued_id).await.err().unwrap();
        assert!(error.to_string().contains("queued"), "{error}");

        let terminal_id = Uuid::new_v4();
        source.insert(task_watch(
            terminal_id,
            "Done sweep",
            TaskExecutionWatchState::Completed,
        ));
        let error = watcher.subscribe(terminal_id).await.err().unwrap();
        assert!(error.to_string().contains("already_terminal"), "{error}");

        let failed_id = Uuid::new_v4();
        source.insert(task_watch(
            failed_id,
            "Failed sweep",
            TaskExecutionWatchState::Failed {
                error: "provider timeout".to_string(),
            },
        ));
        let error = watcher.subscribe(failed_id).await.err().unwrap();
        assert!(error.to_string().contains("already_terminal"), "{error}");

        // Rejected intents surface the store's reason text.
        let rejected_id = Uuid::new_v4();
        source.insert(task_watch(
            rejected_id,
            "Overlapping sweep",
            TaskExecutionWatchState::Rejected {
                reason: "task already has a queued or running execution".to_string(),
            },
        ));
        let error = watcher.subscribe(rejected_id).await.err().unwrap();
        assert!(error.to_string().contains("already_terminal"), "{error}");
    }

    #[tokio::test]
    async fn publish_task_transition_moves_watch_to_terminal() {
        let source = Arc::new(MockTaskSource::default());
        let watcher = LocalRuntimeExecutionWatcher::default();
        attach(&watcher, &source);
        let run_id = Uuid::new_v4();
        source.insert(task_watch(
            run_id,
            "Weekly sweep",
            TaskExecutionWatchState::Running,
        ));
        let mut subscription = watcher.subscribe(run_id).await.unwrap();

        watcher.publish_task_transition(TaskExecutionUpdate {
            execution_run_id: run_id,
            title: "Weekly sweep".to_string(),
            label: Slug::parse("weekly-gmail-inbox-sweep").unwrap(),
            state: TaskExecutionWatchState::Completed,
        });
        subscription.updates.changed().await.unwrap();
        let progress = subscription.updates.borrow_and_update().clone();
        assert_eq!(progress.status, RuntimeExecutionStatus::Completed);
        assert_eq!(progress.completed_steps, 1);
        assert_eq!(progress.remaining_steps, 0);

        // Terminal publication removes the watch entry; a fresh subscribe
        // against the (updated) durable receipt reports the terminal state.
        source.insert(task_watch(
            run_id,
            "Weekly sweep",
            TaskExecutionWatchState::Completed,
        ));
        let error = watcher.subscribe(run_id).await.err().unwrap();
        assert!(error.to_string().contains("already_terminal"));
    }

    #[tokio::test]
    async fn cancelled_task_publication_fails_the_watch() {
        let source = Arc::new(MockTaskSource::default());
        let watcher = LocalRuntimeExecutionWatcher::default();
        attach(&watcher, &source);
        let run_id = Uuid::new_v4();
        source.insert(task_watch(
            run_id,
            "Weekly sweep",
            TaskExecutionWatchState::Running,
        ));
        let mut subscription = watcher.subscribe(run_id).await.unwrap();

        watcher.publish_task_transition(TaskExecutionUpdate {
            execution_run_id: run_id,
            title: "Weekly sweep".to_string(),
            label: Slug::parse("weekly-gmail-inbox-sweep").unwrap(),
            state: TaskExecutionWatchState::Cancelled,
        });
        subscription.updates.changed().await.unwrap();
        let progress = subscription.updates.borrow_and_update().clone();
        assert_eq!(progress.status, RuntimeExecutionStatus::Failed);
        assert_eq!(
            progress.event,
            RuntimeExecutionEvent::ExecutionCancelled {
                title: "Weekly sweep".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn start_runtime_execution_watch_wakes_wait_on_task_terminal() {
        let source = Arc::new(MockTaskSource::default());
        let watcher = LocalRuntimeExecutionWatcher::default();
        attach(&watcher, &source);
        let run_id = Uuid::new_v4();
        source.insert(task_watch(
            run_id,
            "Weekly sweep",
            TaskExecutionWatchState::Running,
        ));

        let manager = AsyncOpManager::new();
        let runtime = AsyncOperationRuntime::new(manager.clone());
        let output = scope_async_operation_runtime(runtime, async {
            let receipt = start_runtime_execution_watch(Some(&watcher), run_id)
                .await
                .unwrap();
            let receipt_json = receipt.clone();
            assert_eq!(receipt["type"], "operation_started", "{receipt_json}");
            assert_eq!(receipt["kind"], "task_execution");
            manager
                .drain_signals(AsyncOpWaitFilter::kind(Some(
                    AsyncOperationKind::TaskExecution,
                )))
                .await;

            // Idempotent: watching the same run again returns already_watching.
            let repeat = start_runtime_execution_watch(Some(&watcher), run_id)
                .await
                .unwrap();
            assert_eq!(repeat["result_type"], "already_watching");
            assert_eq!(repeat["operation_id"], receipt["operation_id"]);

            watcher.publish_task_transition(TaskExecutionUpdate {
                execution_run_id: run_id,
                title: "Weekly sweep".to_string(),
                label: Slug::parse("weekly-gmail-inbox-sweep").unwrap(),
                state: TaskExecutionWatchState::Completed,
            });

            let result = manager
                .wait(
                    1,
                    AsyncOpWaitFilter::kind(Some(AsyncOperationKind::TaskExecution)),
                )
                .await;
            assert_eq!(result.woken_by, "operation_result");
            assert_eq!(result.updates[0].kind, "task_execution");
            receipt_json
        })
        .await;
        assert_eq!(output["execution_run_id"], run_id.to_string());
    }
}
