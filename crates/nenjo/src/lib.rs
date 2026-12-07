//! # nenjo
//!
//! The Nenjo agent platform SDK.
//!
//! This crate owns the agent turn loop, prompt building, type definitions
//! (domains, abilities, bootstrap types), and the execution handle API.
//!
//! ```ignore
//! use nenjo::{ChatInput, Streaming};
//!
//! let agent = provider.agent("my-coder").await?.build().await?;
//! let handle = agent
//!     .chat(ChatInput::new("Hello!").project("demo_project"), Streaming)
//!     .await?;
//! let output = handle.output().await?;
//! println!("{}", output.text);
//! ```

pub mod agents;
pub mod arguments;
pub mod commands;
pub mod config;
pub mod context;
pub mod hooks;
pub mod input;
pub mod manifest;
pub mod memory;
pub mod package_resolve;
pub mod provider;
pub mod repo_manifest;
pub mod routines;
pub mod skills;
pub mod slug;
pub mod tools;
pub mod types;

// Re-export key types at the crate root.
pub use agents::{AgentBuilder, AgentError, AgentInstance, AgentRunner};
pub use agents::{
    AsyncOpManager, AsyncOpStartError, AsyncOperationHandle, AsyncOperationRuntime,
    AsyncOperationTranscriptEvent, Buffered, BufferedChatEvent, BufferedDelta, ChatDelivery,
    ChatHandle, ExecutionHandle, StartAsyncOperation, Streaming, StreamingChatEvent,
    SubAgentTranscriptEvent, TurnEvent, TurnLoopConfig, TurnLoopError, TurnOutput,
    current_async_operation_runtime, scope_async_operation_runtime,
};
pub use arguments::{
    ArgumentName, ArgumentScope, ArgumentSelector, ArgumentValue, ArgumentValueType,
    PackageArgumentDefinition, ResolvedArgumentBinding,
};
pub use commands::{CommandProvider, LoadedCommand};
pub use config::AgentConfig;
pub use input::{
    AgentRun, AgentRunKind, ChatInput, ExecutionOptions, GateInput, ProjectLocation, RoutineRun,
    RoutineRunKind, TaskInput,
};
pub use manifest::{
    KnowledgePackManifest, KnowledgePackSource, Manifest, ManifestLoader, ManifestResource,
    ManifestResourceKind,
    local::LocalManifestStore,
    store::{ManifestReader, ManifestWriter},
};
pub use package_resolve::{
    PkgResolvePolicy, VersionedCandidate, logical_dotted_key, logical_path, package_name_from_path,
    pick_version_winner, policy_from_agent_metadata, prefer_highest_semver,
    resolve_all_logical_winners, resolve_logical_key,
};
pub use provider::{
    ArtifactInputPreparer, ErasedProvider, ModelProviderFactory, PreparedModelArtifacts, Provider,
    ProviderBuilder, ProviderError, ProviderRuntime, RoutineRunner, ToolContext, ToolFactory,
    TypedModelProviderFactory,
};
pub use routines::{
    LocalRuntimeExecutionRegistration, LocalRuntimeExecutionWatcher, RuntimeExecutionEvent,
    RuntimeExecutionProgress, RuntimeExecutionStatus, RuntimeExecutionSubscription,
    RuntimeExecutionWatcher, TaskExecutionUpdate, TaskExecutionWatch, TaskExecutionWatchState,
    TaskRuntimeWatchSource, WatchExecutionRunTool, start_runtime_execution_watch,
};
pub use skills::{
    ActiveSkill, ListInstalledSkillsTool, LoadedSkill, SkillProvider, SkillRuntimeState,
    UseSkillTool,
};
pub use slug::{IntoSlug, Slug, SlugError};
pub use tools::{AsyncControl, AsyncControls, AsyncOperationStartReceipt};

pub mod knowledge {
    pub use nenjo_knowledge::*;
}

// Re-export the Tool API for custom tool implementations.
pub use tools::{Tool, ToolAutonomy, ToolCategory, ToolOrigin, ToolResult, ToolSecurity, ToolSpec};

// Re-export the model provider trait for custom model implementations.
pub use nenjo_models::ModelProvider;

// Re-export StreamEvent for streaming consumers (Nenjo platform events).
pub use nenjo_events::StreamEvent;

// Re-export the XML/template crate for downstream consumers.
pub use nenjo_xml as xml;

// Re-export routine types.
pub use routines::{RoutineEvent, RoutineExecutionHandle, RoutineInput, StepResult};

/// Resource admission and execution-tree scheduling.
pub mod concurrency;
