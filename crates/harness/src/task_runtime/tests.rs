#[cfg(feature = "local-runtime")]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[cfg(feature = "local-runtime")]
use anyhow::Result;
use chrono::{DateTime, Utc};
use nenjo_events::{
    TaskScheduleDefinition, TaskScheduleEnd, TaskScheduleIntervalUnit, TaskScheduleRecurrence,
};
#[cfg(feature = "local-runtime")]
use tempfile::tempdir;
#[cfg(feature = "local-runtime")]
use tokio::sync::Notify;
#[cfg(feature = "local-runtime")]
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[cfg(feature = "local-runtime")]
use super::{
    ContinuationOutcome, TaskExecutorOutcome, TaskInboxAction, TaskRuntime, TaskSubmission,
    TaskTerminalReason, TaskTrigger,
};
use super::{TaskContent, TaskExecutionTarget, TaskSchedule};
#[cfg(feature = "local-runtime")]
use crate::local_runtime::FileTaskRuntimeStore;

fn definition(recurrence: TaskScheduleRecurrence) -> TaskScheduleDefinition {
    TaskScheduleDefinition {
        starts_at: "2026-07-15T12:00:00Z".parse().unwrap(),
        timezone: "UTC".to_string(),
        recurrence,
        end: TaskScheduleEnd::Never,
    }
}

fn schedule(definition: TaskScheduleDefinition) -> TaskSchedule {
    TaskSchedule {
        id: Uuid::new_v4(),
        task_id: Uuid::new_v4(),
        authorized_by: Uuid::new_v4(),
        definition,
        next_run_at: "2026-07-15T12:00:00Z".parse().unwrap(),
        occurrence_count: 0,
        enabled: true,
        runnable: true,
        project: None,
        target: TaskExecutionTarget::agent("coder"),
        content: TaskContent {
            title: "task".to_string(),
            instructions: "work".to_string(),
            slug: None,
            labels: Vec::new(),
            status: None,
            priority: None,
            artifacts: Vec::new(),
        },
        revision: "1".to_string(),
    }
}

#[test]
fn schedule_preserves_the_canonical_definition_in_persistence() {
    let schedule = schedule(definition(TaskScheduleRecurrence::Daily { interval: 1 }));
    let value = serde_json::to_value(&schedule).unwrap();
    assert_eq!(value["definition"]["recurrence"]["frequency"], "daily");
    let restored: TaskSchedule = serde_json::from_value(value).unwrap();
    assert_eq!(restored.definition, schedule.definition);
}

#[test]
fn structured_finite_schedule_reports_no_next_occurrence() {
    let starts_at: DateTime<Utc> = "2026-07-15T12:00:00Z".parse().unwrap();
    let schedule = schedule(TaskScheduleDefinition {
        starts_at,
        timezone: "UTC".to_string(),
        recurrence: TaskScheduleRecurrence::Daily { interval: 1 },
        end: TaskScheduleEnd::After { occurrences: 1 },
    });
    assert_eq!(schedule.definition.next_after(starts_at, 1).unwrap(), None);
}

#[cfg(feature = "local-runtime")]
struct TrackingExecutor {
    active: AtomicUsize,
    max_active: AtomicUsize,
    completed: AtomicUsize,
    notify: Notify,
}

#[cfg(feature = "local-runtime")]
struct CancellableExecutor {
    started: Notify,
    release: Notify,
}

#[cfg(feature = "local-runtime")]
impl CancellableExecutor {
    async fn execute(
        &self,
        _submission: TaskSubmission,
        cancellation: CancellationToken,
    ) -> Result<TaskExecutorOutcome> {
        self.started.notify_one();
        cancellation.cancelled().await;
        self.release.notified().await;
        Ok(TaskExecutorOutcome::Cancelled)
    }
}

#[cfg(feature = "local-runtime")]
impl TrackingExecutor {
    async fn execute(
        &self,
        _submission: TaskSubmission,
        _cancellation: CancellationToken,
    ) -> Result<TaskExecutorOutcome> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.completed.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_one();
        Ok(TaskExecutorOutcome::Completed)
    }
}

#[cfg(feature = "local-runtime")]
#[tokio::test]
async fn manual_and_scheduled_tasks_share_one_concurrency_gate() {
    let dir = tempdir().unwrap();
    let store = Arc::new(FileTaskRuntimeStore::open(dir.path().to_path_buf(), 10).unwrap());
    let executor = Arc::new(TrackingExecutor {
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        completed: AtomicUsize::new(0),
        notify: Notify::new(),
    });
    let execute = {
        let executor = executor.clone();
        move |submission, _action, cancellation| {
            let executor = executor.clone();
            async move { executor.execute(submission, cancellation).await }
        }
    };
    let runtime = TaskRuntime::new(store, execute, 1);
    let mut due = schedule(definition(TaskScheduleRecurrence::Interval {
        every: 5,
        unit: nenjo_events::TaskScheduleIntervalUnit::Minutes,
    }));
    due.next_run_at = Utc::now() - chrono::Duration::minutes(1);
    runtime.replace_schedules(vec![due]).await.unwrap();
    runtime.start().await.unwrap();
    runtime
        .submit(TaskSubmission {
            requested_by: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            execution_run_id: Uuid::new_v4(),
            project: None,
            target: TaskExecutionTarget::agent("coder"),
            timezone: chrono_tz::UTC,
            content: TaskContent {
                title: "manual".to_string(),
                instructions: "work".to_string(),
                slug: None,
                labels: Vec::new(),
                status: None,
                priority: None,
                artifacts: Vec::new(),
            },
            trigger: TaskTrigger::Manual,
        })
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while executor.completed.load(Ordering::SeqCst) < 2 {
            executor.notify.notified().await;
        }
    })
    .await
    .unwrap();
    runtime.shutdown();
    assert_eq!(executor.max_active.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "local-runtime")]
#[tokio::test]
async fn handled_executor_failure_is_persisted_as_failed() {
    let dir = tempdir().unwrap();
    let store = Arc::new(FileTaskRuntimeStore::open(dir.path().to_path_buf(), 10).unwrap());
    let runtime = TaskRuntime::new(
        store,
        |_submission, _action, _cancellation| async {
            Ok(TaskExecutorOutcome::Failed {
                error: "expected failure".to_string(),
                terminal_reason: TaskTerminalReason::Internal,
            })
        },
        1,
    );
    let mut events = runtime.events().await.unwrap();
    runtime.start().await.unwrap();
    runtime
        .submit(TaskSubmission {
            requested_by: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            execution_run_id: Uuid::new_v4(),
            project: None,
            target: TaskExecutionTarget::agent("coder"),
            timezone: chrono_tz::UTC,
            content: TaskContent {
                title: "failing task".to_string(),
                instructions: "fail".to_string(),
                slug: None,
                labels: Vec::new(),
                status: None,
                priority: None,
                artifacts: Vec::new(),
            },
            trigger: TaskTrigger::Manual,
        })
        .await
        .unwrap();

    let failed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.expect("task runtime event stream");
            if matches!(event.item.state, super::TaskExecutionState::Failed { .. }) {
                break event.item;
            }
        }
    })
    .await
    .unwrap();
    runtime.shutdown();
    assert_eq!(
        failed.state,
        super::TaskExecutionState::Failed {
            error: "expected failure".to_string(),
            terminal_reason: TaskTerminalReason::Internal,
        }
    );
}

#[cfg(feature = "local-runtime")]
#[tokio::test]
async fn human_continuation_uses_monotonic_inbox_revisions() {
    let dir = tempdir().unwrap();
    let store = Arc::new(FileTaskRuntimeStore::open(dir.path().to_path_buf(), 10).unwrap());
    let requested_by = Uuid::new_v4();
    let runtime = TaskRuntime::new(
        store,
        move |submission, action, _cancellation| async move {
            assert_eq!(submission.requested_by, requested_by);
            match action {
                TaskInboxAction::Initial => Ok(TaskExecutorOutcome::WaitingForHuman),
                TaskInboxAction::Continue { .. } => Ok(TaskExecutorOutcome::Completed),
            }
        },
        1,
    );
    let mut events = runtime.events().await.unwrap();
    runtime.start().await.unwrap();
    let run_id = Uuid::new_v4();
    runtime
        .submit(TaskSubmission {
            requested_by,
            task_id: Uuid::new_v4(),
            execution_run_id: run_id,
            project: None,
            target: TaskExecutionTarget::agent("coder"),
            timezone: chrono_tz::UTC,
            content: TaskContent {
                title: "review me".to_string(),
                instructions: "wait for approval".to_string(),
                slug: None,
                labels: Vec::new(),
                status: None,
                priority: None,
                artifacts: Vec::new(),
            },
            trigger: TaskTrigger::Manual,
        })
        .await
        .unwrap();

    let waiting = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.expect("task runtime event stream");
            if event.item.state == super::TaskExecutionState::WaitingForHuman {
                break event.item;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(waiting.revision, 2);

    let request_id = Uuid::new_v4();
    let outcome = runtime
        .continue_execution(run_id, request_id, 2)
        .await
        .unwrap();
    assert!(matches!(outcome, ContinuationOutcome::Queued(_)));

    let queued = events.recv().await.unwrap().item;
    let resumed = events.recv().await.unwrap().item;
    let completed = events.recv().await.unwrap().item;
    assert_eq!(queued.state, super::TaskExecutionState::Queued);
    assert_eq!(queued.revision, 3);
    assert_eq!(
        queued.action,
        TaskInboxAction::Continue {
            request_id,
            resolution_revision: 2,
        }
    );
    assert_eq!(resumed.state, super::TaskExecutionState::Running);
    assert_eq!(resumed.revision, 4);
    assert_eq!(completed.state, super::TaskExecutionState::Completed);
    assert_eq!(completed.revision, 5);
    runtime.shutdown();
}

#[cfg(feature = "local-runtime")]
#[tokio::test]
async fn cancelling_running_work_flows_through_the_host_executor() {
    let dir = tempdir().unwrap();
    let store = Arc::new(FileTaskRuntimeStore::open(dir.path().to_path_buf(), 10).unwrap());
    let executor = Arc::new(CancellableExecutor {
        started: Notify::new(),
        release: Notify::new(),
    });
    let execute = {
        let executor = executor.clone();
        move |submission, _action, cancellation| {
            let executor = executor.clone();
            async move { executor.execute(submission, cancellation).await }
        }
    };
    let runtime = TaskRuntime::new(store, execute, 1);
    let mut events = runtime.events().await.unwrap();
    runtime.start().await.unwrap();
    let run_id = Uuid::new_v4();
    runtime
        .submit(TaskSubmission {
            requested_by: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            execution_run_id: run_id,
            project: None,
            target: TaskExecutionTarget::agent("coder"),
            timezone: chrono_tz::UTC,
            content: TaskContent {
                title: "cancel me".to_string(),
                instructions: "wait".to_string(),
                slug: None,
                labels: Vec::new(),
                status: None,
                priority: None,
                artifacts: Vec::new(),
            },
            trigger: TaskTrigger::Manual,
        })
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        executor.started.notified(),
    )
    .await
    .unwrap();
    runtime.cancel(run_id).await.unwrap();
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.expect("task runtime event stream");
            if event.item.state == super::TaskExecutionState::Cancelled {
                break event.item;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(cancelled.submission.execution_run_id, run_id);
    executor.release.notify_one();
    runtime.shutdown();
}

#[cfg(feature = "local-runtime")]
#[tokio::test]
async fn scheduled_next_run_at_advances_from_base_schedule_not_evaluation_time() {
    let dir = tempdir().unwrap();
    let store = Arc::new(FileTaskRuntimeStore::open(dir.path().to_path_buf(), 10).unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let runtime = TaskRuntime::new(
        store,
        move |submission, _action, _cancellation| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(submission);
                Ok(TaskExecutorOutcome::Completed)
            }
        },
        1,
    );
    let due = Utc::now() - chrono::Duration::hours(1);
    let mut due_schedule = schedule(TaskScheduleDefinition {
        starts_at: due,
        timezone: "UTC".to_string(),
        recurrence: TaskScheduleRecurrence::Daily { interval: 1 },
        end: TaskScheduleEnd::Never,
    });
    due_schedule.next_run_at = due;
    runtime.replace_schedules(vec![due_schedule]).await.unwrap();
    runtime.start().await.unwrap();

    let submission = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .expect("scheduled submission");
    runtime.shutdown();
    match submission.trigger {
        TaskTrigger::Schedule {
            scheduled_for,
            next_run_at,
            ..
        } => {
            assert_eq!(scheduled_for, due);
            assert_eq!(next_run_at, Some(due + chrono::Duration::days(1)));
        }
        other => panic!("expected scheduled trigger, got {other:?}"),
    }
}

#[cfg(feature = "local-runtime")]
#[tokio::test]
async fn missed_schedule_occurrences_are_recorded_before_the_latest_due_run() {
    let dir = tempdir().unwrap();
    let store = Arc::new(FileTaskRuntimeStore::open(dir.path().to_path_buf(), 10).unwrap());
    let runtime = TaskRuntime::new(
        store,
        |_submission, _action, _cancellation| async { Ok(TaskExecutorOutcome::Completed) },
        1,
    );
    let due = Utc::now() - chrono::Duration::days(2) - chrono::Duration::hours(1);
    let mut due_schedule = schedule(TaskScheduleDefinition {
        starts_at: due,
        timezone: "UTC".to_string(),
        recurrence: TaskScheduleRecurrence::Daily { interval: 1 },
        end: TaskScheduleEnd::Never,
    });
    let schedule_id = due_schedule.id;
    due_schedule.next_run_at = due;
    runtime.replace_schedules(vec![due_schedule]).await.unwrap();
    let mut events = runtime.events().await.unwrap();
    runtime.start().await.unwrap();

    let mut rejected = Vec::new();
    let mut executed = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while rejected.len() < 2 || executed.is_none() {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for schedule events")
            .expect("task runtime event stream");
        let TaskTrigger::Schedule {
            scheduled_for,
            schedule_id: event_schedule_id,
            ..
        } = event.item.submission.trigger
        else {
            continue;
        };
        if event_schedule_id != schedule_id {
            continue;
        }
        match event.item.state {
            super::TaskExecutionState::Rejected { reason, .. } => {
                assert!(reason.contains("missed scheduled occurrence"));
                rejected.push(scheduled_for);
            }
            super::TaskExecutionState::Queued if executed.is_none() => {
                executed = Some(scheduled_for);
            }
            _ => {}
        }
    }
    runtime.shutdown();

    assert_eq!(rejected, vec![due, due + chrono::Duration::days(1)]);
    assert_eq!(executed, Some(due + chrono::Duration::days(2)));
}

#[test]
fn long_schedule_stall_marks_capped_occurrences_missed_and_jumps_to_future() {
    let now = Utc::now();
    let start = now - chrono::Duration::minutes(600);
    let mut stalled = schedule(TaskScheduleDefinition {
        starts_at: start,
        timezone: "UTC".to_string(),
        recurrence: TaskScheduleRecurrence::Interval {
            every: 1,
            unit: TaskScheduleIntervalUnit::Minutes,
        },
        end: TaskScheduleEnd::Never,
    });
    stalled.next_run_at = start;

    let occurrences = super::runtime::prepare_schedules(stalled.clone(), now).unwrap();

    assert_eq!(occurrences.len(), 512);
    assert!(occurrences.iter().all(|occurrence| matches!(
        occurrence.rejection,
        Some(super::TaskRejection {
            terminal_reason: super::TaskTerminalReason::ScheduleMissed,
            ..
        })
    )));
    let last = occurrences.last().unwrap();
    let next_run_at = last
        .next_run_at
        .expect("the schedule must advance past the stall");
    assert_eq!(next_run_at, now + chrono::Duration::minutes(1));
    assert!(next_run_at > now);

    stalled.next_run_at = next_run_at;
    stalled.occurrence_count = stalled.occurrence_count.saturating_add(512);
    assert!(
        super::runtime::prepare_schedules(stalled, now)
            .unwrap()
            .is_empty(),
        "a second scheduler tick must not replay stale occurrences"
    );
}

#[test]
fn finite_schedule_stall_preserves_the_next_allowed_occurrence() {
    let now = Utc::now();
    let start = now - chrono::Duration::minutes(600);
    let mut stalled = schedule(TaskScheduleDefinition {
        starts_at: start,
        timezone: "UTC".to_string(),
        recurrence: TaskScheduleRecurrence::Interval {
            every: 1,
            unit: TaskScheduleIntervalUnit::Minutes,
        },
        end: TaskScheduleEnd::After { occurrences: 513 },
    });
    stalled.next_run_at = start;

    let occurrences = super::runtime::prepare_schedules(stalled, now).unwrap();

    assert_eq!(occurrences.len(), 512);
    assert!(occurrences.iter().all(|occurrence| matches!(
        occurrence.rejection,
        Some(super::TaskRejection {
            terminal_reason: super::TaskTerminalReason::ScheduleMissed,
            ..
        })
    )));
    assert_eq!(
        occurrences
            .last()
            .and_then(|occurrence| occurrence.next_run_at),
        Some(now + chrono::Duration::minutes(1)),
        "the first future occurrence must remain enabled at the End::After boundary"
    );
}

#[cfg(feature = "local-runtime")]
#[tokio::test]
async fn invalid_schedule_does_not_block_later_schedules() {
    let dir = tempdir().unwrap();
    let store = Arc::new(FileTaskRuntimeStore::open(dir.path().to_path_buf(), 10).unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let runtime = TaskRuntime::new(
        store,
        move |submission, _action, _cancellation| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(submission);
                Ok(TaskExecutorOutcome::Completed)
            }
        },
        1,
    );
    let mut invalid = schedule(definition(TaskScheduleRecurrence::Daily { interval: 1 }));
    invalid.definition.timezone = "Not/AZone".to_string();
    invalid.next_run_at = Utc::now() - chrono::Duration::minutes(1);
    let mut valid = schedule(definition(TaskScheduleRecurrence::Daily { interval: 1 }));
    valid.next_run_at = Utc::now() - chrono::Duration::minutes(1);
    let valid_task_id = valid.task_id;
    runtime
        .replace_schedules(vec![invalid, valid])
        .await
        .unwrap();
    runtime.start().await.unwrap();

    let submission = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .expect("valid schedule submission");
    runtime.shutdown();
    assert_eq!(submission.task_id, valid_task_id);
}
