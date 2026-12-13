//! Per-call context-pressure control messages.
//!
//! Static control guidance for the context window is injected once per
//! session epoch as part of the `session-context` control message (see
//! `context::runtime::session_contexts`), so its bytes never change across
//! turns and provider prompt caching is unaffected. Each LLM call only
//! appends a compact `<context-budget>` control message reporting the
//! window/trigger/percent numbers. Appending (instead of replacing) keeps the
//! instruction prefix byte-stable and lets transcript replay canonicalize each
//! historical turn to its latest budget update.

use nenjo_models::{ConversationMessage, RuntimeContextMessage};

use super::compaction::percent_used;

pub(crate) const CONTEXT_BUDGET_SCHEMA: &str = "nenjo.context-budget/v1";

pub(crate) const CONTEXT_BUDGET_GUIDANCE: &str = "<context-budget schema=\"nenjo.context-budget/v1\" authority=\"control\">\n<guidance>\
The runtime reports window tokens, the compaction trigger percent, and the estimated percent used. \
Before the estimated percent reaches the trigger percent, older detail is replaced with summaries. \
Persist per-chunk notes to a workspace file or save_memory now. Consumed detail must not be re-read.</guidance>\n</context-budget>";

/// Render the session-epoch context-budget guidance fragment for inclusion in
/// the `session-context` control message. Stable by construction.
pub(crate) fn render_context_budget_guidance() -> &'static str {
    CONTEXT_BUDGET_GUIDANCE
}

pub(crate) fn render_context_budget(
    window_tokens: u64,
    trigger_percent: u8,
    used_tokens: usize,
) -> RuntimeContextMessage {
    let estimated_percent = percent_used(used_tokens, window_tokens);
    let content = format!(
        "<context-budget schema=\"{CONTEXT_BUDGET_SCHEMA}\" authority=\"control\" scope=\"turn-usage\">\n<window tokens=\"{window_tokens}\" trigger_percent=\"{trigger_percent}\" estimated_percent=\"{estimated_percent}\"/>\n</context-budget>"
    );
    RuntimeContextMessage::turn_control(content)
}

/// Append one per-call context-budget update to the conversation.
///
/// The appended message carries only current numbers; static guidance lives in
/// the session-epoch context instead. Older updates are left in place —
/// compaction and transcript replay drain them naturally.
pub(crate) fn append_context_budget(
    messages: &mut Vec<ConversationMessage>,
    context: RuntimeContextMessage,
) {
    messages.push(ConversationMessage::runtime_context(context));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_window_trigger_and_percent() {
        let context = render_context_budget(100_000, 60, 45_000);
        let message = context.content().to_string();
        assert!(message.contains("tokens=\"100000\""));
        assert!(message.contains("trigger_percent=\"60\""));
        assert!(message.contains("estimated_percent=\"45\""));
        assert!(!message.contains("guidance"));
    }

    #[test]
    fn append_preserves_existing_instances() {
        let mut messages = vec![ConversationMessage::runtime_context(
            RuntimeContextMessage::turn_control(
                "<context-budget schema=\"nenjo.context-budget/v1\" authority=\"control\" scope=\"turn-usage\" ok=\"1\"/>",
            ),
        )];
        append_context_budget(
            &mut messages,
            RuntimeContextMessage::turn_control(
                "<context-budget schema=\"nenjo.context-budget/v1\" authority=\"control\" scope=\"turn-usage\" ok=\"2\"/>",
            ),
        );
        assert_eq!(messages.len(), 2);
        assert!(matches!(
            &messages[1],
            ConversationMessage::RuntimeContext(context)
                if context.content().contains("\"turn-usage\" ok=\"2\"")
        ));
    }

    #[test]
    fn guidance_is_static() {
        let first = render_context_budget_guidance();
        let second = render_context_budget_guidance();
        assert_eq!(first, second);
        assert!(first.contains("nenjo.context-budget/v1"));
        assert!(first.contains("<guidance>"));
        assert!(!first.contains("tokens=\""));
    }
}
