use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use dashmap::DashMap;
use nenjo_eventbus::ReceivedEnvelope;
use nenjo_events::{Command, Response, StreamEvent, TaskScheduleAssignment};
use nenjo_harness::local_runtime::FileTaskRuntimeStore;
use nenjo_harness::{EnqueueOutcome, TaskRuntime, TaskSchedule};
use nenjo_secure_envelope::{DecodingError, ReceivedInput, SecureEnvelopeBus};
use serde_json::json;
use thiserror::Error;
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::runtime::WorkerRuntime;
use crate::task_runtime_adapter::{
    PendingTaskArtifacts, TaskRuntimeWatchLookup, TaskSchedulePrepareError, WorkerTaskExecutor,
    persist_schedule_cache, task_execution_update, task_runtime_responses, task_submission,
};

#[derive(Debug, Clone)]
pub(crate) struct RoutedResponse {
    target: ResponseTarget,
    response: Response,
    queued_at: Instant,
}

#[derive(Debug, Clone, Copy)]
enum ResponseTarget {
    Actor(Uuid),
    System { org_id: Uuid },
}

#[derive(Clone)]
pub struct ResponseSender {
    tx: tokio::sync::mpsc::Sender<RoutedResponse>,
    target: ResponseTarget,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[error("response channel is closed or at capacity")]
pub struct ResponseSenderError;

impl ResponseSender {
    pub(crate) fn for_actor(
        tx: tokio::sync::mpsc::Sender<RoutedResponse>,
        actor_user_id: Uuid,
    ) -> Self {
        Self {
            tx,
            target: ResponseTarget::Actor(actor_user_id),
        }
    }

    fn system(tx: tokio::sync::mpsc::Sender<RoutedResponse>, org_id: Uuid) -> Self {
        Self {
            tx,
            target: ResponseTarget::System { org_id },
        }
    }

    pub fn send(&self, response: Response) -> Result<(), ResponseSenderError> {
        let response_label = response.to_string();
        match self.tx.try_send(RoutedResponse {
            target: self.target,
            response,
            queued_at: Instant::now(),
        }) {
            Ok(()) => Ok(()),
            Err(error) => {
                let channel_closed =
                    matches!(error, tokio::sync::mpsc::error::TrySendError::Closed(_));
                warn!(
                    response = %response_label,
                    queue_depth = self.tx.max_capacity().saturating_sub(self.tx.capacity()),
                    queue_capacity = self.tx.max_capacity(),
                    channel_closed,
                    "Worker response queue rejected an event"
                );
                Err(ResponseSenderError)
            }
        }
    }
}

impl crate::handlers::ResponseSender for ResponseSender {
    fn send(&self, response: Response) -> Result<()> {
        ResponseSender::send(self, response).map_err(anyhow::Error::from)?;
        Ok(())
    }
}

pub(crate) type SeenMessageIds = Arc<DashMap<Uuid, Instant>>;

pub(crate) const SEEN_MESSAGE_TTL: Duration = Duration::from_secs(600);

pub(crate) fn new_seen_message_ids() -> SeenMessageIds {
    Arc::new(DashMap::new())
}

fn error_chain(error: &anyhow::Error) -> String {
    error
        .chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

fn mark_message_seen(seen: &SeenMessageIds, message_id: Uuid) -> bool {
    let now = Instant::now();
    seen.retain(|_, inserted_at| now.duration_since(*inserted_at) <= SEEN_MESSAGE_TTL);
    seen.insert(message_id, now).is_none()
}

fn response_for_decode_failure(failure: &DecodingError) -> Option<Response> {
    let session_id = failure.session_id?;
    Some(Response::AgentResponse {
        session_id: Some(session_id),
        payload: StreamEvent::Error {
            message: "Execution failed".to_string(),
            payload: Some(json!({
                "code": failure.code,
                "message": failure.message,
            })),
            encrypted_payload: None,
        },
    })
}

fn ack_received_envelope(received: ReceivedEnvelope, message_id: Uuid, context: &'static str) {
    tokio::spawn(async move {
        if let Err(error) = received.ack().await {
            warn!(%message_id, %context, %error, "Failed to ack worker command");
        }
    });
}

fn log_join_result(task: &'static str, result: std::result::Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        if error.is_cancelled() {
            debug!(task, "Worker background task cancelled");
        } else {
            error!(task, error = %error, "Worker background task failed");
        }
    }
}

#[derive(Debug)]
enum TaskScheduleSyncOutcome {
    Applied,
    Rejected(anyhow::Error),
    Retry(anyhow::Error),
}

async fn apply_task_schedule_sync<F, Fut>(
    prepared: std::result::Result<
        (Vec<TaskScheduleAssignment>, Vec<TaskSchedule>),
        TaskSchedulePrepareError,
    >,
    cache_path: &Path,
    cron_capable: bool,
    replace_schedules: F,
) -> TaskScheduleSyncOutcome
where
    F: FnOnce(Vec<TaskSchedule>) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let (hydrated, active_schedules) = match prepared {
        Ok(prepared) => prepared,
        Err(error) if error.is_retryable() => {
            return TaskScheduleSyncOutcome::Retry(anyhow::Error::new(error));
        }
        Err(error) => {
            return TaskScheduleSyncOutcome::Rejected(anyhow::Error::new(error));
        }
    };
    if let Err(error) = persist_schedule_cache(cache_path, &hydrated) {
        return TaskScheduleSyncOutcome::Retry(error.context("persist task schedule cache"));
    }
    if cron_capable && let Err(error) = replace_schedules(active_schedules).await {
        return TaskScheduleSyncOutcome::Retry(error.context("activate task schedules"));
    }
    TaskScheduleSyncOutcome::Applied
}

#[derive(Debug, Clone)]
pub struct WorkerEventLoopContext {
    pub org_id: Uuid,
    pub capabilities: Vec<nenjo_events::Capability>,
}

pub(crate) async fn run<T>(
    runtime: &WorkerRuntime,
    mut bus: SecureEnvelopeBus<T>,
    ctx: WorkerEventLoopContext,
) -> Result<()>
where
    T: nenjo_eventbus::Transport + 'static,
{
    let worker_id = bus.transport().worker_id();
    let org_id = ctx.org_id;
    let capabilities = ctx.capabilities.clone();

    info!("Subscribing to eventbus");
    debug!(
        org_id = %ctx.org_id,
        %worker_id,
        ?capabilities,
        "Eventbus subscription details"
    );

    let (response_tx, mut response_rx) = tokio::sync::mpsc::channel::<RoutedResponse>(1024);
    let (command_tx, mut command_rx) = tokio::sync::mpsc::channel::<ReceivedInput>(256);
    let system_response_tx = ResponseSender::system(response_tx.clone(), ctx.org_id);

    let app_version = Some(env!("CARGO_PKG_VERSION").to_string());
    let _ = system_response_tx.send(Response::WorkerRegistered {
        worker_id,
        capabilities: capabilities.clone(),
        version: app_version.clone(),
    });
    let _ = system_response_tx.send(Response::WorkerHeartbeat {
        worker_id,
        capabilities: capabilities.clone(),
        version: app_version.clone(),
    });

    let restore_ctx = runtime.command_context(
        org_id,
        worker_id,
        Uuid::nil(),
        system_response_tx.clone(),
        system_response_tx.clone(),
    );
    runtime.recover_reconcilable_sessions(restore_ctx).await;

    let heartbeat_tx = system_response_tx.clone();
    let heartbeat_shutdown = runtime.shutdown_token();
    let heartbeat_caps = capabilities.clone();
    let seen_message_ids = runtime.seen_message_ids();
    let heartbeat_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(45));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    if heartbeat_tx.send(Response::WorkerHeartbeat {
                        worker_id,
                        capabilities: heartbeat_caps.clone(),
                        version: app_version.clone(),
                    }).is_err() {
                        break;
                    }
                }
                _ = heartbeat_shutdown.cancelled() => break,
            }
        }
    });

    let response_bus = bus.publisher();
    let response_shutdown = runtime.shutdown_token();
    let response_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                msg = response_rx.recv() => {
                    match msg {
                        Some(routed) => {
                            let response_label = routed.response.to_string();
                            let worker_queue_delay = routed.queued_at.elapsed();
                            let response_subject = match routed.target {
                                ResponseTarget::Actor(actor_user_id) => {
                                    nenjo_events::response_subject(
                                        org_id,
                                        actor_user_id,
                                        &routed.response,
                                    )
                                }
                                ResponseTarget::System { org_id } => {
                                    nenjo_events::responses_subject(org_id)
                                }
                            };
                            let publish_started_at = Instant::now();
                            let result = match routed.target {
                                ResponseTarget::Actor(actor_user_id) => {
                                    response_bus.send_response_for(org_id, actor_user_id, routed.response)
                                        .await
                                }
                                ResponseTarget::System { org_id } => {
                                    response_bus.send_system_response(org_id, routed.response).await
                                }
                            };
                            if let Err(e) = result {
                                match routed.target {
                                    ResponseTarget::Actor(actor_user_id) => {
                                        warn!(
                                            %actor_user_id,
                                            %org_id,
                                            subject = %response_subject,
                                            response = %response_label,
                                            error = %e,
                                            "Failed to send response"
                                        );
                                    }
                                    ResponseTarget::System { org_id } => {
                                        warn!(
                                            %org_id,
                                            subject = %response_subject,
                                            response = %response_label,
                                            error = %e,
                                            "Failed to send response"
                                        );
                                    }
                                }
                            } else {
                                let worker_publish = publish_started_at.elapsed();
                                if worker_queue_delay >= Duration::from_millis(100)
                                    || worker_publish >= Duration::from_millis(100)
                                {
                                    debug!(
                                        %org_id,
                                        subject = %response_subject,
                                        response = %response_label,
                                        worker_queue_delay_us = worker_queue_delay.as_micros(),
                                        worker_publish_us = worker_publish.as_micros(),
                                        "Slow worker response delivery"
                                    );
                                }
                            }
                        }
                        None => break,
                    }
                }
                _ = response_shutdown.cancelled() => break,
            }
        }
    });

    let command_shutdown = runtime.shutdown_token();
    let command_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                result = bus.recv_command() => {
                    match result {
                        Ok(Some(item)) => {
                            if command_tx.send(item).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => {
                            warn!("Event bus stream ended");
                            break;
                        }
                        Err(e) => {
                            warn!(error = %e, "Error receiving command");
                        }
                    }
                }
                _ = command_shutdown.cancelled() => break,
            }
        }
    });

    info!("Nenjo harness event loop started");

    let loop_shutdown = runtime.shutdown_token();
    let mut command_tasks = JoinSet::new();
    let (state_dir, max_concurrency, terminal_receipts) = runtime.task_inbox_settings();
    let task_store = Arc::new(FileTaskRuntimeStore::open(state_dir, terminal_receipts)?);
    runtime
        .local_execution_watcher
        .attach_task_source(Arc::new(TaskRuntimeWatchLookup(task_store.clone())));
    let base_context = runtime.command_context(
        org_id,
        worker_id,
        Uuid::nil(),
        system_response_tx.clone(),
        system_response_tx.clone(),
    );
    let pending_task_artifacts: PendingTaskArtifacts = Arc::new(DashMap::new());
    let task_executor = WorkerTaskExecutor {
        base_context,
        response_tx: response_tx.clone(),
        system_response_tx: system_response_tx.clone(),
        pending_artifacts: pending_task_artifacts.clone(),
    };
    let initial_task_executor = task_executor.clone();
    let task_runtime = TaskRuntime::new(
        task_store,
        move |submission, action, cancellation| {
            let task_executor = initial_task_executor.clone();
            async move {
                match action {
                    nenjo_harness::TaskInboxAction::Initial => {
                        task_executor.execute(submission, cancellation).await
                    }
                    nenjo_harness::TaskInboxAction::Continue {
                        request_id,
                        resolution_revision,
                    } => {
                        task_executor
                            .continue_execution(
                                submission,
                                request_id,
                                resolution_revision,
                                cancellation,
                            )
                            .await
                    }
                }
            }
        },
        max_concurrency,
    );
    let cron_capable = capabilities.contains(&nenjo_events::Capability::Cron);
    let schedule_cache_path = runtime.task_schedule_cache_path();
    match runtime
        .prepare_task_schedules(runtime.cached_task_schedules())
        .await
    {
        Ok((hydrated_assignments, schedules)) => {
            persist_schedule_cache(&schedule_cache_path, &hydrated_assignments)
                .context("persist cached task schedules")?;
            let active = if cron_capable { schedules } else { Vec::new() };
            task_runtime
                .replace_schedules(active)
                .await
                .context("activate cached task schedules")?;
        }
        Err(error) => {
            warn!(
                %error,
                "Keeping existing task schedules because the cached snapshot failed validation"
            );
            if !cron_capable {
                task_runtime
                    .replace_schedules(Vec::new())
                    .await
                    .context("clear task schedules for non-cron worker")?;
            }
        }
    }
    let mut task_events = task_runtime.events().await?;
    let task_event_sender = system_response_tx.clone();
    let task_artifact_tx = response_tx.clone();
    let task_event_shutdown = runtime.shutdown_token();
    let task_watch_hook = runtime.local_execution_watcher.clone();
    let task_event_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                event = task_events.recv() => match event {
                    Some(event) => {
                        task_watch_hook.publish_task_transition(task_execution_update(&event.item));
                        let requested_by = event.item.submission.requested_by;
                        let responses = task_runtime_responses(event, &pending_task_artifacts);
                        if task_event_sender.send(responses.lifecycle).is_ok()
                            && let Some(artifacts) = responses.artifacts
                        {
                            let _ = ResponseSender::for_actor(
                                task_artifact_tx.clone(),
                                requested_by,
                            )
                            .send(artifacts);
                        }
                    }
                    None => break,
                },
                _ = task_event_shutdown.cancelled() => break,
            }
        }
    });
    task_runtime.start().await?;

    loop {
        let received = tokio::select! {
            received = command_rx.recv() => received,
            joined = command_tasks.join_next(), if !command_tasks.is_empty() => {
                if let Some(result) = joined {
                    log_join_result("command_handler", result);
                }
                continue;
            }
            _ = loop_shutdown.cancelled() => break,
        };

        let Some(received) = received else {
            break;
        };

        match received {
            ReceivedInput::Command(received) => {
                let source = received.source().cloned();
                let (command, envelope, ack) = received.into_parts();
                let actor_user_id = envelope.user_id;
                let message_id = envelope.message_id;
                if !mark_message_seen(&seen_message_ids, message_id) {
                    ack_received_envelope(ack, message_id, "duplicate_command");
                    warn!(
                        actor_user_id = %actor_user_id,
                        %message_id,
                        command = %command,
                        source = ?source,
                        "Dropping duplicate worker command"
                    );
                    continue;
                }
                let command_label = command.to_string();
                info!(command = %command_label, "Received worker command");
                debug!(
                    actor_user_id = %actor_user_id,
                    %message_id,
                    command = %command_label,
                    source = ?source,
                    "Received worker command details"
                );
                if matches!(&command, Command::OrganizationSettingsSync { .. }) {
                    let Command::OrganizationSettingsSync { settings } = command else {
                        unreachable!("organization settings command matched above")
                    };
                    match runtime.replace_organization_settings(settings) {
                        Ok(()) => {
                            ack_received_envelope(ack, message_id, "organization_settings_cached");
                        }
                        Err(error) => {
                            seen_message_ids.remove(&message_id);
                            warn!(%error, %message_id, "Failed to persist organization settings; leaving delivery unacknowledged");
                        }
                    }
                    continue;
                }
                if matches!(&command, Command::TaskExecute { .. }) {
                    let submission = match task_submission(
                        command,
                        actor_user_id,
                        runtime.organization_timezone(),
                    ) {
                        Ok(submission) => submission,
                        Err(error) => {
                            ack_received_envelope(ack, message_id, "invalid_task_command");
                            warn!(%error, %message_id, "Rejecting invalid task command");
                            continue;
                        }
                    };
                    let task_id = submission.task_id;
                    let execution_run_id = submission.execution_run_id;
                    match task_runtime.submit(submission).await {
                        Ok(
                            EnqueueOutcome::Inserted(_)
                            | EnqueueOutcome::Cancelled(_)
                            | EnqueueOutcome::Duplicate,
                        ) => {
                            ack_received_envelope(ack, message_id, "task_inbox_persisted");
                        }
                        Err(error) => {
                            seen_message_ids.remove(&message_id);
                            warn!(%error, %task_id, %execution_run_id, "Failed to persist task command; leaving delivery unacknowledged");
                        }
                    }
                    continue;
                }
                if let Command::TaskSchedulesSync { schedules } = command {
                    let outcome = apply_task_schedule_sync(
                        runtime.prepare_task_schedules(schedules).await,
                        &schedule_cache_path,
                        cron_capable,
                        |active_schedules| task_runtime.replace_schedules(active_schedules),
                    )
                    .await;
                    match outcome {
                        TaskScheduleSyncOutcome::Applied => {
                            ack_received_envelope(ack, message_id, "task_schedules_cached");
                        }
                        TaskScheduleSyncOutcome::Rejected(error) => {
                            ack_received_envelope(ack, message_id, "invalid_task_schedules");
                            warn!(%error, "Rejecting invalid task schedule snapshot");
                        }
                        TaskScheduleSyncOutcome::Retry(error) => {
                            seen_message_ids.remove(&message_id);
                            warn!(
                                %error,
                                "Failed to apply task schedule snapshot; leaving delivery unacknowledged"
                            );
                        }
                    }
                    continue;
                }
                if let Command::ExecutionCancel { execution_run_id } = command {
                    match task_runtime.cancel(execution_run_id).await {
                        Ok(()) => {
                            ack_received_envelope(ack, message_id, "task_execution_cancelled");
                        }
                        Err(error) => {
                            seen_message_ids.remove(&message_id);
                            warn!(%error, %execution_run_id, "Failed to cancel task execution; leaving delivery unacknowledged");
                        }
                    }
                    continue;
                }
                if let Command::ExecutionContinue {
                    execution_run_id,
                    request_id,
                    resolution_revision,
                } = command
                {
                    match task_runtime
                        .continue_execution(execution_run_id, request_id, resolution_revision)
                        .await
                    {
                        Ok(
                            nenjo_harness::ContinuationOutcome::Queued(_)
                            | nenjo_harness::ContinuationOutcome::Duplicate,
                        ) => {
                            ack_received_envelope(ack, message_id, "task_execution_continue");
                        }
                        Ok(
                            nenjo_harness::ContinuationOutcome::Missing
                            | nenjo_harness::ContinuationOutcome::Inactive,
                        ) => {
                            seen_message_ids.remove(&message_id);
                            warn!(
                                %execution_run_id,
                                %request_id,
                                resolution_revision,
                                "Targeted worker cannot accept continuation; leaving delivery unacknowledged"
                            );
                        }
                        Err(error) => {
                            seen_message_ids.remove(&message_id);
                            error!(
                                %error,
                                %execution_run_id,
                                %request_id,
                                resolution_revision,
                                "Failed to persist task continuation; leaving delivery unacknowledged"
                            );
                        }
                    }
                    continue;
                }
                ack_received_envelope(ack, message_id, "command");

                let ctx = runtime.command_context(
                    org_id,
                    worker_id,
                    actor_user_id,
                    ResponseSender::for_actor(response_tx.clone(), actor_user_id),
                    system_response_tx.clone(),
                );

                command_tasks.spawn(async move {
                    if let Err(e) = crate::handlers::route_command(command, ctx).await {
                        let chain = error_chain(&e);
                        error!(error = %e, error_chain = %chain, "Error handling command");
                    }
                });
            }
            ReceivedInput::DecodeFailure(received) => {
                let source = received.source().cloned();
                let (failure, envelope, ack) = received.into_parts();
                let actor_user_id = envelope.user_id;
                let message_id = envelope.message_id;
                if !mark_message_seen(&seen_message_ids, message_id) {
                    ack_received_envelope(ack, message_id, "duplicate_decode_failure");
                    warn!(
                        actor_user_id = %actor_user_id,
                        %message_id,
                        code = failure.code,
                        source = ?source,
                        "Dropping duplicate decode failure"
                    );
                    continue;
                }
                ack_received_envelope(ack, message_id, "decode_failure");
                if let Some(response) = response_for_decode_failure(&failure) {
                    if response_tx
                        .send(RoutedResponse {
                            target: ResponseTarget::Actor(actor_user_id),
                            response,
                            queued_at: Instant::now(),
                        })
                        .await
                        .is_err()
                    {
                        warn!(
                            actor_user_id = %actor_user_id,
                            code = failure.code,
                            "Failed to queue user-facing decode failure because the response channel closed"
                        );
                    }
                } else {
                    warn!(
                        actor_user_id = %actor_user_id,
                        code = failure.code,
                        "Dropping user-facing decode failure without session context"
                    );
                }
            }
        }
    }

    runtime.cancel_active_executions();
    task_runtime.shutdown();
    command_tasks.abort_all();
    while let Some(result) = command_tasks.join_next().await {
        log_join_result("command_handler", result);
    }
    heartbeat_handle.abort();
    log_join_result("heartbeat", heartbeat_handle.await);
    log_join_result("task_lifecycle_bridge", task_event_handle.await);
    drop(response_tx);
    log_join_result("response_publisher", response_handle.await);
    log_join_result("command_receiver", command_handle.await);

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use dashmap::DashMap;
    use uuid::Uuid;

    use nenjo_events::{
        Response, TaskExecutionTarget, TaskScheduleAssignment, TaskScheduleDefinition,
        TaskScheduleEnd, TaskScheduleRecurrence,
    };

    use super::{
        ResponseSender, SEEN_MESSAGE_TTL, SeenMessageIds, TaskSchedulePrepareError,
        TaskScheduleSyncOutcome, apply_task_schedule_sync, mark_message_seen,
    };

    fn schedule_assignment() -> TaskScheduleAssignment {
        TaskScheduleAssignment {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            authorized_by_user_id: Uuid::new_v4(),
            definition: TaskScheduleDefinition {
                starts_at: "2026-07-17T12:00:00Z".parse().unwrap(),
                timezone: "UTC".to_string(),
                recurrence: TaskScheduleRecurrence::Daily { interval: 1 },
                end: TaskScheduleEnd::Never,
            },
            occurrence_count: 0,
            next_run_at: "2026-07-18T12:00:00Z".to_string(),
            enabled: true,
            project: None,
            target: TaskExecutionTarget::agent("coder"),
            payload: None,
            encrypted_payload: None,
            runnable: true,
            updated_at: "2026-07-17T12:00:00Z".to_string(),
        }
    }

    #[tokio::test]
    async fn invalid_schedule_snapshot_is_rejected_without_changing_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("task_schedules.json");
        std::fs::write(&cache_path, b"existing").unwrap();

        let outcome = apply_task_schedule_sync(
            Err(TaskSchedulePrepareError::Invalid(anyhow::anyhow!(
                "invalid task schedule definition"
            ))),
            &cache_path,
            true,
            |_| async { Ok::<(), anyhow::Error>(()) },
        )
        .await;

        assert!(matches!(outcome, TaskScheduleSyncOutcome::Rejected(_)));
        assert_eq!(std::fs::read(&cache_path).unwrap(), b"existing");
    }

    #[tokio::test]
    async fn cache_persistence_failure_keeps_snapshot_unacknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("task_schedules.json");
        std::fs::write(&cache_path, b"existing").unwrap();
        std::fs::create_dir_all(cache_path.with_extension("json.tmp")).unwrap();

        let outcome = apply_task_schedule_sync(
            Ok((vec![schedule_assignment()], Vec::new())),
            &cache_path,
            true,
            |_| async { Ok::<(), anyhow::Error>(()) },
        )
        .await;

        assert!(matches!(outcome, TaskScheduleSyncOutcome::Retry(_)));
        assert_eq!(std::fs::read(&cache_path).unwrap(), b"existing");
    }

    #[tokio::test]
    async fn retryable_schedule_hydration_failure_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("task_schedules.json");
        std::fs::write(&cache_path, b"existing").unwrap();

        let outcome = apply_task_schedule_sync(
            Err(TaskSchedulePrepareError::Retryable(anyhow::anyhow!(
                "temporary decrypt failure"
            ))),
            &cache_path,
            true,
            |_| async { Ok::<(), anyhow::Error>(()) },
        )
        .await;

        assert!(matches!(outcome, TaskScheduleSyncOutcome::Retry(_)));
        assert_eq!(std::fs::read(&cache_path).unwrap(), b"existing");
    }

    #[test]
    fn response_queue_applies_bounded_backpressure() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sender = ResponseSender::for_actor(tx, Uuid::new_v4());

        assert!(
            sender
                .send(Response::DeliveryReceipt {
                    message_id: "first".to_string(),
                })
                .is_ok()
        );
        assert!(
            sender
                .send(Response::DeliveryReceipt {
                    message_id: "second".to_string(),
                })
                .is_err()
        );
    }

    #[test]
    fn message_dedupe_rejects_seen_message_ids() {
        let seen: SeenMessageIds = Arc::new(DashMap::new());
        let message_id = Uuid::new_v4();

        assert!(mark_message_seen(&seen, message_id));
        assert!(!mark_message_seen(&seen, message_id));
    }

    #[test]
    fn message_dedupe_expires_old_entries() {
        let seen: SeenMessageIds = Arc::new(DashMap::new());
        let old_message_id = Uuid::new_v4();
        let new_message_id = Uuid::new_v4();
        seen.insert(
            old_message_id,
            Instant::now() - SEEN_MESSAGE_TTL - Duration::from_secs(1),
        );

        assert!(mark_message_seen(&seen, new_message_id));
        assert!(!seen.contains_key(&old_message_id));
    }
}
