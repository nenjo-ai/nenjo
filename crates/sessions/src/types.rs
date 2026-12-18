use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    Chat,
    Task,
    Domain,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Pending,
    Active,
    Paused,
    Waiting,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionRefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_namespace: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionLease {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_token: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionSummary {
    #[serde(default)]
    pub last_checkpoint_seq: u64,
    #[serde(default)]
    pub last_transcript_seq: u64,
    #[serde(default)]
    pub transcript_state: TranscriptState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress_message: Option<String>,
    /// Truncated text of the first user-authored conversation message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_user_prompt: Option<String>,
    /// Human-readable session title, when one has been generated or set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl SessionSummary {
    /// Maximum stored length for `first_user_prompt`.
    pub const FIRST_USER_PROMPT_MAX_CHARS: usize = 200;
    /// Maximum stored length for `title`.
    pub const TITLE_MAX_CHARS: usize = 120;
    /// Maximum stored length for `last_error_summary`.
    pub const ERROR_SUMMARY_MAX_CHARS: usize = 500;

    /// Truncate text to a bounded character count on a char boundary.
    pub fn bounded(text: &str, max_chars: usize) -> String {
        text.chars().take(max_chars).collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: Uuid,
    pub kind: SessionKind,
    pub status: SessionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_run_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<Uuid>,
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub refs: SessionRefs,
    #[serde(default)]
    pub lease: SessionLease,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<DomainState>,
    #[serde(default)]
    pub summary: SessionSummary,
    #[serde(default)]
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptState {
    #[default]
    Clean,
    MidTurn,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionTranscriptEventPayload {
    /// First durable event for a session. Guarantees a zero-event shell never
    /// exists and gives the session a title before any model turn runs.
    SessionStarted {
        title: Option<String>,
    },
    ConversationMessage {
        message: nenjo_models::ConversationMessage,
    },
    DomainActivated {
        domain_session_id: Uuid,
        domain_command: String,
        domain_name: String,
        agent_id: Option<Uuid>,
        user_message_preview: Option<String>,
    },
    DomainDeactivated {
        domain_session_id: Uuid,
        domain_command: String,
        domain_name: String,
        agent_id: Option<Uuid>,
    },
    ToolCalls {
        parent_tool_name: Option<String>,
        parent_operation_id: Option<String>,
        tool_names: Vec<String>,
        text_preview: Option<String>,
    },
    ToolResult {
        parent_tool_name: Option<String>,
        parent_operation_id: Option<String>,
        tool_name: String,
        success: bool,
        output_preview: Option<String>,
        error_preview: Option<String>,
    },
    AbilityStarted {
        /// Tool call id that identifies this ability operation.
        ///
        /// Absent in transcripts persisted before operation ids were added.
        #[serde(default)]
        operation_id: String,
        /// Enclosing ability operation for nested abilities.
        parent_operation_id: Option<String>,
        ability_tool_name: String,
        ability_name: String,
        task_input: String,
    },
    AbilityCompleted {
        #[serde(default)]
        operation_id: String,
        parent_operation_id: Option<String>,
        ability_tool_name: String,
        ability_name: String,
        success: bool,
        final_output: String,
    },
    DelegationStarted {
        delegate_tool_name: String,
        target_agent_name: String,
        target_agent_id: Uuid,
        task_input: String,
    },
    DelegationCompleted {
        delegate_tool_name: String,
        target_agent_name: String,
        target_agent_id: Uuid,
        success: bool,
        final_output: String,
    },
    TurnCompleted {
        final_output: String,
    },
    TurnInterrupted {
        reason: String,
    },
    /// Terminal session failure with a machine-readable reason.
    SessionFailed {
        code: String,
        summary: String,
    },
    /// A compaction level rewrote the conversation. Replay replaces the
    /// accumulated history with `messages`; the event exists so persisted
    /// transcripts reflect every compaction the turn loop applied. The
    /// message list is the complete rewritten history, not a delta.
    HistoryCompacted {
        level: nenjo_models::CompactionLevel,
        ai_assisted: bool,
        messages_before: usize,
        messages_after: usize,
        estimated_tokens_before: usize,
        estimated_tokens_after: usize,
        messages: Vec<nenjo_models::ConversationMessage>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTranscriptEvent {
    pub session_id: Uuid,
    pub seq: u64,
    pub recorded_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<Uuid>,
    #[serde(flatten)]
    pub payload: SessionTranscriptEventPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainState {
    pub domain_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCheckpoint {
    pub session_id: Uuid,
    pub seq: u64,
    pub saved_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_phase: Option<ExecutionPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSnapshot>,
    /// Versioned subsystem-owned state. The session runtime persists this
    /// value opaquely so resumable executors can survive process restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPhase {
    Preparing,
    CallingModel,
    ExecutingTools,
    Waiting,
    Finalizing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeSnapshot {
    pub repo_dir: String,
    pub work_dir: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::SessionTranscriptEvent;
    use super::SessionTranscriptEventPayload;
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn legacy_ability_transcript_events_deserialize_without_operation_id() {
        let session_id = Uuid::new_v4();
        let started: SessionTranscriptEvent = serde_json::from_value(json!({
            "session_id": session_id,
            "seq": 1,
            "recorded_at": "2026-12-01T00:00:00Z",
            "type": "ability_started",
            "ability_tool_name": "use_ability",
            "ability_name": "research",
            "task_input": "find the source"
        }))
        .expect("pre-operation-id ability_started must remain readable");
        match started.payload {
            SessionTranscriptEventPayload::AbilityStarted {
                operation_id,
                parent_operation_id,
                ability_name,
                ..
            } => {
                assert!(operation_id.is_empty());
                assert!(parent_operation_id.is_none());
                assert_eq!(ability_name, "research");
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let completed: SessionTranscriptEvent = serde_json::from_value(json!({
            "session_id": session_id,
            "seq": 2,
            "recorded_at": "2026-12-01T00:00:01Z",
            "type": "ability_completed",
            "ability_tool_name": "use_ability",
            "ability_name": "research",
            "success": true,
            "final_output": "found"
        }))
        .expect("pre-operation-id ability_completed must remain readable");
        match completed.payload {
            SessionTranscriptEventPayload::AbilityCompleted {
                operation_id,
                parent_operation_id,
                ability_name,
                ..
            } => {
                assert!(operation_id.is_empty());
                assert!(parent_operation_id.is_none());
                assert_eq!(ability_name, "research");
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }
}
