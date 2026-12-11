//! Shared compaction vocabulary used by the turn loop, the session
//! transcript, and the worker-to-platform event contract.

use serde::{Deserialize, Serialize};

/// Which compaction strategy rewrote the conversation.
///
/// The ordering mirrors the chronological strategy documented in
/// `docs/compaction-strategy.md`: cheaper deterministic rewrites first,
/// model-assisted summarization, then destructive drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionLevel {
    /// Deferred truncation of tool-call arguments in older messages.
    ToolArgumentsDeferred,
    /// Old tool-result bodies were truncated in place (phase 1).
    ToolResultsTruncated,
    /// Old assistant tool-call arguments were emptied (phase 2).
    ToolCallArgumentsCompacted,
    /// Large plain-text assistant messages were truncated (phase 2.5).
    AssistantTextTruncated,
    /// Oldest eligible span was replaced by an AI-generated summary (phase 3).
    HistorySummarized,
    /// Oldest non-system groups were dropped as a last resort (phase 4).
    HistoryDropped,
    /// Serialized request-body compaction before the provider call.
    PayloadCompacted,
    /// Post-overflow emergency compaction before the retry.
    EmergencyCompaction,
}

impl CompactionLevel {
    /// Whether this level called the model to produce the rewrite.
    pub const fn ai_assisted(self) -> bool {
        matches!(self, Self::HistorySummarized)
    }
}

/// How the used-token count reported by a context-usage event was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextUsageSource {
    /// Estimated locally from the request bytes before the call.
    Estimated,
    /// Reported by the model provider for the rendered prompt.
    Reported,
}
