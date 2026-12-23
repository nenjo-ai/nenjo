//! Internal glob file-discovery engine used by [`super::SearchTool`].

use crate::tools::ToolResult;
use crate::tools::security::SecurityPolicy;
use std::sync::Arc;

const MAX_RESULTS: usize = 1000;

/// Search for files by glob pattern within the workspace.
pub(super) struct FileSearchEngine {
    security: Arc<SecurityPolicy>,
}

impl FileSearchEngine {
    pub(super) fn new(security: Arc<SecurityPolicy>) -> Self {
        Self { security }
    }

    pub(super) async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'pattern' parameter"))?;

        // Rate limit check (fast path)
        if self.security.is_rate_limited() {
            return Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some("Rate limit exceeded: too many actions in the last hour".into()),
            });
        }

        // Security: reject absolute paths
        if pattern.starts_with('/') || pattern.starts_with('\\') {
            return Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some("Absolute paths are not allowed. Use a relative glob pattern.".into()),
            });
        }

        // Security: reject path traversal
        if pattern.contains("../") || pattern.contains("..\\") || pattern == ".." {
            return Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some("Path traversal ('..') is not allowed in glob patterns.".into()),
            });
        }

        // Record action to consume rate limit budget
        if !self.security.record_action() {
            return Ok(ToolResult {
                success: false,
                output: String::new().into(),
                error: Some("Rate limit exceeded: action budget exhausted".into()),
            });
        }

        // Build full pattern anchored to workspace.
        //
        // `glob` treats a trailing `**` as matching directories only, so a
        // directory-prefix pattern such as `strategy/**` would never return
        // files. Normalize recursive patterns to match files beneath the
        // prefix as well.
        let workspace = &self.security.workspace_dir;
        let normalized_pattern = normalize_glob_pattern(pattern);
        let full_pattern = workspace
            .join(&normalized_pattern)
            .to_string_lossy()
            .to_string();

        let entries = match glob::glob(&full_pattern) {
            Ok(paths) => paths,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new().into(),
                    error: Some(format!("Invalid glob pattern: {e}")),
                });
            }
        };

        let workspace_canon = match std::fs::canonicalize(workspace) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new().into(),
                    error: Some(format!("Cannot resolve workspace directory: {e}")),
                });
            }
        };

        let mut results = Vec::new();
        let mut truncated = false;

        for entry in entries {
            let path = match entry {
                Ok(p) => p,
                Err(_) => continue, // skip unreadable entries
            };

            // Canonicalize to resolve symlinks, then verify still inside workspace
            let resolved = match std::fs::canonicalize(&path) {
                Ok(p) => p,
                Err(_) => continue, // skip broken symlinks / unresolvable paths
            };

            if !self.security.is_resolved_path_allowed(&resolved) {
                continue; // silently filter symlink escapes
            }

            // Only include files, not directories
            if resolved.is_dir() {
                continue;
            }

            // Convert to workspace-relative path
            if let Ok(rel) = resolved.strip_prefix(&workspace_canon) {
                results.push(rel.to_string_lossy().to_string());
            }

            if results.len() >= MAX_RESULTS {
                truncated = true;
                break;
            }
        }

        results.sort();

        let output = if results.is_empty() {
            let mut message = format!("No files matching pattern '{pattern}' found in workspace.");
            if let Some(hint) = empty_result_hint(&self.security, pattern) {
                message.push(' ');
                message.push_str(&hint);
            }
            message
        } else {
            use std::fmt::Write;
            let mut buf = results.join("\n");
            if truncated {
                let _ = write!(
                    buf,
                    "\n\n[Results truncated: showing first {MAX_RESULTS} of more matches]"
                );
            }
            let _ = write!(buf, "\n\nTotal: {} files", results.len());
            buf
        };

        Ok(ToolResult {
            success: true,
            output: output.into(),
            error: None,
        })
    }
}

/// Normalize a glob pattern so recursive directory prefixes match files.
///
/// The `glob` crate yields only directories for a trailing `**` component
/// (`strategy/**`), while `strategy/**/*` yields files recursively. A bare
/// `**` has the same issue.
fn normalize_glob_pattern(pattern: &str) -> String {
    let trimmed = pattern.trim();
    if trimmed == "**" {
        return "**/*".to_string();
    }
    if trimmed.ends_with("/**") {
        return format!("{trimmed}/*");
    }
    trimmed.to_string()
}

/// When a file search returns nothing, point out an existing literal directory
/// prefix so the model can distinguish "no matches" from a glob that needs
/// recursive matching.
fn empty_result_hint(security: &SecurityPolicy, pattern: &str) -> Option<String> {
    let trimmed = pattern.trim();
    let literal_prefix = trimmed
        .split(['*', '?', '[', '{'])
        .next()
        .unwrap_or("")
        .trim_end_matches(['/', '\\']);
    if literal_prefix.is_empty() {
        return None;
    }
    let resolved = std::fs::canonicalize(security.workspace_dir.join(literal_prefix)).ok()?;
    if !resolved.is_dir() || !security.is_resolved_path_allowed(&resolved) {
        return None;
    }
    Some(format!(
        "Directory '{literal_prefix}' exists; if you meant to list files recursively, use '{literal_prefix}/**/*'."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::security::{AutonomyLevel, SecurityPolicy};
    use serde_json::json;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn test_security(workspace: PathBuf) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        })
    }

    fn test_security_with(
        workspace: PathBuf,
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

    #[tokio::test]
    async fn file_engine_single_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "content").unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "hello.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("hello.txt"));
    }

    #[tokio::test]
    async fn file_engine_multiple_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        std::fs::write(dir.path().join("b.txt"), "").unwrap();
        std::fs::write(dir.path().join("c.rs"), "").unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("a.txt"));
        assert!(result.output.contains("b.txt"));
        assert!(!result.output.contains("c.rs"));
    }

    #[tokio::test]
    async fn file_engine_recursive() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        std::fs::write(dir.path().join("root.txt"), "").unwrap();
        std::fs::write(dir.path().join("sub/mid.txt"), "").unwrap();
        std::fs::write(dir.path().join("sub/deep/leaf.txt"), "").unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "**/*.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("root.txt"));
        assert!(result.output.contains("mid.txt"));
        assert!(result.output.contains("leaf.txt"));
    }

    #[tokio::test]
    async fn file_engine_directory_prefix_matches_recursive_files() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("strategy/sub")).unwrap();
        std::fs::write(dir.path().join("strategy/a.txt"), "").unwrap();
        std::fs::write(dir.path().join("strategy/sub/b.rs"), "").unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "strategy/**"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("strategy/a.txt"));
        assert!(result.output.contains("strategy/sub/b.rs"));
    }

    #[tokio::test]
    async fn file_engine_bare_recursive_matches_files() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("root.txt"), "").unwrap();
        std::fs::write(dir.path().join("sub/nested.txt"), "").unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "**"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("root.txt"));
        assert!(result.output.contains("sub/nested.txt"));
    }

    #[tokio::test]
    async fn file_engine_empty_result_hints_existing_directory_prefix() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("strategy")).unwrap();
        std::fs::write(dir.path().join("strategy/a.txt"), "").unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "strategy"})).await.unwrap();

        assert!(result.success);
        let output = result.output.text_content();
        assert!(output.contains("No files matching pattern"));
        assert!(output.contains("Directory 'strategy' exists"));
        assert!(output.contains("strategy/**/*"));
    }

    #[tokio::test]
    async fn file_engine_no_matches() {
        let dir = TempDir::new().unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "*.nonexistent"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("No files matching pattern"));
    }

    #[tokio::test]
    async fn file_engine_missing_param() {
        let tool = FileSearchEngine::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn file_engine_rejects_absolute_path() {
        let tool = FileSearchEngine::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({"pattern": "/etc/**/*"})).await.unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Absolute paths"));
    }

    #[tokio::test]
    async fn file_engine_rejects_path_traversal() {
        let tool = FileSearchEngine::new(test_security(std::env::temp_dir()));
        let result = tool
            .execute(json!({"pattern": "../../../etc/passwd"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Path traversal"));
    }

    #[tokio::test]
    async fn file_engine_rejects_dotdot_only() {
        let tool = FileSearchEngine::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({"pattern": ".."})).await.unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Path traversal"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_engine_empty_hint_ignores_symlink_escape_directory() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(outside.join("nested")).unwrap();
        symlink(&outside, workspace.join("escape")).unwrap();

        let tool = FileSearchEngine::new(test_security(workspace));
        let result = tool.execute(json!({"pattern": "escape"})).await.unwrap();

        assert!(result.success);
        let output = result.output.text_content();
        assert!(output.contains("No files matching pattern"));
        assert!(!output.contains("Directory 'escape' exists"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_engine_filters_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside");

        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "leaked").unwrap();

        // Symlink inside workspace pointing outside
        symlink(outside.join("secret.txt"), workspace.join("escape.txt")).unwrap();
        // Also add a legitimate file
        std::fs::write(workspace.join("legit.txt"), "ok").unwrap();

        let tool = FileSearchEngine::new(test_security(workspace.clone()));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("legit.txt"));
        assert!(!result.output.contains("escape.txt"));
        assert!(!result.output.contains("secret.txt"));
    }

    #[tokio::test]
    async fn file_engine_readonly_mode() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("file.txt"), "").unwrap();

        let tool = FileSearchEngine::new(test_security_with(
            dir.path().to_path_buf(),
            AutonomyLevel::ReadOnly,
            20,
        ));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("file.txt"));
    }

    #[tokio::test]
    async fn file_engine_rate_limited() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("file.txt"), "").unwrap();

        let tool = FileSearchEngine::new(test_security_with(
            dir.path().to_path_buf(),
            AutonomyLevel::Supervised,
            0,
        ));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Rate limit"));
    }

    #[tokio::test]
    async fn file_engine_results_sorted() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("c.txt"), "").unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        std::fs::write(dir.path().join("b.txt"), "").unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "*.txt"})).await.unwrap();

        assert!(result.success);
        let text = result.output.text_content();
        let lines: Vec<&str> = text.lines().collect();
        // First 3 lines should be the sorted file names
        assert!(lines.len() >= 3);
        assert_eq!(lines[0], "a.txt");
        assert_eq!(lines[1], "b.txt");
        assert_eq!(lines[2], "c.txt");
    }

    #[tokio::test]
    async fn file_engine_excludes_directories() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        std::fs::write(dir.path().join("file.txt"), "").unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "*"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("file.txt"));
        assert!(!result.output.contains("subdir"));
    }

    #[tokio::test]
    async fn file_engine_invalid_pattern() {
        let dir = TempDir::new().unwrap();

        let tool = FileSearchEngine::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "[invalid"})).await.unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_ref()
                .unwrap()
                .contains("Invalid glob pattern")
        );
    }
}
