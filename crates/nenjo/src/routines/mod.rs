//! Routine execution — DAG-based execution pipelines.
//!
//! Routines are directed acyclic graphs of steps connected by conditional edges.
//! Each step can be an agent task, gate evaluation, council delegation, or
//! terminal node.
//!
//! ```ignore
//! // One-shot task execution
//! let task = nenjo::TaskInput::new("Fix auth", "Repair the login flow")
//!     .with_project("demo_project")
//!     .with_task_id(task_id);
//! let result = provider.routine("triage")?.run(task).await?;
//!
//! // Streaming execution with events
//! let mut handle = provider.routine("triage")?
//!     .run_stream(task)
//!     .await?;
//!
//! ```

pub mod config;
pub mod council;
pub mod event;
pub mod executor;
pub mod graph;
pub mod handoff_schema;
pub mod human_materialization;
pub mod human_review;
pub mod human_scheduler;
pub mod routing;
pub mod runner;
pub mod types;
pub mod watch;

use crate::AgentBuilder;
use crate::manifest::RoutineStepManifest;
use crate::memory::MemoryScope;
use crate::provider::ProviderRuntime;

pub use config::{GateRetryLimit, RoutineExecutionConfig, RoutineExecutionConfigError};
pub use event::RoutineEvent;
pub use runner::{ResumableRoutineExecutionHandle, RoutineExecutionHandle, RoutineRunner};
pub use types::{
    EdgeCondition, RoutineHandoff, RoutineInput, RoutineMetrics, SessionBinding, StepMetrics,
    StepResult, StepType,
};
pub use watch::{
    LocalRuntimeExecutionRegistration, LocalRuntimeExecutionWatcher, RuntimeExecutionEvent,
    RuntimeExecutionProgress, RuntimeExecutionStatus, RuntimeExecutionSubscription,
    RuntimeExecutionWatcher, TaskExecutionUpdate, TaskExecutionWatch, TaskExecutionWatchState,
    TaskRuntimeWatchSource, WatchExecutionRunTool, start_runtime_execution_watch,
};

pub(crate) fn with_routine_step_max_turns<P>(
    builder: AgentBuilder<P>,
    step: &RoutineStepManifest,
) -> AgentBuilder<P>
where
    P: ProviderRuntime,
{
    let configured = step
        .config
        .get("max_turns")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|raw| raw.parse::<u64>().ok()))
        })
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(crate::config::DEFAULT_AGENT_MAX_TURNS);

    builder.with_max_turns(configured)
}

pub(crate) fn apply_session_binding_memory_scope<P>(
    builder: AgentBuilder<P>,
    binding: Option<&SessionBinding>,
) -> AgentBuilder<P>
where
    P: ProviderRuntime,
{
    let Some(binding) = binding else {
        return builder;
    };
    let Some(namespace) = binding.memory_namespace.as_deref() else {
        return builder;
    };
    let Some(scope) = MemoryScope::from_namespace(namespace) else {
        return builder;
    };
    builder.with_memory_scope(scope)
}
