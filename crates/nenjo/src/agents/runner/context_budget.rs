//! Per-request context-pressure control messages.
//!
//! Each LLM call replaces a single `<context-budget>` runtime-owned control
//! message so the agent can track window usage and the configured compaction
//! threshold while working through large artifacts. The message is refreshed in
//! place; replacing it (instead of appending) keeps exactly one instance in the
//! conversation and preserves correct behavior under payload compaction.

use nenjo_models::{ConversationMessage, RuntimeContextMessage};

use super::compaction::percent_used;

pub(crate) const CONTEXT_BUDGET_SCHEMA: &str = "nenjo.context-budget/v1";

pub(crate) fn render_context_budget(
    window_tokens: u64,
    trigger_percent: u8,
    used_tokens: usize,
) -> RuntimeContextMessage {
    let estimated_percent = percent_used(used_tokens, window_tokens);
    let content = format!(
        "<context-budget schema=\"{CONTEXT_BUDGET_SCHEMA}\" authority=\"control\">\n\
         <window tokens=\"{window_tokens}\" trigger_percent=\"{trigger_percent}\" estimated_percent=\"{estimated_percent}\"/>\n\
         <guidance>As estimated_percent approaches trigger_percent, older detail is replaced with summaries. \
         Persist per-chunk notes to a workspace file or save_memory now. Consumed pages must not be re-read; \
         summarize them and move on.</guidance>\n\
         </context-budget>"
    );
    RuntimeContextMessage::turn_control(content)
}

/// Insert or refresh the single context-budget control message.
///
/// The previous instance (if any) is found by scanning for the
/// `nenjo.context-budget/v1` schema tag and replaced in place, which keeps the
/// message byte-stable for transcript replay and robust to messages being
/// drained or spliced by compaction.
pub(crate) fn upsert_context_budget(
    messages: &mut Vec<ConversationMessage>,
    context: RuntimeContextMessage,
) {
    if let Some(index) = messages.iter().position(|message| {
        matches!(
            message,
            ConversationMessage::RuntimeContext(candidate)
                if candidate.content().contains(CONTEXT_BUDGET_SCHEMA)
        )
    }) {
        messages[index] = ConversationMessage::runtime_context(context);
    } else {
        messages.push(ConversationMessage::runtime_context(context));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget_message(percent: &str) -> ConversationMessage {
        ConversationMessage::runtime_context(RuntimeContextMessage::turn_control(format!(
            "<context-budget schema=\"{CONTEXT_BUDGET_SCHEMA}\" authority=\"control\">{}",
            percent
        )))
    }

    #[test]
    fn renders_window_trigger_and_percent() {
        let context = render_context_budget(100_000, 60, 45_000);
        let message = context.content().to_string();
        assert!(message.contains("tokens=\"100000\""));
        assert!(message.contains("trigger_percent=\"60\""));
        assert!(message.contains("estimated_percent=\"45\""));
    }

    #[test]
    fn upsert_replaces_existing_instance_in_place() {
        let mut messages = vec![ConversationMessage::user("first")];
        upsert_context_budget(
            &mut messages,
            RuntimeContextMessage::turn_control(format!(
                "<context-budget schema=\"{CONTEXT_BUDGET_SCHEMA}\" ok=\"1\"/>"
            )),
        );
        assert_eq!(messages.len(), 2);
        upsert_context_budget(
            &mut messages,
            RuntimeContextMessage::turn_control(format!(
                "<context-budget schema=\"{CONTEXT_BUDGET_SCHEMA}\" ok=\"2\"/>"
            )),
        );
        assert_eq!(messages.len(), 2);
        let ConversationMessage::RuntimeContext(budget) = &messages[1] else {
            panic!("context-budget must remain a runtime-context message")
        };
        assert!(budget.content().contains("\"2\""));
    }

    #[test]
    fn upsert_after_drain_replaces_not_pushes() {
        let mut messages = vec![ConversationMessage::user("first"), budget_message("old")];
        messages.remove(0);
        upsert_context_budget(
            &mut messages,
            RuntimeContextMessage::turn_control(format!(
                "<context-budget schema=\"{CONTEXT_BUDGET_SCHEMA}\" ok=\"new\"/>"
            )),
        );
        assert_eq!(messages.len(), 1);
        let ConversationMessage::RuntimeContext(budget) = &messages[0] else {
            panic!("context-budget must be in place")
        };
        assert!(budget.content().contains("\"new\""));
    }
}
