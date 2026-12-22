//! Read file contents with path sandboxing and symlink-escape protection.

use crate::tools::security::SecurityPolicy;
use crate::tools::{Tool, ToolCategory, ToolResult};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;

const MAX_FILE_SIZE_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_LINE_COUNT: usize = 500;
const MAX_LINE_COUNT: usize = 2_000;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Read file contents with path sandboxing
pub struct FileReadTool {
    security: Arc<SecurityPolicy>,
}

impl FileReadTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self { security }
    }
}

#[async_trait]
impl Tool for FileReadTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::Read
    }

    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "Read a bounded range of lines from a file in the scoped workspace. Reads start at line 1 and return at most 500 lines by default; use start_line and line_count to continue through large files. Returns a JSON envelope {content, truncated, next_start_line, total_lines, truncation_reason, notice}: content is always the raw selected text (no truncation notice is spliced into it), and the returned shape is identical whether or not the read was truncated. When truncated, pass start_line=next_start_line to continue."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path to the file within the workspace"
                },
                "start_line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "First line to return, using one-based line numbers",
                    "default": 1
                },
                "line_count": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 2000,
                    "description": "Maximum number of lines to return",
                    "default": 500
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'path' parameter"))?;
        let start_line = parse_positive_usize(&args, "start_line", 1)?;
        let line_count =
            parse_positive_usize(&args, "line_count", DEFAULT_LINE_COUNT)?.min(MAX_LINE_COUNT);

        if self.security.is_rate_limited() {
            return Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some("Rate limit exceeded: too many actions in the last hour".into()),
            });
        }

        // Security check: validate path is within workspace
        if !self.security.is_path_allowed(path) {
            return Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some(format!("Path not allowed by security policy: {path}")),
            });
        }

        // Record action BEFORE canonicalization so that every non-trivially-rejected
        // request consumes rate limit budget. This prevents attackers from probing
        // path existence (via canonicalize errors) without rate limit cost.
        if !self.security.record_action() {
            return Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some("Rate limit exceeded: action budget exhausted".into()),
            });
        }

        let full_path = self.security.workspace_dir.join(path);

        // Resolve path before reading to block symlink escapes.
        let resolved_path = match tokio::fs::canonicalize(&full_path).await {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new().into(),
                    error: Some(format!("Failed to resolve file path: {e}")),
                });
            }
        };

        if !self.security.is_resolved_path_allowed(&resolved_path) {
            return Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some(format!(
                    "Resolved path escapes workspace: {}",
                    resolved_path.display()
                )),
            });
        }

        // Check file size AFTER canonicalization to prevent TOCTOU symlink bypass
        match tokio::fs::metadata(&resolved_path).await {
            Ok(meta) => {
                if meta.len() > MAX_FILE_SIZE_BYTES {
                    return Ok(ToolResult {
                        success: false,
                        output: String::new().into(),
                        error: Some(format!(
                            "File too large: {} bytes (limit: {MAX_FILE_SIZE_BYTES} bytes)",
                            meta.len()
                        )),
                    });
                }
            }
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new().into(),
                    error: Some(format!("Failed to read file metadata: {e}")),
                });
            }
        }

        match tokio::fs::read_to_string(&resolved_path).await {
            Ok(contents) => match render_line_range(&contents, start_line, line_count) {
                Ok(rendered) => Ok(ToolResult {
                    success: true,
                    output: serde_json::to_string(&rendered)
                        .expect("read envelope is always serializable")
                        .into(),
                    error: None,
                }),
                Err(error) => Ok(ToolResult {
                    success: false,
                    output: String::new().into(),
                    error: Some(error),
                }),
            },
            Err(e) => Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some(format!("Failed to read file: {e}")),
            }),
        }
    }
}

fn parse_positive_usize(
    args: &serde_json::Value,
    field: &str,
    default: usize,
) -> anyhow::Result<usize> {
    let Some(value) = args.get(field) else {
        return Ok(default);
    };
    let value = value
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("'{field}' must be a positive integer"))?;
    let value = usize::try_from(value)
        .map_err(|_| anyhow::anyhow!("'{field}' is too large for this platform"))?;
    if value == 0 {
        anyhow::bail!("'{field}' must be a positive integer");
    }
    Ok(value)
}

/// Typed result of one bounded line read.
///
/// `content` never contains a truncation marker, so JSON/CSV payloads stay
/// intact and the returned type is stable regardless of whether truncation
/// occurred. Callers continue with `next_start_line`.
#[derive(Debug, Clone, serde::Serialize)]
struct ReadRangeEnvelope {
    content: String,
    truncated: bool,
    next_start_line: Option<usize>,
    total_lines: usize,
    truncation_reason: Option<&'static str>,
    notice: Option<String>,
}

fn render_line_range(
    contents: &str,
    start_line: usize,
    line_count: usize,
) -> Result<ReadRangeEnvelope, String> {
    let total_lines = contents.lines().count();
    if !contents.is_empty() && start_line > total_lines {
        return Err(format!(
            "start_line {start_line} is past the end of the file ({total_lines} lines)"
        ));
    }

    let mut content: String = contents
        .split_inclusive('\n')
        .skip(start_line - 1)
        .take(line_count)
        .collect();
    let last_selected_line = start_line
        .saturating_add(line_count)
        .saturating_sub(1)
        .min(total_lines);
    let has_more_lines = last_selected_line < total_lines;
    let mut next_start_line = has_more_lines.then(|| last_selected_line + 1);
    let mut truncation_reason = has_more_lines.then_some("line_count");
    let mut notice = None;

    if content.len() > MAX_OUTPUT_BYTES {
        content.truncate(content.floor_char_boundary(MAX_OUTPUT_BYTES));
        // Drop a partially captured trailing line so the payload ends on a line
        // boundary and the continuation cursor is exact.
        if !content.ends_with('\n')
            && let Some(last_newline) = content.rfind('\n')
        {
            content.truncate(last_newline + 1);
        }
        let kept_lines = content.matches('\n').count();
        truncation_reason = Some("max_output_bytes");
        if kept_lines == 0 {
            // The first selected line alone exceeds the byte budget. Drop the
            // partial line and advance past it so callers can still reach the
            // remaining lines.
            content.clear();
            next_start_line = (start_line < total_lines).then(|| start_line + 1);
            notice = Some(format!(
                "line {start_line} exceeds the {MAX_OUTPUT_BYTES}-byte output limit and was omitted; use search or request a later start_line"
            ));
        } else {
            next_start_line = Some(start_line + kept_lines);
            notice = Some(format!(
                "output truncated at {MAX_OUTPUT_BYTES} bytes; request a narrower line range or use search"
            ));
        }
    } else if has_more_lines {
        notice = Some(format!(
            "output bounded; file has {total_lines} lines. Continue with start_line={}",
            last_selected_line + 1
        ));
    }

    Ok(ReadRangeEnvelope {
        content,
        truncated: truncation_reason.is_some(),
        next_start_line,
        total_lines,
        truncation_reason,
        notice,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::security::{AutonomyLevel, SecurityPolicy};

    fn test_security(workspace: std::path::PathBuf) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        })
    }

    fn test_security_with(
        workspace: std::path::PathBuf,
        autonomy: AutonomyLevel,
        max_actions_per_hour: u32,
    ) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy,
            workspace_dir: workspace,
            max_actions_per_hour,
            ..SecurityPolicy::default()
        })
    }

    fn temp_workspace() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn file_read_name() {
        let tool = FileReadTool::new(test_security(std::env::temp_dir()));
        assert_eq!(tool.name(), "read");
    }

    #[test]
    fn file_read_schema_has_path() {
        let tool = FileReadTool::new(test_security(std::env::temp_dir()));
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["path"].is_object());
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("path"))
        );
        assert_eq!(schema["properties"]["start_line"]["minimum"], 1);
        assert_eq!(schema["properties"]["line_count"]["maximum"], 2000);
    }

    fn read_envelope(result: &crate::tools::ToolResult) -> serde_json::Value {
        serde_json::from_str(&result.output.text_content()).expect("read returns JSON envelope")
    }

    #[tokio::test]
    async fn file_read_existing_file() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();
        tokio::fs::write(dir.join("test.txt"), "hello world")
            .await
            .unwrap();

        let tool = FileReadTool::new(test_security(dir.clone()));
        let result = tool.execute(json!({"path": "test.txt"})).await.unwrap();
        assert!(result.success);
        let envelope = read_envelope(&result);
        assert_eq!(envelope["content"], "hello world");
        assert_eq!(envelope["truncated"], false);
        assert_eq!(envelope["next_start_line"], serde_json::Value::Null);
        assert_eq!(envelope["total_lines"], 1);
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn file_read_returns_requested_line_range() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();
        tokio::fs::write(dir.join("test.txt"), "one\ntwo\nthree\nfour\n")
            .await
            .unwrap();

        let tool = FileReadTool::new(test_security(dir));
        let result = tool
            .execute(json!({
                "path": "test.txt",
                "start_line": 2,
                "line_count": 2
            }))
            .await
            .unwrap();

        assert!(result.success);
        let envelope = read_envelope(&result);
        assert_eq!(envelope["content"], "two\nthree\n");
        assert_eq!(envelope["truncated"], true);
        assert_eq!(envelope["next_start_line"], 4);
        assert_eq!(envelope["total_lines"], 4);
        assert_eq!(envelope["truncation_reason"], "line_count");
        assert!(
            envelope["notice"]
                .as_str()
                .unwrap()
                .contains("Continue with start_line=4")
        );
    }

    #[tokio::test]
    async fn file_read_rejects_start_line_past_end() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();
        tokio::fs::write(dir.join("test.txt"), "one\ntwo\n")
            .await
            .unwrap();

        let tool = FileReadTool::new(test_security(dir));
        let result = tool
            .execute(json!({"path": "test.txt", "start_line": 3}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap().contains("past the end"));
    }

    #[test]
    fn byte_bounded_read_omits_overlong_line_and_does_not_offer_a_repeating_cursor() {
        let contents = "x".repeat(MAX_OUTPUT_BYTES + 1);
        let output = render_line_range(&contents, 1, 1).unwrap();

        assert!(output.content.is_empty());
        assert_eq!(output.truncation_reason, Some("max_output_bytes"));
        assert!(output.truncated);
        assert_eq!(output.next_start_line, None);
        assert!(
            output
                .notice
                .as_deref()
                .unwrap()
                .contains("exceeds the 262144-byte output limit")
        );
        assert!(output.notice.as_deref().unwrap().contains("use search"));
    }

    #[test]
    fn byte_bounded_read_advances_past_omitted_overlong_line() {
        let contents = format!("{}\nnext\n", "x".repeat(MAX_OUTPUT_BYTES + 1));
        let output = render_line_range(&contents, 1, 2).unwrap();

        assert!(output.content.is_empty());
        assert_eq!(output.truncation_reason, Some("max_output_bytes"));
        assert_eq!(output.next_start_line, Some(2));
        assert!(output.notice.as_deref().unwrap().contains("line 1 exceeds"));

        let next = render_line_range(&contents, 2, 2).unwrap();
        assert_eq!(next.content, "next\n");
        assert!(!next.truncated);
        assert_eq!(next.next_start_line, None);
    }

    #[tokio::test]
    async fn file_read_nonexistent_file() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();

        let tool = FileReadTool::new(test_security(dir.clone()));
        let result = tool.execute(json!({"path": "nope.txt"})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Failed to resolve"));
    }

    #[tokio::test]
    async fn file_read_blocks_path_traversal() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();

        let tool = FileReadTool::new(test_security(dir.clone()));
        let result = tool
            .execute(json!({"path": "../../../etc/passwd"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("not allowed"));
    }

    #[tokio::test]
    async fn file_read_blocks_absolute_path() {
        let tool = FileReadTool::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({"path": "/etc/passwd"})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("not allowed"));
    }

    #[tokio::test]
    async fn file_read_blocks_when_rate_limited() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();
        tokio::fs::write(dir.join("test.txt"), "hello world")
            .await
            .unwrap();

        let tool = FileReadTool::new(test_security_with(
            dir.clone(),
            AutonomyLevel::Supervised,
            0,
        ));
        let result = tool.execute(json!({"path": "test.txt"})).await.unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Rate limit exceeded")
        );
    }

    #[tokio::test]
    async fn file_read_allows_readonly_mode() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();
        tokio::fs::write(dir.join("test.txt"), "readonly ok")
            .await
            .unwrap();

        let tool = FileReadTool::new(test_security_with(dir.clone(), AutonomyLevel::ReadOnly, 20));
        let result = tool.execute(json!({"path": "test.txt"})).await.unwrap();

        assert!(result.success);
        assert_eq!(read_envelope(&result)["content"], "readonly ok");
    }

    #[tokio::test]
    async fn file_read_missing_path_param() {
        let tool = FileReadTool::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn file_read_empty_file() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();
        tokio::fs::write(dir.join("empty.txt"), "").await.unwrap();

        let tool = FileReadTool::new(test_security(dir.clone()));
        let result = tool.execute(json!({"path": "empty.txt"})).await.unwrap();
        assert!(result.success);
        let envelope = read_envelope(&result);
        assert_eq!(envelope["content"], "");
        assert_eq!(envelope["truncated"], false);
        assert_eq!(envelope["total_lines"], 0);
    }

    #[tokio::test]
    async fn file_read_nested_path() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();
        tokio::fs::create_dir_all(dir.join("sub/dir"))
            .await
            .unwrap();
        tokio::fs::write(dir.join("sub/dir/deep.txt"), "deep content")
            .await
            .unwrap();

        let tool = FileReadTool::new(test_security(dir.clone()));
        let result = tool
            .execute(json!({"path": "sub/dir/deep.txt"}))
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(read_envelope(&result)["content"], "deep content");
    }

    #[tokio::test]
    async fn bounded_and_full_json_reads_return_the_same_parseable_shape() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();
        let json_body = serde_json::json!({
            "rows": (0..200).map(|i| serde_json::json!({ "id": i, "value": "x" })).collect::<Vec<_>>()
        });
        let serialized = serde_json::to_string_pretty(&json_body).unwrap();
        tokio::fs::write(dir.join("payload.json"), &serialized)
            .await
            .unwrap();

        let tool = FileReadTool::new(test_security(dir));
        // Default 500-line read is truncated; 2000-line read returns the whole file.
        let bounded = tool.execute(json!({"path": "payload.json"})).await.unwrap();
        let full = tool
            .execute(json!({"path": "payload.json", "line_count": 2000}))
            .await
            .unwrap();

        assert!(bounded.success && full.success);
        let bounded_env = read_envelope(&bounded);
        let full_env = read_envelope(&full);
        assert_eq!(bounded_env["truncated"], true);
        assert_eq!(full_env["truncated"], false);

        // Same typed envelope for both; the payload stays pure JSON so callers
        // can parse `content` without probing the returned type.
        for env in [&bounded_env, &full_env] {
            assert!(env["content"].is_string());
            assert!(env["truncated"].is_boolean());
            assert!(env.get("next_start_line").is_some());
        }
        assert!(
            serde_json::from_str::<serde_json::Value>(bounded_env["content"].as_str().unwrap())
                .is_err()
        );
        assert!(
            serde_json::from_str::<serde_json::Value>(full_env["content"].as_str().unwrap())
                .is_ok()
        );
        // The bounded content must not have the notice spliced into the payload.
        assert!(
            !bounded_env["content"]
                .as_str()
                .unwrap()
                .contains("output bounded")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_read_blocks_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temp = temp_workspace();
        let root = temp.path().to_path_buf();
        let workspace = root.join("workspace");
        let outside = root.join("outside");

        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&outside).await.unwrap();

        tokio::fs::write(outside.join("secret.txt"), "outside workspace")
            .await
            .unwrap();

        symlink(outside.join("secret.txt"), workspace.join("escape.txt")).unwrap();

        let tool = FileReadTool::new(test_security(workspace.clone()));
        let result = tool.execute(json!({"path": "escape.txt"})).await.unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("escapes workspace")
        );
    }

    #[tokio::test]
    async fn file_read_nonexistent_consumes_rate_limit_budget() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();

        // Allow only 2 actions total
        let tool = FileReadTool::new(test_security_with(
            dir.clone(),
            AutonomyLevel::Supervised,
            2,
        ));

        // Both reads fail (file doesn't exist) but should consume budget
        let r1 = tool.execute(json!({"path": "nope1.txt"})).await.unwrap();
        assert!(!r1.success);
        assert!(r1.error.as_ref().unwrap().contains("Failed to resolve"));

        let r2 = tool.execute(json!({"path": "nope2.txt"})).await.unwrap();
        assert!(!r2.success);
        assert!(r2.error.as_ref().unwrap().contains("Failed to resolve"));

        // Third attempt should be rate limited even though file doesn't exist
        let r3 = tool.execute(json!({"path": "nope3.txt"})).await.unwrap();
        assert!(!r3.success);
        assert!(
            r3.error.as_ref().unwrap().contains("Rate limit"),
            "Expected rate limit error, got: {:?}",
            r3.error
        );
    }

    #[tokio::test]
    async fn file_read_rejects_oversized_file() {
        let temp = temp_workspace();
        let dir = temp.path().to_path_buf();

        // Create a file just over 10 MB
        let big = vec![b'x'; 10 * 1024 * 1024 + 1];
        tokio::fs::write(dir.join("huge.bin"), &big).await.unwrap();

        let tool = FileReadTool::new(test_security(dir.clone()));
        let result = tool.execute(json!({"path": "huge.bin"})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("File too large"));
    }
}
