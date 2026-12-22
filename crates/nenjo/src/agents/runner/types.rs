//! Types for the agent runner: events, output, config.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::tools::ToolResult;
use nenjo_models::{ArtifactInput, CompactionLevel, ContextUsageSource, ConversationMessage};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, mpsc};
use uuid::Uuid;

/// A single tool call with its name and arguments.
#[derive(Debug, Clone)]
pub struct ToolCall {
    pub tool_call_id: Option<String>,
    pub tool_name: String,
    pub tool_args: String,
    pub text_preview: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AsyncOperationTranscriptEvent {
    Input {
        summary: String,
    },
    AssistantMessage {
        summary: String,
    },
    ToolCall {
        tool: String,
        summary: String,
    },
    ToolResult {
        tool: String,
        success: bool,
        summary: String,
    },
    Error {
        summary: String,
    },
    OutputChunk {
        summary: String,
    },
    /// Heartbeat emitted while a model call is outstanding so observers can
    /// distinguish "still working" from a hang.
    ModelCallInProgress {
        summary: String,
        elapsed_seconds: u64,
        attempt: u32,
    },
}

impl AsyncOperationTranscriptEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Input { .. } => "input",
            Self::AssistantMessage { .. } => "assistant_message",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::Error { .. } => "error",
            Self::OutputChunk { .. } => "output_chunk",
            Self::ModelCallInProgress { .. } => "model_call_in_progress",
        }
    }

    pub fn summary(&self) -> &str {
        match self {
            Self::Input { summary }
            | Self::AssistantMessage { summary }
            | Self::ToolCall { summary, .. }
            | Self::ToolResult { summary, .. }
            | Self::Error { summary }
            | Self::OutputChunk { summary }
            | Self::ModelCallInProgress { summary, .. } => summary,
        }
    }

    pub fn tool_name(&self) -> Option<&str> {
        match self {
            Self::ToolCall { tool, .. } | Self::ToolResult { tool, .. } => Some(tool),
            Self::Input { .. }
            | Self::AssistantMessage { .. }
            | Self::Error { .. }
            | Self::OutputChunk { .. }
            | Self::ModelCallInProgress { .. } => None,
        }
    }

    pub fn success(&self) -> Option<bool> {
        match self {
            Self::ToolResult { success, .. } => Some(*success),
            Self::Input { .. }
            | Self::AssistantMessage { .. }
            | Self::ToolCall { .. }
            | Self::Error { .. }
            | Self::OutputChunk { .. }
            | Self::ModelCallInProgress { .. } => None,
        }
    }
}

pub type SubAgentTranscriptEvent = AsyncOperationTranscriptEvent;

/// Events yielded by the turn loop during execution.
///
/// `Delta` defaults to [`String`] for ordinary execution streams. Typed chat
/// handles replace it with an uninhabited type for buffered delivery, making
/// assistant delta payloads impossible to construct in that mode.
#[derive(Debug, Clone)]
pub enum TurnEvent<Delta = String> {
    /// A root, descendant, or tool operation is waiting in a named resource queue.
    ResourceCapacityWaiting { pool: String, limit: usize },
    /// A queued operation acquired its resource slot.
    ResourceCapacityAcquired { pool: String },
    /// A model provider request started.
    ModelRequestStarted {
        request_id: String,
        parent_call_id: Option<String>,
        provider: Option<String>,
        model: String,
    },
    /// Assistant prose was produced by a model request.
    AssistantTextDelta { request_id: String, delta: Delta },
    /// Provider reasoning was produced and policy permits displaying it.
    AssistantReasoningDelta { request_id: String, delta: Delta },
    /// The request is queued behind its provider pool’s physical request limit.
    ModelCapacityWaiting { request_id: String, limit: usize },
    /// A queued request acquired provider capacity and is starting.
    ModelCapacityAcquired { request_id: String },
    /// A retryable provider failure is waiting before its next attempt.
    ProviderRetryScheduled {
        request_id: String,
        provider: String,
        model: String,
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        code: String,
        message: String,
    },
    /// A model provider request completed.
    ModelRequestCompleted {
        request_id: String,
        parent_call_id: Option<String>,
    },
    /// Heartbeat while a model provider request is still outstanding.
    ModelCallInProgress {
        request_id: String,
        elapsed_seconds: u64,
        attempt: u32,
    },
    /// An ability sub-execution started.
    AbilityStarted {
        call_id: String,
        ability_tool_name: String,
        ability_name: String,
        task_input: String,
        caller_history: Vec<ConversationMessage>,
        /// Async operation this ability runs under, when nested (delegation,
        /// enclosing ability). `None` roots the ability at the top level.
        parent_operation_id: Option<String>,
    },
    /// One or more tool calls are starting.
    ToolCallStart {
        batch_id: String,
        parent_tool_name: Option<String>,
        /// Enclosing ability/delegation operation id, when nested.
        parent_operation_id: Option<String>,
        calls: Vec<ToolCall>,
    },
    /// A tool call completed with a result.
    ToolCallEnd {
        batch_id: String,
        parent_tool_name: Option<String>,
        /// Enclosing ability/delegation operation id, when nested.
        parent_operation_id: Option<String>,
        tool_call_id: Option<String>,
        tool_name: String,
        tool_args: String,
        result: ToolResult,
        metadata: Option<serde_json::Value>,
    },
    /// A lifecycle hook started.
    HookStarted {
        hook: String,
        hook_event: String,
        hook_type: String,
        source: String,
    },
    /// A lifecycle hook became active for this turn.
    HookActivated {
        hook: String,
        hook_event: String,
        hook_type: String,
        source: String,
    },
    /// A lifecycle hook completed.
    HookCompleted {
        hook: String,
        hook_event: String,
        hook_type: String,
        source: String,
        success: bool,
        blocked: bool,
        exit_code: Option<i32>,
        output: String,
        error: Option<String>,
        reason: Option<String>,
    },
    /// An ability sub-execution finished.
    AbilityCompleted {
        call_id: String,
        ability_tool_name: String,
        ability_name: String,
        success: bool,
        final_output: String,
        /// Async operation this ability ran under; mirrors `AbilityStarted`.
        parent_operation_id: Option<String>,
    },
    /// A sub-agent lifecycle or signal event for observers.
    SubAgentEvent {
        slug: String,
        agent_name: String,
        kind: String,
        summary: String,
        model_visible: bool,
    },
    /// A bounded child transcript event stored as parent-owned trace evidence.
    SubAgentTranscript {
        slug: String,
        agent_name: String,
        event: SubAgentTranscriptEvent,
    },
    /// A canonical async operation lifecycle or signal event.
    AsyncOperationEvent {
        operation_id: String,
        kind: String,
        label: String,
        parent_operation_id: Option<String>,
        parent_tool_name: Option<String>,
        status: String,
        signal: String,
        summary: Option<String>,
        payload: Option<serde_json::Value>,
        model_visible: bool,
    },
    /// A bounded async operation transcript event.
    AsyncOperationTranscript {
        operation_id: String,
        kind: String,
        label: String,
        event: AsyncOperationTranscriptEvent,
    },
    /// A compaction level rewrote the conversation. The persisted
    /// transcript records `messages` so replayed history reflects the
    /// compaction; see `SessionTranscriptEventPayload::HistoryCompacted`.
    CompactionApplied {
        level: CompactionLevel,
        ai_assisted: bool,
        messages_before: usize,
        messages_after: usize,
        estimated_tokens_before: usize,
        estimated_tokens_after: usize,
        /// Percent of the model context window consumed after compaction.
        percent_used: u8,
        /// The complete rewritten history at the moment of compaction.
        messages: Vec<ConversationMessage>,
    },
    /// How full the model context window is. Emitted before the provider
    /// call (estimated) and after it (reported) so chat clients can show
    /// users how much of the window is left.
    ContextUsage {
        request_id: String,
        used_tokens: usize,
        window_tokens: u64,
        /// Percent of the raw context window consumed (0..=100).
        percent_used: u8,
        source: ContextUsageSource,
    },
    /// A transcript message was durably relevant to future turns.
    TranscriptMessage { message: ConversationMessage },
    /// Execution was paused by the caller.
    Paused,
    /// Execution was resumed after a pause.
    Resumed,
    /// Execution finished.
    Done { output: TurnOutput },
    /// Execution could not reach a normal completion (provider error, max
    /// turns, cancellation, or a dangling tool result). Every turn ends with
    /// either `Done` or `TurnInterrupted`.
    TurnInterrupted { reason: String },
}

impl<Delta> TurnEvent<Delta> {
    /// Transform assistant delta payloads while preserving every activity event.
    ///
    /// Returning `None` from `map_delta` removes only the delta-bearing event.
    /// This is used by buffered chat handles to expose lifecycle and tool
    /// activity without exposing token or reasoning deltas.
    pub fn try_map_deltas<Mapped>(
        self,
        mut map_delta: impl FnMut(Delta) -> Option<Mapped>,
    ) -> Option<TurnEvent<Mapped>> {
        Some(match self {
            Self::ResourceCapacityWaiting { pool, limit } => {
                TurnEvent::ResourceCapacityWaiting { pool, limit }
            }
            Self::ResourceCapacityAcquired { pool } => TurnEvent::ResourceCapacityAcquired { pool },
            Self::ModelRequestStarted {
                request_id,
                parent_call_id,
                provider,
                model,
            } => TurnEvent::ModelRequestStarted {
                request_id,
                parent_call_id,
                provider,
                model,
            },
            Self::AssistantTextDelta { request_id, delta } => TurnEvent::AssistantTextDelta {
                request_id,
                delta: map_delta(delta)?,
            },
            Self::AssistantReasoningDelta { request_id, delta } => {
                TurnEvent::AssistantReasoningDelta {
                    request_id,
                    delta: map_delta(delta)?,
                }
            }
            Self::ModelCapacityWaiting { request_id, limit } => {
                TurnEvent::ModelCapacityWaiting { request_id, limit }
            }
            Self::ModelCapacityAcquired { request_id } => {
                TurnEvent::ModelCapacityAcquired { request_id }
            }
            Self::ProviderRetryScheduled {
                request_id,
                provider,
                model,
                attempt,
                max_attempts,
                delay_ms,
                code,
                message,
            } => TurnEvent::ProviderRetryScheduled {
                request_id,
                provider,
                model,
                attempt,
                max_attempts,
                delay_ms,
                code,
                message,
            },
            Self::ModelRequestCompleted {
                request_id,
                parent_call_id,
            } => TurnEvent::ModelRequestCompleted {
                request_id,
                parent_call_id,
            },
            Self::AbilityStarted {
                call_id,
                ability_tool_name,
                ability_name,
                task_input,
                caller_history,
                parent_operation_id,
            } => TurnEvent::AbilityStarted {
                call_id,
                ability_tool_name,
                ability_name,
                task_input,
                caller_history,
                parent_operation_id,
            },
            Self::ToolCallStart {
                batch_id,
                parent_tool_name,
                parent_operation_id,
                calls,
            } => TurnEvent::ToolCallStart {
                batch_id,
                parent_tool_name,
                parent_operation_id,
                calls,
            },
            Self::ToolCallEnd {
                batch_id,
                parent_tool_name,
                parent_operation_id,
                tool_call_id,
                tool_name,
                tool_args,
                result,
                metadata,
            } => TurnEvent::ToolCallEnd {
                batch_id,
                parent_tool_name,
                parent_operation_id,
                tool_call_id,
                tool_name,
                tool_args,
                result,
                metadata,
            },
            Self::HookStarted {
                hook,
                hook_event,
                hook_type,
                source,
            } => TurnEvent::HookStarted {
                hook,
                hook_event,
                hook_type,
                source,
            },
            Self::HookActivated {
                hook,
                hook_event,
                hook_type,
                source,
            } => TurnEvent::HookActivated {
                hook,
                hook_event,
                hook_type,
                source,
            },
            Self::HookCompleted {
                hook,
                hook_event,
                hook_type,
                source,
                success,
                blocked,
                exit_code,
                output,
                error,
                reason,
            } => TurnEvent::HookCompleted {
                hook,
                hook_event,
                hook_type,
                source,
                success,
                blocked,
                exit_code,
                output,
                error,
                reason,
            },
            Self::AbilityCompleted {
                call_id,
                ability_tool_name,
                ability_name,
                success,
                final_output,
                parent_operation_id,
            } => TurnEvent::AbilityCompleted {
                call_id,
                ability_tool_name,
                ability_name,
                success,
                final_output,
                parent_operation_id,
            },
            Self::SubAgentEvent {
                slug,
                agent_name,
                kind,
                summary,
                model_visible,
            } => TurnEvent::SubAgentEvent {
                slug,
                agent_name,
                kind,
                summary,
                model_visible,
            },
            Self::SubAgentTranscript {
                slug,
                agent_name,
                event,
            } => TurnEvent::SubAgentTranscript {
                slug,
                agent_name,
                event,
            },
            Self::AsyncOperationEvent {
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
            } => TurnEvent::AsyncOperationEvent {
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
            },
            Self::AsyncOperationTranscript {
                operation_id,
                kind,
                label,
                event,
            } => TurnEvent::AsyncOperationTranscript {
                operation_id,
                kind,
                label,
                event,
            },
            Self::CompactionApplied {
                level,
                ai_assisted,
                messages_before,
                messages_after,
                estimated_tokens_before,
                estimated_tokens_after,
                percent_used,
                messages,
            } => TurnEvent::CompactionApplied {
                level,
                ai_assisted,
                messages_before,
                messages_after,
                estimated_tokens_before,
                estimated_tokens_after,
                percent_used,
                messages,
            },
            Self::ContextUsage {
                request_id,
                used_tokens,
                window_tokens,
                percent_used,
                source,
            } => TurnEvent::ContextUsage {
                request_id,
                used_tokens,
                window_tokens,
                percent_used,
                source,
            },
            Self::TranscriptMessage { message } => TurnEvent::TranscriptMessage { message },
            Self::Paused => TurnEvent::Paused,
            Self::Resumed => TurnEvent::Resumed,
            Self::Done { output } => TurnEvent::Done { output },
            Self::TurnInterrupted { reason } => TurnEvent::TurnInterrupted { reason },
            Self::ModelCallInProgress {
                request_id,
                elapsed_seconds,
                attempt,
            } => TurnEvent::ModelCallInProgress {
                request_id,
                elapsed_seconds,
                attempt,
            },
        })
    }

    /// Transform assistant delta payloads without removing events.
    pub fn map_deltas<Mapped>(
        self,
        mut map_delta: impl FnMut(Delta) -> Mapped,
    ) -> TurnEvent<Mapped> {
        self.try_map_deltas(|delta| Some(map_delta(delta)))
            .unwrap_or_else(|| unreachable!("an infallible delta mapper removed an event"))
    }
}

#[derive(Debug, Clone)]
pub struct QueuedUserMessage {
    pub message_id: Option<Uuid>,
    pub content: String,
    pub artifacts: Vec<ArtifactInput>,
}

#[derive(Clone)]
pub struct TurnInputSender {
    tx: mpsc::UnboundedSender<QueuedUserMessage>,
    notify: Arc<Notify>,
}

impl TurnInputSender {
    pub(crate) fn new(tx: mpsc::UnboundedSender<QueuedUserMessage>, notify: Arc<Notify>) -> Self {
        Self { tx, notify }
    }

    pub fn send_user_message(
        &self,
        message_id: Option<Uuid>,
        content: impl Into<String>,
    ) -> Result<(), mpsc::error::SendError<QueuedUserMessage>> {
        self.send_user_message_with_artifacts(message_id, content, Vec::new())
    }

    pub fn send_user_message_with_artifacts(
        &self,
        message_id: Option<Uuid>,
        content: impl Into<String>,
        artifacts: Vec<ArtifactInput>,
    ) -> Result<(), mpsc::error::SendError<QueuedUserMessage>> {
        let result = self.tx.send(QueuedUserMessage {
            message_id,
            content: content.into(),
            artifacts,
        });
        if result.is_ok() {
            self.notify.notify_waiters();
        }
        result
    }
}

#[derive(Clone)]
pub(crate) struct TurnInputReceiver {
    rx: Arc<Mutex<mpsc::UnboundedReceiver<QueuedUserMessage>>>,
    notify: Arc<Notify>,
}

impl TurnInputReceiver {
    pub(crate) fn new(rx: mpsc::UnboundedReceiver<QueuedUserMessage>, notify: Arc<Notify>) -> Self {
        Self {
            rx: Arc::new(Mutex::new(rx)),
            notify,
        }
    }

    pub(crate) async fn drain(&self) -> Vec<QueuedUserMessage> {
        let mut rx = self.rx.lock().await;
        let mut messages = Vec::new();
        while let Ok(message) = rx.try_recv() {
            messages.push(message);
        }
        messages
    }

    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }
}

pub(crate) fn turn_input_channel() -> (TurnInputSender, TurnInputReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let notify = Arc::new(Notify::new());
    (
        TurnInputSender::new(tx, notify.clone()),
        TurnInputReceiver::new(rx, notify),
    )
}

/// Token for pausing and resuming an agent execution.
///
/// Shared between the `ExecutionHandle` (caller side) and the turn loop.
/// The turn loop checks `is_paused()` before each LLM call and waits
/// until `resume()` is called.
#[derive(Clone)]
pub struct PauseToken {
    paused: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Default for PauseToken {
    fn default() -> Self {
        Self::new()
    }
}

impl PauseToken {
    pub fn new() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Pause execution. The turn loop will block before the next LLM call.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    /// Resume execution. Wakes the turn loop if it's waiting.
    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Check if execution is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Wait until resumed. Returns immediately if not paused.
    pub async fn wait_if_paused(&self) {
        while self.is_paused() {
            self.notify.notified().await;
        }
    }
}

/// Final output of a turn loop execution.
#[derive(Debug, Clone)]
pub struct TurnOutput {
    /// Task ID for task-triggered agent runs.
    pub task_id: Option<Uuid>,
    /// The agent's final text response.
    pub text: String,
    /// Total input tokens consumed across all LLM calls.
    pub input_tokens: u64,
    /// Total output tokens generated across all LLM calls.
    pub output_tokens: u64,
    /// Number of tool calls executed.
    pub tool_calls: u32,
    /// Full conversation messages (for history persistence).
    pub messages: Vec<ConversationMessage>,
}

/// Terminal failures produced by the agent turn loop.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TurnLoopError {
    /// The caller required a completion tool that is not present as a terminal tool.
    #[error("required completion tool '{tool}' is unavailable or is not terminal")]
    RequiredCompletionToolUnavailable { tool: &'static str },
    /// The model used every permitted turn without producing a final response.
    #[error("turn loop reached the maximum of {max_turns} turns without a final response")]
    MaxTurnsReached { max_turns: usize },
    /// The provider ended without a complete assistant response.
    #[error("provider ended the response with finish reason {reason}")]
    ProviderIncomplete { reason: String },
}

/// Configuration for the turn loop.
#[derive(Debug, Clone)]
pub struct TurnLoopConfig {
    /// Maximum number of LLM call iterations before failing the execution.
    pub max_turns: usize,
    /// Whether to execute multiple tool calls in parallel.
    pub parallel_tools: bool,
}

impl Default for TurnLoopConfig {
    fn default() -> Self {
        Self {
            max_turns: crate::config::DEFAULT_AGENT_MAX_TURNS,
            parallel_tools: true,
        }
    }
}
