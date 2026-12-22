//! Read-only agent tools for browsing prior sessions and transcripts.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use nenjo_sessions::{
    SessionRecord, SessionRuntime, SessionStatus, SessionSummary, SessionTranscriptEvent,
    SessionTranscriptEventPayload, TranscriptQuery,
};

use nenjo_harness::SessionSearchFilter;

use super::{Tool, ToolCategory, ToolResult};

const SESSION_LIST_TOOL_NAME: &str = "session_list";
const SESSION_READ_TOOL_NAME: &str = "session_read";
const SESSION_SEARCH_TOOL_NAME: &str = "session_search";

const LIST_DEFAULT_LIMIT: usize = 20;
const LIST_MAX_LIMIT: usize = 50;
const READ_MAX_LIMIT: usize = 50;
const EVENT_PREVIEW_MAX_CHARS: usize = 500;
/// Default cap for long text bodies (assistant text, final outputs). The
/// `session_read(full=true)` path returns them uncapped.
const EVENT_TEXT_MAX_CHARS: usize = 4_000;
const SEARCH_MAX_LIMIT: usize = 50;

/// Shared read access to the session runtime behind the history tools.
pub(crate) type SessionHistoryBackend = Arc<dyn SessionRuntime>;

/// `session_list`: paginated, filtered session summaries.
pub(crate) struct SessionListTool {
    backend: SessionHistoryBackend,
}

/// `session_read`: bounded transcript reads for one session.
pub(crate) struct SessionReadTool {
    backend: SessionHistoryBackend,
}

/// `session_search`: index-backed full-text search over session summaries and
/// transcripts, with a lexical substring fallback.
pub(crate) struct SessionSearchTool {
    backend: SessionHistoryBackend,
    search_service: Option<Arc<nenjo_harness::SessionSearchService>>,
}

pub(crate) fn session_history_tools(
    backend: SessionHistoryBackend,
    search_service: Option<Arc<nenjo_harness::SessionSearchService>>,
) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SessionListTool {
            backend: backend.clone(),
        }),
        Arc::new(SessionReadTool {
            backend: backend.clone(),
        }),
        Arc::new(SessionSearchTool {
            backend,
            search_service,
        }),
    ]
}

fn session_label(record: &SessionRecord) -> String {
    record
        .summary
        .title
        .clone()
        .or_else(|| record.summary.first_user_prompt.clone())
        .unwrap_or_default()
}

fn bounded(text: &str, max_chars: usize) -> String {
    SessionSummary::bounded(text, max_chars)
}

/// Bound a long text body and mark truncation explicitly so a reader can tell
/// a complete message from a truncated one. `full` returns the text verbatim.
fn bounded_text(text: &str, max_chars: usize, full: bool) -> String {
    if full {
        return text.to_string();
    }
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let mut output: String = text.chars().take(max_chars).collect();
    output.push_str(&format!(
        "... [truncated, {} chars omitted]",
        total_chars - max_chars
    ));
    output
}

fn session_summary_row(record: &SessionRecord) -> serde_json::Value {
    let now = chrono::Utc::now();
    let waiting = record.status == SessionStatus::Waiting;
    let age_seconds = now
        .signed_duration_since(record.created_at)
        .num_seconds()
        .max(0);
    let waiting_age_seconds = waiting.then(|| {
        now.signed_duration_since(record.updated_at)
            .num_seconds()
            .max(0)
    });
    let waiting_since = waiting.then(|| record.updated_at.to_rfc3339());
    let waiting_reason = waiting.then(|| {
        record
            .summary
            .last_progress_message
            .clone()
            .or_else(|| record.summary.last_error_summary.clone())
            .unwrap_or_else(|| "waiting without progress detail".to_string())
    });
    json!({
        "session_id": record.session_id,
        "kind": record.kind,
        "status": record.status,
        "title_or_first_prompt": session_label(record),
        "agent": record.agent,
        "project": record.project,
        "task_id": record.task_id,
        "execution_run_id": record.execution_run_id,
        "created_at": record.created_at.to_rfc3339(),
        "updated_at": record.updated_at.to_rfc3339(),
        "age_seconds": age_seconds,
        "waiting_since": waiting_since,
        "waiting_age_seconds": waiting_age_seconds,
        "waiting_reason": waiting_reason,
        "last_error_summary": record.summary.last_error_summary,
        "last_progress_message": record.summary.last_progress_message,
    })
}

fn parse_limit(args: &serde_json::Value, default: usize, max: usize) -> usize {
    args.get("limit")
        .and_then(serde_json::Value::as_u64)
        .map(|value| value.min(max as u64) as usize)
        .unwrap_or(default)
        .max(1)
}

fn parse_timestamp(
    args: &serde_json::Value,
    key: &str,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let Some(value) = value.as_str() else {
        return Err(format!(
            "'{key}' must be an RFC3339 timestamp with a timezone offset, for example 2026-12-15T09:00:00Z"
        ));
    };
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|parsed| Some(parsed.with_timezone(&chrono::Utc)))
        .map_err(|_| {
            format!(
                "'{key}' must be an RFC3339 timestamp with a timezone offset, got '{value}'; for example 2026-12-15T09:00:00Z"
            )
        })
}

fn parse_kind(args: &serde_json::Value) -> Option<nenjo_sessions::SessionKind> {
    match args.get("kind").and_then(serde_json::Value::as_str) {
        Some("chat") => Some(nenjo_sessions::SessionKind::Chat),
        Some("task") => Some(nenjo_sessions::SessionKind::Task),
        Some("domain") => Some(nenjo_sessions::SessionKind::Domain),
        _ => None,
    }
}

fn parse_status(args: &serde_json::Value) -> Option<SessionStatus> {
    match args.get("status").and_then(serde_json::Value::as_str) {
        Some("pending") => Some(SessionStatus::Pending),
        Some("active") => Some(SessionStatus::Active),
        Some("paused") => Some(SessionStatus::Paused),
        Some("waiting") => Some(SessionStatus::Waiting),
        Some("completed") => Some(SessionStatus::Completed),
        Some("cancelled") => Some(SessionStatus::Cancelled),
        Some("failed") => Some(SessionStatus::Failed),
        _ => None,
    }
}

/// Cursor format: `updated_at_rfc3339|session_id`; sorts after every record
/// with an older (updated_at, session_id) pair.
fn encode_cursor(record: &SessionRecord) -> String {
    format!("{}|{}", record.updated_at.to_rfc3339(), record.session_id)
}

fn decode_cursor(cursor: &str) -> Option<(chrono::DateTime<chrono::Utc>, uuid::Uuid)> {
    let (timestamp, session_id) = cursor.split_once('|')?;
    let timestamp = chrono::DateTime::parse_from_rfc3339(timestamp)
        .ok()?
        .with_timezone(&chrono::Utc);
    let session_id = uuid::Uuid::parse_str(session_id).ok()?;
    Some((timestamp, session_id))
}

fn cursor_boundary(record: &SessionRecord, cursor: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if let Some((timestamp, session_id)) = decode_cursor(cursor) {
        let record_updated: chrono::DateTime<chrono::Utc> = record.updated_at;
        return record_updated
            .cmp(&timestamp)
            .then(record.session_id.cmp(&session_id));
    }
    Ordering::Greater
}

fn matches_filters(
    record: &SessionRecord,
    kind: Option<nenjo_sessions::SessionKind>,
    status: Option<SessionStatus>,
    agent: Option<&str>,
    project: Option<&str>,
    after: Option<chrono::DateTime<chrono::Utc>>,
    before: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    if let Some(kind) = kind
        && record.kind != kind
    {
        return false;
    }
    if let Some(status) = status
        && record.status != status
    {
        return false;
    }
    if let Some(agent) = agent
        && record.agent.as_deref() != Some(agent)
    {
        return false;
    }
    if let Some(project) = project
        && record.project.as_deref() != Some(project)
    {
        return false;
    }
    if let Some(after) = after
        && record.updated_at <= after
    {
        return false;
    }
    if let Some(before) = before
        && record.updated_at >= before
    {
        return false;
    }
    true
}

/// Session list filters shared by `session_list` and pagination helpers.
struct SessionListFilters {
    kind: Option<nenjo_sessions::SessionKind>,
    status: Option<SessionStatus>,
    agent: Option<String>,
    project: Option<String>,
    after: Option<chrono::DateTime<chrono::Utc>>,
    before: Option<chrono::DateTime<chrono::Utc>>,
    cursor: Option<String>,
    requested_limit: usize,
    limit: usize,
    limit_cap: usize,
}

impl SessionListFilters {
    fn from_args(
        args: &serde_json::Value,
        default_limit: usize,
        max_limit: usize,
    ) -> Result<Self, String> {
        Ok(Self {
            kind: parse_kind(args),
            status: parse_status(args),
            agent: args
                .get("agent")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            project: args
                .get("project")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            after: parse_timestamp(args, "after")?,
            before: parse_timestamp(args, "before")?,
            requested_limit: args
                .get("limit")
                .and_then(serde_json::Value::as_u64)
                .map(|value| value as usize)
                .unwrap_or(default_limit),
            limit_cap: max_limit,
            cursor: args
                .get("cursor")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            limit: parse_limit(args, default_limit, max_limit),
        })
    }
}

fn listed_sessions<'a>(
    records: &'a [SessionRecord],
    filters: &SessionListFilters,
) -> (Vec<&'a SessionRecord>, Option<String>) {
    let SessionListFilters {
        kind,
        status,
        agent,
        project,
        after,
        before,
        cursor,
        limit,
        ..
    } = filters;
    let mut matching: Vec<&SessionRecord> = records
        .iter()
        .filter(|record| {
            matches_filters(
                record,
                *kind,
                *status,
                agent.as_deref(),
                project.as_deref(),
                *after,
                *before,
            ) && cursor
                .as_deref()
                .is_none_or(|cursor| cursor_boundary(record, cursor) == std::cmp::Ordering::Greater)
        })
        .collect();
    matching.sort_by(|left, right| {
        left.updated_at
            .cmp(&right.updated_at)
            .then(left.session_id.cmp(&right.session_id))
    });
    let page: Vec<&SessionRecord> = matching.iter().take(*limit).copied().collect();
    let next_cursor = if matching.len() > *limit {
        page.last().map(|record| encode_cursor(record))
    } else {
        None
    };
    (page, next_cursor)
}

fn transcript_event_row(event: &SessionTranscriptEvent, full: bool) -> serde_json::Value {
    let payload = match &event.payload {
        SessionTranscriptEventPayload::SessionStarted { title } => json!({
            "type": "session_started",
            "title": title.as_deref().map(|title| bounded(title, EVENT_PREVIEW_MAX_CHARS)),
        }),
        SessionTranscriptEventPayload::ConversationMessage { message } => match message {
            nenjo_models::ConversationMessage::RuntimeContext(context) => json!({
                "type": "runtime_context",
                "scope": context.scope().as_str(),
                "authority": context.authority().as_str(),
            }),
            _ => {
                let role = match message {
                    nenjo_models::ConversationMessage::Chat(chat) => Some(chat.role),
                    _ => None,
                };
                let text = match message {
                    nenjo_models::ConversationMessage::Chat(chat) => Some(chat.content.as_str()),
                    nenjo_models::ConversationMessage::AssistantToolCalls { text, .. } => {
                        text.as_deref()
                    }
                    nenjo_models::ConversationMessage::ToolResults(_) => None,
                    nenjo_models::ConversationMessage::ArtifactAnalysis(analysis) => {
                        Some(analysis.text.as_str())
                    }
                    nenjo_models::ConversationMessage::RuntimeContext(_) => None,
                };
                let mut row = json!({
                    "type": "conversation_message",
                    "role": role,
                    "text": text
                        .map(|text| bounded_text(text, EVENT_TEXT_MAX_CHARS, full)),
                });
                if let nenjo_models::ConversationMessage::AssistantToolCalls {
                    tool_calls, ..
                } = message
                {
                    row["tool_names"] = json!(
                        tool_calls
                            .iter()
                            .map(|call| call.name.clone())
                            .collect::<Vec<_>>()
                    );
                }
                row
            }
        },
        SessionTranscriptEventPayload::DomainActivated {
            domain_name,
            user_message_preview,
            ..
        } => json!({
            "type": "domain_activated",
            "domain_name": domain_name,
            "user_message_preview": user_message_preview,
        }),
        SessionTranscriptEventPayload::DomainDeactivated { domain_name, .. } => {
            json!({ "type": "domain_deactivated", "domain_name": domain_name })
        }
        SessionTranscriptEventPayload::ToolCalls {
            tool_names,
            text_preview,
            ..
        } => json!({
            "type": "tool_calls",
            "tool_names": tool_names,
            "text_preview": text_preview,
        }),
        SessionTranscriptEventPayload::ToolResult {
            tool_name,
            success,
            output_preview,
            error_preview,
            ..
        } => json!({
            "type": "tool_result",
            "tool_name": tool_name,
            "success": success,
            "output_preview": output_preview,
            "error_preview": error_preview,
        }),
        SessionTranscriptEventPayload::AbilityStarted { ability_name, .. } => {
            json!({ "type": "ability_started", "ability_name": ability_name })
        }
        SessionTranscriptEventPayload::AbilityCompleted {
            ability_name,
            success,
            final_output,
            ..
        } => json!({
            "type": "ability_completed",
            "ability_name": ability_name,
            "success": success,
            "final_output": bounded_text(final_output, EVENT_TEXT_MAX_CHARS, full),
        }),
        SessionTranscriptEventPayload::DelegationStarted {
            target_agent_name,
            task_input,
            ..
        } => json!({
            "type": "delegation_started",
            "target_agent_name": target_agent_name,
            "task_input": bounded(task_input, EVENT_PREVIEW_MAX_CHARS),
        }),
        SessionTranscriptEventPayload::DelegationCompleted {
            target_agent_name,
            success,
            final_output,
            ..
        } => json!({
            "type": "delegation_completed",
            "target_agent_name": target_agent_name,
            "success": success,
            "final_output": bounded_text(final_output, EVENT_TEXT_MAX_CHARS, full),
        }),
        SessionTranscriptEventPayload::TurnCompleted { final_output } => json!({
            "type": "turn_completed",
            "final_output": bounded_text(final_output, EVENT_TEXT_MAX_CHARS, full),
        }),
        SessionTranscriptEventPayload::HistoryCompacted {
            level,
            ai_assisted,
            messages_before,
            messages_after,
            estimated_tokens_before,
            estimated_tokens_after,
            ..
        } => json!({
            "type": "history_compacted",
            "level": level,
            "ai_assisted": ai_assisted,
            "messages_before": messages_before,
            "messages_after": messages_after,
            "estimated_tokens_before": estimated_tokens_before,
            "estimated_tokens_after": estimated_tokens_after,
        }),
        SessionTranscriptEventPayload::TurnInterrupted { reason } => {
            json!({ "type": "turn_interrupted", "reason": reason })
        }
        SessionTranscriptEventPayload::SessionFailed { code, summary } => json!({
            "type": "session_failed",
            "code": code,
            "summary": bounded(summary, EVENT_PREVIEW_MAX_CHARS),
        }),
    };
    json!({
        "seq": event.seq,
        "recorded_at": event.recorded_at.to_rfc3339(),
        "payload": payload,
    })
}

fn search_matches(record: &SessionRecord, query_lower: &str) -> bool {
    let haystacks = [
        session_label(record),
        record
            .summary
            .last_error_summary
            .clone()
            .unwrap_or_default(),
        record
            .summary
            .last_progress_message
            .clone()
            .unwrap_or_default(),
        record.agent.clone().unwrap_or_default(),
        record.project.clone().unwrap_or_default(),
    ];
    haystacks
        .iter()
        .any(|haystack| haystack.to_lowercase().contains(query_lower))
}

fn invalid_arguments(error: &str) -> ToolResult {
    ToolResult {
        success: false,
        output: String::new().into(),
        error: Some(error.to_string()),
    }
}

#[async_trait]
impl Tool for SessionListTool {
    fn name(&self) -> &str {
        SESSION_LIST_TOOL_NAME
    }

    fn description(&self) -> &str {
        "List prior sessions on this worker, newest first, with pagination. Returns truncated=true when more sessions match than the page limit. Each row includes the session id, kind (chat/task/domain), status, title or first user prompt, agent, project, timestamps, and last error. Waiting rows include age, waiting_since, and waiting_reason so stale parked sessions are actionable. Use session_read to inspect a session's transcript."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "kind": {
                    "type": "string",
                    "enum": ["chat", "task", "domain"],
                    "description": "Filter by session kind."
                },
                "status": {
                    "type": "string",
                    "enum": ["pending", "active", "paused", "waiting", "completed", "cancelled", "failed"],
                    "description": "Filter by session status."
                },
                "agent": {
                    "type": "string",
                    "description": "Filter by exact agent slug."
                },
                "project": {
                    "type": "string",
                    "description": "Filter by exact project slug."
                },
                "after": {
                    "type": "string",
                    "description": "Only sessions updated after this RFC 3339 timestamp."
                },
                "before": {
                    "type": "string",
                    "description": "Only sessions updated before this RFC 3339 timestamp."
                },
                "limit": {
                    "type": "integer",
                    "description": format!("Maximum rows to return (default {LIST_DEFAULT_LIMIT}, max {LIST_MAX_LIMIT}).")
                },
                "cursor": {
                    "type": "string",
                    "description": "Opaque next_cursor from a previous page."
                }
            },
            "additionalProperties": false
        })
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Read
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Some(other) = args.get("kind").and_then(serde_json::Value::as_str)
            && !matches!(other, "chat" | "task" | "domain")
        {
            return Ok(invalid_arguments(&format!("unknown session kind: {other}")));
        }
        if let Some(other) = args.get("status").and_then(serde_json::Value::as_str)
            && !matches!(
                other,
                "pending" | "active" | "paused" | "waiting" | "completed" | "cancelled" | "failed"
            )
        {
            return Ok(invalid_arguments(&format!(
                "unknown session status: {other}"
            )));
        }
        let filters = match SessionListFilters::from_args(&args, LIST_DEFAULT_LIMIT, LIST_MAX_LIMIT)
        {
            Ok(filters) => filters,
            Err(error) => return Ok(invalid_arguments(&error)),
        };

        let records = self.backend.list_sessions().await?;
        let (page, next_cursor) = listed_sessions(&records, &filters);
        let rows: Vec<serde_json::Value> = page
            .iter()
            .map(|record| session_summary_row(record))
            .collect();
        let truncated = next_cursor.is_some();
        let output = json!({
            "sessions": rows,
            "next_cursor": next_cursor,
            "truncated": truncated,
            "limit": filters.limit,
            "requested_limit": filters.requested_limit,
            "limit_cap": filters.limit_cap,
        });
        Ok(ToolResult::success(output.to_string()))
    }
}

#[async_trait]
impl Tool for SessionReadTool {
    fn name(&self) -> &str {
        SESSION_READ_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Read a session's transcript in bounded pages, ordered by sequence number. Returns events with role/text or tool previews plus next_seq for continuation. The envelope also includes last_seq, event_count, and after_seq_beyond_last so a past-end read is distinguishable from a genuine zero-event session. Long text bodies (assistant messages, ability/delegation/turn final outputs) are capped at 4000 chars and marked with '... [truncated, N chars omitted]'; pass full=true to return them uncapped. Combine with session_list to find sessions."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": "Session UUID to read."
                },
                "after_seq": {
                    "type": "integer",
                    "description": "Return events with seq strictly greater than this value."
                },
                "limit": {
                    "type": "integer",
                    "description": format!("Maximum events to return (default {READ_MAX_LIMIT}, max {READ_MAX_LIMIT}).")
                },
                "full": {
                    "type": "boolean",
                    "description": "Return long message and final_output text uncapped instead of truncating it at 4000 chars with an explicit marker."
                }
            },
            "required": ["session_id"],
            "additionalProperties": false
        })
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Read
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let Some(session_id) = args
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
        else {
            return Ok(invalid_arguments("session_id must be a UUID"));
        };
        let after_seq = args.get("after_seq").and_then(serde_json::Value::as_u64);
        let limit = parse_limit(&args, READ_MAX_LIMIT, READ_MAX_LIMIT);
        let full = args
            .get("full")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        let record = self.backend.get_session(session_id).await?;
        let Some(record) = record else {
            return Ok(invalid_arguments(&format!(
                "session {session_id} not found"
            )));
        };
        let events = self
            .backend
            .read_transcript(
                session_id,
                TranscriptQuery {
                    after_seq,
                    limit: Some(limit),
                },
            )
            .await?;
        let rows: Vec<serde_json::Value> = events
            .iter()
            .map(|event| transcript_event_row(event, full))
            .collect();
        let next_seq = events.last().map(|event| event.seq);
        let last_seq = record
            .summary
            .last_transcript_seq
            .max(events.last().map(|event| event.seq).unwrap_or(0));
        let last_seq = (last_seq > 0).then_some(last_seq);
        let after_seq_beyond_last = after_seq.is_some_and(|after| match last_seq {
            Some(last_seq) => after > last_seq,
            None => false,
        });
        let output = json!({
            "session_id": session_id,
            "kind": record.kind,
            "status": record.status,
            "title_or_first_prompt": session_label(&record),
            "events": rows,
            "next_seq": next_seq,
            "last_seq": last_seq,
            "event_count": last_seq.unwrap_or(0),
            "after_seq_beyond_last": after_seq_beyond_last,
        });
        Ok(ToolResult::success(output.to_string()))
    }
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn name(&self) -> &str {
        SESSION_SEARCH_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Full-text search over prior sessions. Index-backed BM25 search covers titles, first user prompts, error summaries, and full transcript bodies (user, assistant, tool text, and tool call status); falls back to a substring scan when the index is unavailable. Pass status=error to find failed tool calls. Results are ranked by relevance with matched fields and excerpts. Use session_read to inspect a match from its seq."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search terms; all terms must match (AND semantics)."
                },
                "kind": {
                    "type": "string",
                    "enum": ["chat", "task", "domain"],
                    "description": "Filter by session kind."
                },
                "status": {
                    "type": "string",
                    "enum": ["error", "ok", "interrupted"],
                    "description": "Filter by event status: errored tool calls, successful events, or interrupted turns."
                },
                "search_transcripts": {
                    "type": "boolean",
                    "description": "Include transcript bodies in the search, not just session summaries. Default true."
                },
                "limit": {
                    "type": "integer",
                    "description": format!("Maximum hits to return (default {LIST_DEFAULT_LIMIT}, max {SEARCH_MAX_LIMIT}).")
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Read
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let Some(query) = args.get("query").and_then(serde_json::Value::as_str) else {
            return Ok(invalid_arguments("query is required"));
        };
        if query.trim().is_empty() {
            return Ok(invalid_arguments("query must not be empty"));
        }
        if let Some(other) = args.get("kind").and_then(serde_json::Value::as_str)
            && !matches!(other, "chat" | "task" | "domain")
        {
            return Ok(invalid_arguments(&format!("unknown session kind: {other}")));
        }
        if let Some(other) = args.get("status").and_then(serde_json::Value::as_str)
            && !matches!(other, "error" | "ok" | "interrupted")
        {
            return Ok(invalid_arguments(&format!("unknown event status: {other}")));
        }
        let include_transcripts = args
            .get("search_transcripts")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let kind = parse_kind(&args);
        let filter = SessionSearchFilter {
            kind: kind.map(|kind| match kind {
                nenjo_sessions::SessionKind::Chat => "chat".to_string(),
                nenjo_sessions::SessionKind::Task => "task".to_string(),
                nenjo_sessions::SessionKind::Domain => "domain".to_string(),
            }),
            status: args
                .get("status")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
        };
        let limit = parse_limit(&args, LIST_DEFAULT_LIMIT, SEARCH_MAX_LIMIT);

        // Index-backed path when a search service is wired and transcripts are
        // in scope; otherwise (or on index failure) fall back to the summary
        // substring scan over session records.
        let mut index_error: Option<String> = None;
        if let Some(service) = self.search_service.as_ref() {
            match service
                .search_report(query, &filter, limit, include_transcripts)
                .await
            {
                Ok(report) => {
                    let session_ids: std::collections::HashSet<uuid::Uuid> =
                        report.hits.iter().map(|hit| hit.session_id).collect();
                    let records = self.backend.list_sessions().await?;
                    let rows: Vec<serde_json::Value> = report
                        .hits
                        .iter()
                        .map(|hit| {
                            let record = records
                                .iter()
                                .find(|record| record.session_id == hit.session_id);
                            let mut row = match record {
                                Some(record) => session_summary_row(record),
                                None => json!({ "session_id": hit.session_id }),
                            };
                            row["hit_seq"] = json!(hit.seq);
                            row["hit_role"] = json!(hit.role);
                            row["hit_status"] = json!(hit.status);
                            row["score"] = json!(hit.score);
                            row["matched_fields"] = json!(hit.matched_fields);
                            row["excerpt"] = json!(hit.excerpt);
                            row
                        })
                        .collect();
                    let hint = if report.hits.is_empty() {
                        Some(if report.documents_scanned == 0 {
                            "No sessions are indexed yet; run a turn or verify the transcript store."
                        } else if report.retried_any {
                            "No conjunction hits; retried with OR ranking. Check query_terms and matched_terms."
                        } else {
                            "No hits; narrow or broaden the query terms."
                        })
                    } else {
                        None
                    };
                    let output = json!({
                        "query": query,
                        "engine": report.engine,
                        "documents_scanned": report.documents_scanned,
                        "sessions_scanned": report.sessions_scanned,
                        "matched_sessions": session_ids.len(),
                        "query_terms": report.query_terms,
                        "matched_terms": report.matched_terms,
                        "retried_any": report.retried_any,
                        "index_error": report.index_error,
                        "hint": hint,
                        "matches": rows,
                    });
                    return Ok(ToolResult::success(output.to_string()));
                }
                Err(error) => {
                    index_error = Some(error.to_string());
                }
            }
        }

        // Lexical fallback: summary fields only.
        let query_lower = query.trim().to_lowercase();
        let records = self.backend.list_sessions().await?;
        let mut matches: Vec<&SessionRecord> = records
            .iter()
            .filter(|record| {
                kind.is_none_or(|kind| record.kind == kind) && search_matches(record, &query_lower)
            })
            .collect();
        matches.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then(right.session_id.cmp(&left.session_id))
        });
        matches.truncate(limit);
        let rows: Vec<serde_json::Value> = matches
            .iter()
            .map(|record| session_summary_row(record))
            .collect();
        let hint = if rows.is_empty() {
            Some(
                "No summary-field matches; the index may be unavailable or transcripts are not in scope.",
            )
        } else {
            None
        };
        let output = json!({
            "query": query,
            "engine": "lexical",
            "documents_scanned": records.len(),
            "sessions_scanned": records.len(),
            "matched_sessions": rows.len(),
            "matched_terms": [],
            "retried_any": false,
            "index_error": index_error,
            "hint": hint,
            "matches": rows,
        });
        Ok(ToolResult::success(output.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nenjo_harness::session::{TurnEventContext, session_runtime_events_from_turn_event};
    use nenjo_harness::{FileSessionRuntime, FileSessionStores};
    use nenjo_models::ConversationMessage;
    use nenjo_sessions::{
        SessionKind, SessionLeaseRequest, SessionOwnerKind, SessionRuntimeEvent, SessionUpsert,
    };

    fn event(payload: SessionTranscriptEventPayload) -> SessionTranscriptEvent {
        SessionTranscriptEvent {
            session_id: uuid::Uuid::new_v4(),
            seq: 1,
            recorded_at: chrono::Utc::now(),
            turn_id: None,
            payload,
        }
    }

    fn payload_of_row(row: &serde_json::Value) -> &serde_json::Value {
        &row["payload"]
    }

    #[test]
    fn long_turn_output_is_marked_with_omitted_count_and_full_bypasses_the_cap() {
        let text = "a".repeat(EVENT_TEXT_MAX_CHARS + 250);
        let event = event(SessionTranscriptEventPayload::TurnCompleted {
            final_output: text.clone(),
        });

        let truncated = transcript_event_row(&event, false);
        let rendered = payload_of_row(&truncated)["final_output"].as_str().unwrap();
        assert!(rendered.starts_with(&"a".repeat(EVENT_TEXT_MAX_CHARS)[..]));
        assert!(rendered.ends_with("... [truncated, 250 chars omitted]"));

        let full = transcript_event_row(&event, true);
        assert_eq!(payload_of_row(&full)["final_output"], text);
    }

    #[test]
    fn conversation_text_over_legacy_500_cap_is_retained_and_marked_only_past_limit() {
        // Previously every assistant message was cut at 500 chars with no marker.
        let medium = "b".repeat(501);
        let medium_event = event(SessionTranscriptEventPayload::ConversationMessage {
            message: ConversationMessage::assistant(medium.clone()),
        });
        let row = transcript_event_row(&medium_event, false);
        assert_eq!(payload_of_row(&row)["text"], medium);

        let long = "c".repeat(EVENT_TEXT_MAX_CHARS + 5);
        let long_event = event(SessionTranscriptEventPayload::ConversationMessage {
            message: ConversationMessage::assistant(long),
        });
        let row = transcript_event_row(&long_event, false);
        assert!(
            payload_of_row(&row)["text"]
                .as_str()
                .unwrap()
                .ends_with("... [truncated, 5 chars omitted]")
        );
    }

    #[tokio::test]
    async fn session_read_marks_past_end_empty_reads_with_last_seq_and_event_count() {
        let temp = tempfile::tempdir().unwrap();
        let runtime =
            std::sync::Arc::new(FileSessionRuntime::new(FileSessionStores::new(temp.path())));
        let session_id = uuid::Uuid::new_v4();
        let grant = runtime
            .acquire_session_lease(SessionLeaseRequest {
                session_id,
                worker_id: "test".to_string(),
                owner_kind: SessionOwnerKind::Chat,
                ttl: std::time::Duration::from_secs(30),
            })
            .await
            .unwrap();
        runtime
            .record_batch(
                &grant,
                vec![
                    SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                        session_id,
                        kind: SessionKind::Chat,
                        status: SessionStatus::Completed,
                        agent: None,
                        project: None,
                        task_id: None,
                        routine: None,
                        execution_run_id: None,
                        parent_session_id: None,
                        lease: None,
                        memory_namespace: None,
                        refs: Default::default(),
                        metadata: serde_json::Value::Null,
                    }),
                    SessionRuntimeEvent::Transcript(nenjo_sessions::SessionTranscriptRecord {
                        session_id,
                        turn_id: None,
                        payload: SessionTranscriptEventPayload::ConversationMessage {
                            message: ConversationMessage::assistant("hello"),
                        },
                    }),
                ],
            )
            .await
            .unwrap();
        runtime.release_session_lease(grant).await.unwrap();

        let tool = SessionReadTool { backend: runtime };
        let past_end = tool
            .execute(serde_json::json!({ "session_id": session_id, "after_seq": 99 }))
            .await
            .unwrap();
        let past_end_text = past_end.output.text_content();
        let past_end: serde_json::Value = serde_json::from_str(&past_end_text).unwrap();
        assert_eq!(past_end["events"], serde_json::json!([]));
        assert_eq!(past_end["next_seq"], serde_json::Value::Null);
        assert_eq!(past_end["event_count"], 2);
        assert_eq!(past_end["last_seq"], 2);
        assert_eq!(past_end["after_seq_beyond_last"], true);

        let in_range = tool
            .execute(serde_json::json!({ "session_id": session_id, "after_seq": 1 }))
            .await
            .unwrap();
        let in_range_text = in_range.output.text_content();
        let in_range: serde_json::Value = serde_json::from_str(&in_range_text).unwrap();
        assert_eq!(in_range["events"].as_array().unwrap().len(), 1);
        assert_eq!(in_range["next_seq"], 2);
        assert_eq!(in_range["after_seq_beyond_last"], false);
    }

    #[tokio::test]
    async fn session_read_full_recovers_long_final_output_persisted_from_turn_event() {
        let temp = tempfile::tempdir().unwrap();
        let runtime =
            std::sync::Arc::new(FileSessionRuntime::new(FileSessionStores::new(temp.path())));
        let session_id = uuid::Uuid::new_v4();
        let grant = runtime
            .acquire_session_lease(SessionLeaseRequest {
                session_id,
                worker_id: "test".to_string(),
                owner_kind: SessionOwnerKind::Chat,
                ttl: std::time::Duration::from_secs(30),
            })
            .await
            .unwrap();

        let long_output = "x".repeat(EVENT_TEXT_MAX_CHARS + 750);
        let context = TurnEventContext::new(session_id);
        let event = nenjo::TurnEvent::<String>::Done {
            output: nenjo::TurnOutput {
                task_id: None,
                text: long_output.clone(),
                input_tokens: 0,
                output_tokens: 0,
                tool_calls: 0,
                messages: Vec::new(),
            },
        };
        let mut events = vec![SessionRuntimeEvent::SessionUpsert(SessionUpsert {
            session_id,
            kind: SessionKind::Chat,
            status: SessionStatus::Completed,
            agent: None,
            project: None,
            task_id: None,
            routine: None,
            execution_run_id: None,
            parent_session_id: None,
            lease: None,
            memory_namespace: None,
            refs: Default::default(),
            metadata: serde_json::Value::Null,
        })];
        events.extend(session_runtime_events_from_turn_event(&context, &event));
        runtime.record_batch(&grant, events).await.unwrap();
        runtime.release_session_lease(grant).await.unwrap();

        let tool = SessionReadTool { backend: runtime };
        let bounded_result = tool
            .execute(serde_json::json!({ "session_id": session_id }))
            .await
            .unwrap();
        let bounded: serde_json::Value =
            serde_json::from_str(&bounded_result.output.text_content()).unwrap();
        let bounded_row = bounded["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["payload"]["type"] == "turn_completed")
            .expect("turn_completed row");
        let bounded_text = bounded_row["payload"]["final_output"].as_str().unwrap();
        assert!(
            bounded_text.ends_with("... [truncated, 750 chars omitted]"),
            "bounded read: {bounded_text}"
        );

        let full_result = tool
            .execute(serde_json::json!({ "session_id": session_id, "full": true }))
            .await
            .unwrap();
        let full: serde_json::Value =
            serde_json::from_str(&full_result.output.text_content()).unwrap();
        let full_row = full["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["payload"]["type"] == "turn_completed")
            .expect("turn_completed row");
        assert_eq!(
            full_row["payload"]["final_output"].as_str().unwrap(),
            long_output
        );
    }
}
