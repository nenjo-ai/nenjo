//! Agent configuration.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Default upper bound for model turns in an agent execution.
pub const DEFAULT_AGENT_MAX_TURNS: usize = 100;
pub const DEFAULT_MAX_ACTIVE_NESTED_RUNS: usize = 3;
pub const DEFAULT_MAX_SUB_AGENTS_PER_SPAWN: usize = 3;
/// Default cumulative budget for consecutive empty async waits.
pub const DEFAULT_WAIT_BUDGET_SECONDS: u64 = 1800;

/// Per-agent configuration that controls turn loop behavior.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Whether to compact older conversation context as the model window fills.
    #[serde(default = "default_compact_context")]
    pub compact_context: bool,
    #[serde(default = "default_context_compaction_trigger_percent")]
    pub context_compaction_trigger_percent: u8,
    #[serde(default = "default_max_model_request_payload_bytes")]
    pub max_model_request_payload_bytes: usize,
    pub parallel_tools: bool,
    #[serde(default = "default_agent_max_turns")]
    pub max_turns: usize,
    #[serde(default = "default_agent_max_history_messages")]
    pub max_history_messages: usize,
    #[serde(default = "default_agent_tool_dispatcher")]
    pub tool_dispatcher: String,
    #[serde(default = "default_max_delegation_depth")]
    pub max_delegation_depth: u32,
    /// Maximum ability, delegation, and sub-agent runs active for one agent.
    #[serde(default = "default_max_active_nested_runs")]
    pub max_active_nested_runs: usize,
    /// Runnable descendants shared across every level of one root execution.
    #[serde(default = "default_max_active_descendants")]
    pub max_active_descendants: usize,
    /// Additional unfinished children accepted by each parent.
    #[serde(default = "default_max_pending_nested_runs")]
    pub max_pending_nested_runs: usize,
    /// Maximum wait for a runnable descendant slot.
    #[serde(default = "default_nested_queue_timeout_secs")]
    pub nested_queue_timeout_secs: u64,
    /// Cumulative budget for consecutive empty async waits before the
    /// operation transitions to `budget_exhausted`. Reset by any update.
    #[serde(default = "default_wait_budget_seconds")]
    pub wait_budget_seconds: u64,
    /// Maximum child requests accepted by one `spawn_sub_agents` call.
    #[serde(default = "default_max_sub_agents_per_spawn")]
    pub max_sub_agents_per_spawn: usize,
    /// Per-model bytes-per-token overrides for the compaction token
    /// estimate, keyed by `"provider/model"` (for example
    /// `"vllm/GLM-5.3-Flash-EXL3"`). Takes precedence over the model
    /// manifest's `estimated_bytes_per_token`; values are clamped to
    /// `1..=8`. Useful when model manifests are synced from the platform
    /// and cannot carry tokenizer-specific fields.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub compaction_bytes_per_token: HashMap<String, u32>,
}

fn default_max_active_descendants() -> usize {
    6
}
fn default_wait_budget_seconds() -> u64 {
    DEFAULT_WAIT_BUDGET_SECONDS
}
fn default_max_pending_nested_runs() -> usize {
    32
}
fn default_nested_queue_timeout_secs() -> u64 {
    300
}

fn default_max_delegation_depth() -> u32 {
    3
}

fn default_max_active_nested_runs() -> usize {
    DEFAULT_MAX_ACTIVE_NESTED_RUNS
}

fn default_max_sub_agents_per_spawn() -> usize {
    DEFAULT_MAX_SUB_AGENTS_PER_SPAWN
}

fn default_compact_context() -> bool {
    true
}

fn default_context_compaction_trigger_percent() -> u8 {
    60
}

fn default_max_model_request_payload_bytes() -> usize {
    8 * 1024 * 1024
}

fn default_agent_max_turns() -> usize {
    DEFAULT_AGENT_MAX_TURNS
}

fn default_agent_max_history_messages() -> usize {
    50
}

fn default_agent_tool_dispatcher() -> String {
    "auto".into()
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            compact_context: default_compact_context(),
            context_compaction_trigger_percent: default_context_compaction_trigger_percent(),
            max_model_request_payload_bytes: default_max_model_request_payload_bytes(),
            max_turns: default_agent_max_turns(),
            max_history_messages: default_agent_max_history_messages(),
            parallel_tools: true,
            tool_dispatcher: default_agent_tool_dispatcher(),
            max_delegation_depth: default_max_delegation_depth(),
            max_active_nested_runs: default_max_active_nested_runs(),
            max_active_descendants: default_max_active_descendants(),
            max_pending_nested_runs: default_max_pending_nested_runs(),
            nested_queue_timeout_secs: default_nested_queue_timeout_secs(),
            wait_budget_seconds: default_wait_budget_seconds(),
            max_sub_agents_per_spawn: default_max_sub_agents_per_spawn(),
            compaction_bytes_per_token: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::TurnLoopConfig;

    #[test]
    fn agent_and_turn_loop_defaults_share_the_hundred_turn_limit() {
        assert_eq!(AgentConfig::default().max_turns, 100);
        assert_eq!(TurnLoopConfig::default().max_turns, 100);
        assert_eq!(DEFAULT_AGENT_MAX_TURNS, 100);
    }

    #[test]
    fn context_compaction_is_enabled_by_default() {
        assert!(AgentConfig::default().compact_context);

        let config: AgentConfig = serde_json::from_value(serde_json::json!({
            "parallel_tools": true
        }))
        .expect("partial agent config");

        assert!(config.compact_context);

        let disabled: AgentConfig = serde_json::from_value(serde_json::json!({
            "compact_context": false,
            "parallel_tools": true
        }))
        .expect("agent config with compaction disabled");

        assert!(!disabled.compact_context);
    }

    #[test]
    fn nested_run_limits_default_to_three() {
        let config = AgentConfig::default();
        assert_eq!(config.max_active_nested_runs, 3);
        assert_eq!(config.max_sub_agents_per_spawn, 3);
        assert!(config.compaction_bytes_per_token.is_empty());
    }

    #[test]
    fn compaction_bytes_per_token_overrides_parse_from_config() {
        let config: AgentConfig = serde_json::from_value(serde_json::json!({
            "parallel_tools": true,
            "compaction_bytes_per_token": {
                "vllm/GLM-5.3-Flash-EXL3": 3
            }
        }))
        .expect("agent config with compaction override");

        assert_eq!(
            config
                .compaction_bytes_per_token
                .get("vllm/GLM-5.3-Flash-EXL3"),
            Some(&3)
        );
    }
}
