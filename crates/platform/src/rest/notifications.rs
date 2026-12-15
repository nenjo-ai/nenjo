use nenjo::{ToolCategory, ToolSpec};
use serde_json::json;

/// Return REST/event-backed notification tool definitions.
pub fn notification_tools() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "search_notification_recipients".into(),
            description: "Search users in the current organization who have configured notification handles. Use this before sending a notification when the prompt names a person ambiguously.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional handle or display-name query. Handles may include or omit the leading @."
                    },
                    "limit": {"type": "integer"}
                },
                "additionalProperties": false
            }),
            category: ToolCategory::Read,
        },
        ToolSpec {
            name: "list_notifications".into(),
            description: "List notification messages. Omit agent to list your received inbox; pass agent to list updates that agent sent across chat, task, and notification sessions, optionally filtered by source_session_id. Use limit and before for pagination.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer"},
                    "before": {
                        "type": "string",
                        "description": "Optional RFC3339 timestamp cursor. Returns notifications older than this timestamp."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Optional agent slug. When set, lists updates authored by that agent regardless of recipient channel type."
                    },
                    "source_session_id": {
                        "type": "string",
                        "description": "Optional source session UUID filter for agent-authored updates."
                    }
                },
                "additionalProperties": false
            }),
            category: ToolCategory::Read,
        },
        ToolSpec {
            name: "send_notification".into(),
            description: "Send a push notification from this agent. Use recipient_handle for a specific user, otherwise the notification is sent to the organization. Use title to label the notification conversation so recipients can tell what it is about. Returns notification_id, scope, recipient, and delivery (queued means the platform accepted it; delivery state can change after push).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "body": {
                        "type": "string",
                        "description": "Notification body shown to users."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional short label used as the conversation title for notifications sent outside a chat session, for example \"Nightly deploy report\"."
                    },
                    "tag": {
                        "type": "string",
                        "description": "Optional collapse tag so newer notifications can replace older ones."
                    },
                    "recipient_handle": {
                        "type": "string",
                        "description": "Optional username or notification handle for a specific recipient, with or without the leading @."
                    }
                },
                "required": ["body"],
                "additionalProperties": false
            }),
            category: ToolCategory::Write,
        },
    ]
}
