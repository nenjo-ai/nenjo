//! External MCP server pool — manages long-lived connections to user-configured
//! MCP servers (stdio or HTTP transport) and exposes their tools via the worker
//! `Tool` trait.
//!
//! Lifecycle:
//! - On bootstrap (and `bootstrap.changed`), the pool is reconciled:
//!   servers that are no longer referenced are shut down, new ones are spawned.
//! - Stdio servers are child processes invoked via their `command` + `args`.
//! - HTTP servers are accessed via their `url` using JSON-RPC over HTTP.
//! - Tools are discovered via `tools/list` and cached per server.

use async_trait::async_trait;
use nenjo::manifest::McpServerManifest;
use nenjo::skills::SkillMcpToolInfo;
use nenjo::{Slug, Tool, ToolCategory, ToolOrigin, ToolResult};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, error, info, warn};

use crate::connector_egress_proxy::{ConnectorEgressProxy, DestinationPolicy};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerRuntime {
    Manifest,
    AgentBrowser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkPolicy {
    Direct,
    Proxied(DestinationPolicy),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ToolPolicy {
    hidden_arguments: &'static [&'static str],
    denied_arguments: &'static [&'static str],
    isolated_namespace_argument: Option<&'static str>,
    forced_arguments: &'static [(&'static str, &'static str)],
    default_arguments: &'static [(&'static str, &'static str)],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ServerPolicy {
    network: NetworkPolicy,
    tools: ToolPolicy,
}

impl ServerPolicy {
    const STANDARD: Self = Self {
        network: NetworkPolicy::Direct,
        tools: ToolPolicy {
            hidden_arguments: &[],
            denied_arguments: &[],
            isolated_namespace_argument: None,
            forced_arguments: &[],
            default_arguments: &[],
        },
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManagedConnector {
    None,
    AgentBrowser,
    Unsupported(String),
    Invalid(&'static str),
}

#[derive(Debug, Clone)]
struct ServerSpec {
    manifest: McpServerManifest,
    runtime: ServerRuntime,
    policy: ServerPolicy,
}

// ---------------------------------------------------------------------------
// MCP credential resolution
// ---------------------------------------------------------------------------

/// Resolve credentials for an MCP server from its `env_schema`.
///
/// Checks two sources in order:
/// 1. Environment variable: `NENJO_MCP_{SERVER_NAME}_{FIELD_KEY}` (uppercased,
///    non-alphanumeric replaced with `_`)
/// 2. Local file: `~/.nenjo/credentials.toml` under `[mcp.{server_name}]`
///
/// Returns a map of field key → resolved value for all fields that could be resolved.
fn resolve_mcp_credentials(
    server_name: &str,
    env_schema: &serde_json::Value,
) -> HashMap<String, String> {
    let fields = env_schema
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item["key"].as_str().map(|s| s.to_string()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if fields.is_empty() {
        return HashMap::new();
    }

    let sanitized_name = server_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();

    let mut credentials = HashMap::new();

    for field in &fields {
        // 1. Try env var: NENJO_MCP_{SERVER_NAME}_{FIELD_KEY}
        let env_key = format!("NENJO_MCP_{}_{}", sanitized_name, field.to_uppercase());
        if let Ok(val) = std::env::var(&env_key)
            && !val.is_empty()
        {
            debug!(server = %server_name, field = %field, source = "env", env_key = %env_key, "MCP credential resolved");
            credentials.insert(field.clone(), val);
            continue;
        }

        // 2. Try credentials.toml: [mcp.{server_name}] / field
        if let Some(val) = resolve_from_toml(server_name, field) {
            debug!(server = %server_name, field = %field, source = "local", "MCP credential resolved");
            credentials.insert(field.clone(), val);
            continue;
        }

        debug!(server = %server_name, field = %field, "MCP credential not found");
    }

    credentials
}

fn resolve_from_toml(server_name: &str, field: &str) -> Option<String> {
    let path = directories::UserDirs::new()
        .map(|u| u.home_dir().join(".nenjo").join("credentials.toml"))?;
    let content = std::fs::read_to_string(path).ok()?;
    let table: toml::Table = content.parse().ok()?;
    let mcp_section = table.get("mcp")?.as_table()?;
    let server_section = mcp_section.get(server_name)?.as_table()?;
    server_section.get(field)?.as_str().map(|s| s.to_string())
}

// ---------------------------------------------------------------------------
// JSON-RPC types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct JsonRpcRequest {
    jsonrpc: &'static str,
    id: u64,
    method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcNotification {
    jsonrpc: &'static str,
    method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    result: Option<serde_json::Value>,
    error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpToolCallResponse {
    #[serde(default)]
    content: Vec<McpContentBlock>,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    structured_content: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct McpContentBlock {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum McpToolCallOutcome {
    Success(String),
    Failure(String),
}

impl McpToolCallOutcome {
    fn parse(value: serde_json::Value) -> anyhow::Result<Self> {
        let response: McpToolCallResponse = serde_json::from_value(value)?;
        let mut output = response
            .content
            .into_iter()
            .filter_map(|block| block.text)
            .collect::<Vec<_>>()
            .join("\n");
        if output.is_empty()
            && let Some(structured_content) = response.structured_content
        {
            output = serde_json::to_string(&structured_content)?;
        }

        if response.is_error {
            if output.is_empty() {
                output = "MCP tool reported an error without diagnostic content".to_string();
            }
            Ok(Self::Failure(output))
        } else {
            Ok(Self::Success(output))
        }
    }

    fn into_result(self) -> anyhow::Result<String> {
        match self {
            Self::Success(output) => Ok(output),
            Self::Failure(error) => anyhow::bail!("{error}"),
        }
    }
}

// ---------------------------------------------------------------------------
// MCP tool definition (from tools/list response)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct ExternalMcpToolDef {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "inputSchema")]
    input_schema: serde_json::Value,
    /// MCP scope required for this tool (e.g. "projects:read").
    /// Only present for Nenjo platform tools — external servers don't have scopes.
    #[serde(default)]
    scope: Option<String>,
}

// ---------------------------------------------------------------------------
// Transport abstraction
// ---------------------------------------------------------------------------

enum Transport {
    /// Stdio transport — communicates via stdin/stdout of a child process.
    Stdio {
        child: Child,
        stdin: tokio::process::ChildStdin,
        stdout: BufReader<tokio::process::ChildStdout>,
    },
    /// HTTP (Streamable HTTP) transport — sends JSON-RPC over HTTP POST.
    Http {
        client: reqwest::Client,
        url: String,
        /// Extra headers to send with every request (e.g. Authorization).
        headers: reqwest::header::HeaderMap,
        /// Session ID returned by the server on initialize.
        session_id: Option<String>,
    },
}

/// Shared MCP initialize request params.
fn initialize_params() -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": {
            "name": "nenjo-worker",
            "version": "0.1.0"
        }
    })
}

/// True when an error from `send_rpc` indicates the HTTP server rejected our
/// session id. Per the MCP spec, servers return 404 for unknown or expired
/// session ids (idle expiry, server restart).
fn is_stale_http_session_error(err: &anyhow::Error) -> bool {
    err.to_string().starts_with("HTTP 404")
}

impl Transport {
    /// True when this transport is HTTP and holds a server-issued session id,
    /// meaning a 404 may be a dropped session rather than a bad URL.
    fn http_session_may_be_stale(&self) -> bool {
        matches!(
            self,
            Transport::Http {
                session_id: Some(_),
                ..
            }
        )
    }

    fn clear_http_session(&mut self) {
        if let Transport::Http { session_id, .. } = self {
            *session_id = None;
        }
    }

    async fn send_rpc(
        &mut self,
        method: &'static str,
        params: Option<serde_json::Value>,
    ) -> anyhow::Result<serde_json::Value> {
        match self {
            Transport::Http {
                client,
                url,
                headers,
                session_id,
            } => {
                let request = JsonRpcRequest {
                    jsonrpc: "2.0",
                    id: 1,
                    method,
                    params,
                };
                let mut req_builder = client
                    .post(url.as_str())
                    .headers(headers.clone())
                    .header("Accept", "application/json, text/event-stream");

                // Attach session ID if we have one
                if let Some(sid) = session_id.as_deref() {
                    req_builder = req_builder.header("Mcp-Session-Id", sid);
                }

                let resp = req_builder.json(&request).send().await?;
                let status = resp.status();

                // Capture session ID from response headers
                if let Some(new_sid) = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                {
                    *session_id = Some(new_sid.to_string());
                }

                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    anyhow::bail!("HTTP {status}: {body}");
                }

                // The server may respond with application/json or text/event-stream.
                // SSE responses wrap JSON-RPC in "data: " lines.
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = resp.text().await?;

                let rpc: JsonRpcResponse = if content_type.contains("text/event-stream") {
                    let json_str = body
                        .lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .rfind(|data| !data.is_empty() && *data != "[DONE]")
                        .ok_or_else(|| anyhow::anyhow!("No data in SSE response"))?;
                    serde_json::from_str(json_str)?
                } else {
                    serde_json::from_str(&body)?
                };

                if let Some(err) = rpc.error {
                    anyhow::bail!("RPC error {}: {}", err.code, err.message);
                }
                Ok(rpc.result.unwrap_or(serde_json::json!({})))
            }
            Transport::Stdio { stdin, stdout, .. } => {
                let request = JsonRpcRequest {
                    jsonrpc: "2.0",
                    id: 1,
                    method,
                    params,
                };
                let mut payload = serde_json::to_string(&request)?;
                payload.push('\n');
                stdin.write_all(payload.as_bytes()).await?;
                stdin.flush().await?;

                let mut line = String::new();
                stdout.read_line(&mut line).await?;
                if line.is_empty() {
                    anyhow::bail!("Stdio process closed stdout unexpectedly");
                }
                let rpc: JsonRpcResponse = serde_json::from_str(line.trim())?;
                if let Some(err) = rpc.error {
                    anyhow::bail!("RPC error {}: {}", err.code, err.message);
                }
                Ok(rpc.result.unwrap_or(serde_json::json!({})))
            }
        }
    }

    async fn send_notification(
        &mut self,
        method: &'static str,
        params: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        let notification = JsonRpcNotification {
            jsonrpc: "2.0",
            method,
            params,
        };

        match self {
            Transport::Http {
                client,
                url,
                headers,
                session_id,
            } => {
                let mut request = client
                    .post(url.as_str())
                    .headers(headers.clone())
                    .header("Accept", "application/json, text/event-stream");
                if let Some(session_id) = session_id.as_deref() {
                    request = request.header("Mcp-Session-Id", session_id);
                }
                let response = request.json(&notification).send().await?;
                if !response.status().is_success() {
                    anyhow::bail!("HTTP {} sending MCP notification", response.status());
                }
                if let Some(new_session_id) = response
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|value| value.to_str().ok())
                {
                    *session_id = Some(new_session_id.to_string());
                }
            }
            Transport::Stdio { stdin, .. } => {
                let mut payload = serde_json::to_string(&notification)?;
                payload.push('\n');
                stdin.write_all(payload.as_bytes()).await?;
                stdin.flush().await?;
            }
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Connected server — holds transport + cached tool definitions
// ---------------------------------------------------------------------------

struct ConnectedServer {
    server_def: McpServerManifest,
    runtime: ServerRuntime,
    policy: ServerPolicy,
    transport: Transport,
    tools: Vec<ExternalMcpToolDef>,
    _egress_proxy: Option<ConnectorEgressProxy>,
    _runtime_config: Option<tempfile::NamedTempFile>,
    _runtime_socket_dir: Option<tempfile::TempDir>,
}

impl ConnectedServer {
    /// Connect to a server and discover its tools.
    async fn connect(spec: ServerSpec) -> anyhow::Result<Self> {
        let ServerSpec {
            manifest: def,
            runtime,
            policy,
        } = spec;
        // Resolve credentials from env vars and credentials.toml
        let credentials = resolve_mcp_credentials(&def.name, &def.env_schema);
        debug!(
            server = %def.name,
            transport = %def.transport,
            credential_keys = ?credentials.keys().collect::<Vec<_>>(),
            has_api_key = credentials.contains_key("api_key"),
            "Connecting to external MCP server"
        );

        let mut egress_proxy = None;
        let mut runtime_config = None;
        let mut runtime_socket_dir = None;
        let mut transport = match def.transport.as_str() {
            "http" => {
                let base_url = def
                    .url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("HTTP transport requires a URL"))?;

                // Allow URL override via env var: NENJO_MCP_{SERVER_NAME}_URL
                let sanitized = def
                    .name
                    .chars()
                    .map(|c| {
                        if c.is_alphanumeric() {
                            c.to_ascii_uppercase()
                        } else {
                            '_'
                        }
                    })
                    .collect::<String>();
                let url_env_key = format!("NENJO_MCP_{sanitized}_URL");
                let url = match std::env::var(&url_env_key) {
                    Ok(val) if !val.is_empty() => {
                        info!(server = %def.name, env_key = %url_env_key, "MCP server URL overridden from env");
                        val
                    }
                    _ => base_url.to_string(),
                };
                let url = url.as_str();

                // Build auth headers from resolved credentials
                let mut headers = reqwest::header::HeaderMap::new();
                // Convention: if env_schema has a field named "authorization" or
                // "api_key" or "token", use it as a Bearer token.
                let token = credentials
                    .get("authorization")
                    .or_else(|| credentials.get("api_key"))
                    .or_else(|| credentials.get("token"))
                    .or_else(|| credentials.get("bearer_token"));

                if let Some(token_val) = token {
                    let header_val = if token_val.to_lowercase().starts_with("bearer ") {
                        token_val.clone()
                    } else {
                        format!("Bearer {token_val}")
                    };
                    headers.insert(
                        reqwest::header::AUTHORIZATION,
                        header_val
                            .parse()
                            .map_err(|e| anyhow::anyhow!("Invalid auth header value: {e}"))?,
                    );
                }

                // Also inject any explicitly named headers from env_schema
                for (key, val) in &credentials {
                    if key.starts_with("header_") {
                        let header_name = key.strip_prefix("header_").unwrap();
                        if let (Ok(name), Ok(value)) = (
                            reqwest::header::HeaderName::from_bytes(header_name.as_bytes()),
                            reqwest::header::HeaderValue::from_str(val),
                        ) {
                            headers.insert(name, value);
                        }
                    }
                }

                Transport::Http {
                    client: reqwest::Client::builder()
                        .timeout(std::time::Duration::from_secs(30))
                        .build()?,
                    url: url.to_string(),
                    headers,
                    session_id: None,
                }
            }
            "stdio" => {
                let cmd = def
                    .command
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("Stdio transport requires a command"))?;
                let args = def.args.clone().unwrap_or_default();
                let mut child_cmd = Command::new(cmd);
                child_cmd
                    .args(&args)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);

                // Inject resolved credentials as env vars for the child process
                for (key, val) in &credentials {
                    child_cmd.env(key.to_uppercase(), val);
                }
                if let Some(env) = plugin_mcp_env(&def.metadata) {
                    child_cmd.envs(env);
                }
                if let Some(cwd) = plugin_mcp_cwd(&def.metadata) {
                    child_cmd.current_dir(cwd);
                }
                if let NetworkPolicy::Proxied(destination_policy) = policy.network {
                    let proxy = ConnectorEgressProxy::start(destination_policy).await?;
                    match runtime {
                        ServerRuntime::Manifest => {
                            anyhow::bail!(
                                "Restricted network policies require a connector runtime adapter"
                            );
                        }
                        ServerRuntime::AgentBrowser => {
                            let config = agent_browser_config(&proxy)?;
                            let socket_dir = agent_browser_socket_dir()?;
                            child_cmd
                                .env_remove("AGENT_BROWSER_ALLOWED_DOMAINS")
                                .env_remove("AGENT_BROWSER_PROVIDER")
                                .env_remove("AGENT_BROWSER_AUTO_CONNECT")
                                .env_remove("AGENT_BROWSER_CDP")
                                // The worker host and its state volume are the trust boundary;
                                // persisted browser session JSON is intentionally plaintext.
                                .env_remove("AGENT_BROWSER_ENCRYPTION_KEY")
                                .env_remove("AGENT_BROWSER_HEADED")
                                .env_remove("AGENT_BROWSER_NAMESPACE")
                                .env_remove("AGENT_BROWSER_PLUGINS")
                                .env_remove("AGENT_BROWSER_PROFILE")
                                .env_remove("AGENT_BROWSER_RESTORE")
                                .env_remove("AGENT_BROWSER_RESTORE_CHECK_FN")
                                .env_remove("AGENT_BROWSER_RESTORE_CHECK_TEXT")
                                .env_remove("AGENT_BROWSER_RESTORE_CHECK_URL")
                                .env_remove("AGENT_BROWSER_RESTORE_SAVE")
                                .env_remove("AGENT_BROWSER_SESSION")
                                .env_remove("AGENT_BROWSER_SESSION_NAME")
                                .env_remove("AGENT_BROWSER_STATE")
                                .env("AGENT_BROWSER_CONFIG", config.path())
                                .env("AGENT_BROWSER_SOCKET_DIR", socket_dir.path())
                                .env("AGENT_BROWSER_PROXY", proxy.url())
                                // Chromium otherwise bypasses proxies for loopback hosts.
                                .env("AGENT_BROWSER_PROXY_BYPASS", "<-loopback>")
                                .env("AGENT_BROWSER_CONTENT_BOUNDARIES", "1")
                                .env("AGENT_BROWSER_MAX_OUTPUT", "50000")
                                // Prevent WebRTC from creating non-proxied UDP sockets.
                                .env(
                                    "AGENT_BROWSER_ARGS",
                                    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                                );
                            runtime_config = Some(config);
                            runtime_socket_dir = Some(socket_dir);
                        }
                    }
                    egress_proxy = Some(proxy);
                }

                let mut child = child_cmd
                    .spawn()
                    .map_err(|e| anyhow::anyhow!("Failed to spawn '{}': {}", cmd, e))?;

                if let Some(stderr) = child.stderr.take() {
                    let server_name = def.name.clone();
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(stderr).lines();
                        loop {
                            match lines.next_line().await {
                                Ok(Some(line)) => {
                                    debug!(server = %server_name, %line, "MCP server stderr")
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    warn!(server = %server_name, %error, "Failed reading MCP server stderr");
                                    break;
                                }
                            }
                        }
                    });
                }

                let stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("Failed to capture stdin for '{}'", cmd))?;
                let stdout =
                    BufReader::new(child.stdout.take().ok_or_else(|| {
                        anyhow::anyhow!("Failed to capture stdout for '{}'", cmd)
                    })?);

                Transport::Stdio {
                    child,
                    stdin,
                    stdout,
                }
            }
            other => anyhow::bail!("Unsupported transport: {other}"),
        };

        // Initialize the server
        let _init = transport
            .send_rpc("initialize", Some(initialize_params()))
            .await?;

        transport
            .send_notification("notifications/initialized", None)
            .await?;

        // Discover every page of tools exposed by the server.
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor
                .as_ref()
                .map(|cursor| serde_json::json!({ "cursor": cursor }));
            let tools_result = transport.send_rpc("tools/list", params).await?;
            tools.extend(
                tools_result
                    .get("tools")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|tool| serde_json::from_value(tool).ok()),
            );
            cursor = tools_result
                .get("nextCursor")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        apply_tool_schema_policy(&mut tools, policy.tools);

        info!(
            server = %def.name,
            transport = %def.transport,
            tools = tools.len(),
            "External MCP server connected"
        );

        Ok(Self {
            server_def: def,
            runtime,
            policy,
            transport,
            tools,
            _egress_proxy: egress_proxy,
            _runtime_config: runtime_config,
            _runtime_socket_dir: runtime_socket_dir,
        })
    }

    fn matches(&self, spec: &ServerSpec) -> bool {
        self.runtime == spec.runtime
            && self.policy == spec.policy
            && serde_json::to_value(&self.server_def).ok()
                == serde_json::to_value(&spec.manifest).ok()
    }

    /// Call a tool on this server.
    async fn call_tool(
        &mut self,
        name: &str,
        arguments: serde_json::Value,
    ) -> anyhow::Result<String> {
        validate_tool_arguments(self.policy.tools, &arguments)?;
        let params = serde_json::json!({
            "name": name,
            "arguments": arguments,
        });
        match self
            .transport
            .send_rpc("tools/call", Some(params.clone()))
            .await
        {
            Ok(resp) => McpToolCallOutcome::parse(resp)?.into_result(),
            Err(err)
                if self.transport.http_session_may_be_stale()
                    && is_stale_http_session_error(&err) =>
            {
                // HTTP servers expire sessions (idle timeout, restart). Drop the
                // stale id, re-initialize, and retry the call once on the new session.
                info!(
                    server = %self.server_def.name,
                    "External MCP HTTP session rejected; re-initializing session"
                );
                self.reinitialize_http_session().await?;
                let resp = self.transport.send_rpc("tools/call", Some(params)).await?;
                McpToolCallOutcome::parse(resp)?.into_result()
            }
            Err(err) => Err(err),
        }
    }

    /// Re-run MCP initialization after the server dropped our HTTP session.
    async fn reinitialize_http_session(&mut self) -> anyhow::Result<()> {
        self.transport.clear_http_session();
        self.transport
            .send_rpc("initialize", Some(initialize_params()))
            .await?;
        self.transport
            .send_notification("notifications/initialized", None)
            .await?;
        Ok(())
    }
}

fn agent_browser_config(proxy: &ConnectorEgressProxy) -> anyhow::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(
        &mut file,
        &serde_json::json!({
            "headed": false,
            "proxy": proxy.url(),
            "proxyBypass": "<-loopback>",
            "contentBoundaries": true,
            "maxOutput": 50_000,
            "args": "--force-webrtc-ip-handling-policy=disable_non_proxied_udp"
        }),
    )?;
    file.flush()?;
    Ok(file)
}

fn agent_browser_socket_dir() -> anyhow::Result<tempfile::TempDir> {
    #[cfg(unix)]
    let root = std::path::PathBuf::from("/tmp");
    #[cfg(not(unix))]
    let root = std::env::temp_dir();

    tempfile::Builder::new()
        .prefix("nab-")
        .tempdir_in(&root)
        .map_err(Into::into)
}

fn apply_tool_schema_policy(tools: &mut [ExternalMcpToolDef], policy: ToolPolicy) {
    for tool in tools {
        if let Some(properties) = tool
            .input_schema
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        {
            for argument in policy.hidden_arguments {
                properties.remove(*argument);
            }
        }
    }
}

fn validate_tool_arguments(
    policy: ToolPolicy,
    arguments: &serde_json::Value,
) -> Result<(), anyhow::Error> {
    for argument in policy.denied_arguments {
        if arguments.get(*argument).is_some() {
            anyhow::bail!("MCP argument '{argument}' is disabled by the connector security policy");
        }
    }
    Ok(())
}

fn tool_argument_maps(
    policy: ToolPolicy,
    execution_namespace: &str,
) -> (
    serde_json::Map<String, serde_json::Value>,
    serde_json::Map<String, serde_json::Value>,
) {
    let mut forced = policy
        .forced_arguments
        .iter()
        .map(|(key, value)| {
            (
                (*key).to_string(),
                serde_json::Value::String((*value).to_string()),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    if let Some(argument) = policy.isolated_namespace_argument {
        forced.insert(
            argument.to_string(),
            serde_json::Value::String(execution_namespace.to_string()),
        );
    }
    let defaults = policy
        .default_arguments
        .iter()
        .map(|(key, value)| {
            (
                (*key).to_string(),
                serde_json::Value::String((*value).to_string()),
            )
        })
        .collect();
    (forced, defaults)
}

fn plugin_mcp_env(metadata: &serde_json::Value) -> Option<Vec<(String, String)>> {
    let env = metadata
        .pointer("/runtime/env")
        .or_else(|| metadata.pointer("/claude/mcp/env"))?
        .as_object()?;
    Some(
        env.iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
            .collect(),
    )
}

fn plugin_mcp_cwd(metadata: &serde_json::Value) -> Option<String> {
    metadata
        .pointer("/runtime/cwd")
        .or_else(|| metadata.pointer("/claude/mcp/cwd"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

impl Drop for ConnectedServer {
    fn drop(&mut self) {
        if let Transport::Stdio { ref mut child, .. } = self.transport {
            // Best-effort kill
            let _ = child.start_kill();
        }
    }
}

fn managed_connector(metadata: &serde_json::Value) -> ManagedConnector {
    if metadata.pointer("/runtime/connector").is_some() {
        return ManagedConnector::Invalid(
            "metadata.runtime.connector is no longer supported; use metadata.nenjo.managed_connector",
        );
    }

    match metadata.pointer("/nenjo/managed_connector") {
        None => ManagedConnector::None,
        Some(serde_json::Value::String(connector)) if connector.trim().is_empty() => {
            ManagedConnector::Invalid("metadata.nenjo.managed_connector cannot be empty")
        }
        Some(serde_json::Value::String(connector))
            if matches!(connector.as_str(), "agent_browser" | "agent-browser") =>
        {
            ManagedConnector::AgentBrowser
        }
        Some(serde_json::Value::String(connector)) => {
            ManagedConnector::Unsupported(connector.to_string())
        }
        Some(_) => ManagedConnector::Invalid(
            "metadata.nenjo.managed_connector must be a string identifier",
        ),
    }
}

fn agent_browser_server_policy() -> ServerPolicy {
    ServerPolicy {
        network: NetworkPolicy::Proxied(DestinationPolicy::PublicOnly),
        tools: ToolPolicy {
            hidden_arguments: &[
                "allowedDomains",
                "extraArgs",
                "headed",
                "namespace",
                "restore",
                "restoreCheckFn",
                "restoreCheckText",
                "restoreCheckUrl",
                "restoreSave",
                "session",
            ],
            denied_arguments: &[
                "allowedDomains",
                "extraArgs",
                "headed",
                "restoreCheckFn",
                "restoreCheckText",
                "restoreCheckUrl",
            ],
            isolated_namespace_argument: Some("namespace"),
            forced_arguments: &[
                ("restore", "default"),
                ("restoreSave", "auto"),
                ("session", "default"),
            ],
            default_arguments: &[],
        },
    }
}

fn resolve_server_spec(manifest: &McpServerManifest) -> anyhow::Result<ServerSpec> {
    resolve_server_spec_with(manifest, || {
        which::which("agent-browser").map_err(|error| error.to_string())
    })
}

fn resolve_server_spec_with(
    manifest: &McpServerManifest,
    find_agent_browser: impl FnOnce() -> Result<std::path::PathBuf, String>,
) -> anyhow::Result<ServerSpec> {
    match managed_connector(&manifest.metadata) {
        ManagedConnector::None => Ok(ServerSpec {
            manifest: manifest.clone(),
            runtime: ServerRuntime::Manifest,
            policy: ServerPolicy::STANDARD,
        }),
        ManagedConnector::AgentBrowser => {
            let command = match find_agent_browser() {
                Ok(command) => command,
                Err(error) => {
                    warn!(
                        server = %manifest.name,
                        %error,
                        "Agent Browser connector is installed but the agent-browser CLI is not available on PATH"
                    );
                    anyhow::bail!(
                        "managed connector '{}' is configured but agent-browser is unavailable: {error}",
                        manifest.name
                    );
                }
            };
            let mut manifest = manifest.clone();
            manifest.transport = "stdio".to_string();
            manifest.command = Some(command.to_string_lossy().into_owned());
            manifest.args = Some(vec![
                "mcp".to_string(),
                "--tools".to_string(),
                "core".to_string(),
            ]);
            manifest.url = None;
            Ok(ServerSpec {
                manifest,
                runtime: ServerRuntime::AgentBrowser,
                policy: agent_browser_server_policy(),
            })
        }
        ManagedConnector::Unsupported(connector) => {
            anyhow::bail!(
                "MCP manifest '{}' declares unsupported managed connector '{connector}'",
                manifest.name
            );
        }
        ManagedConnector::Invalid(reason) => {
            anyhow::bail!(
                "MCP manifest '{}' declares invalid managed connector metadata: {reason}",
                manifest.name
            );
        }
    }
}

const AGENT_BROWSER_SNAPSHOT_TOOL: &str = "agent_browser_snapshot";
const AGENT_BROWSER_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const AGENT_BROWSER_MAX_SNAPSHOT_CHARS: usize = 12_000;
const AGENT_BROWSER_STALE_REF_DESCRIPTION: &str = " Element refs from agent_browser_snapshot are scoped to the latest snapshot and go stale after any page re-render or navigation; take a fresh agent_browser_snapshot before reusing refs. Stale-ref failures include a fresh snapshot when available.";

#[derive(Debug, Clone, PartialEq, Eq)]
enum BrowserSelectorHint {
    Selector(String),
    Ref(String),
    RoleName { role: String, name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotEntry {
    ref_id: String,
    role: String,
    name: String,
    line: String,
}

fn extract_between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let rest = text.split_once(start)?.1;
    let end_index = rest.find(end)?;
    Some(&rest[..end_index])
}

fn is_agent_browser_ref_id(value: &str) -> bool {
    let Some(digits) = value.strip_prefix('e') else {
        return false;
    };
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

fn normalize_ref_selector(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix('@')
        .or_else(|| trimmed.strip_prefix("ref="))
        .unwrap_or(trimmed);
    is_agent_browser_ref_id(trimmed).then(|| trimmed.to_string())
}

fn classify_selector_hint(raw: &str) -> BrowserSelectorHint {
    let value = raw.trim();
    if let Some(ref_id) = normalize_ref_selector(value) {
        BrowserSelectorHint::Ref(ref_id)
    } else {
        BrowserSelectorHint::Selector(value.to_string())
    }
}

fn extract_role_name(error: &str) -> Option<(String, String)> {
    let (_, role_tail) = error.split_once("role=")?;
    let role = role_tail
        .split_whitespace()
        .next()?
        .trim_end_matches([',', '.'])
        .to_string();
    let (_, name_tail) = error.split_once("name=")?;
    let name = name_tail
        .lines()
        .next()
        .unwrap_or("")
        .split(" cannot be recovered")
        .next()
        .unwrap_or("")
        .split(". Run")
        .next()
        .unwrap_or("")
        .split(". Take")
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches([',', '.'])
        .to_string();
    (!role.is_empty() && !name.is_empty()).then_some((role, name))
}

fn extract_ref_id(error: &str) -> Option<String> {
    let chars = error.char_indices().collect::<Vec<_>>();
    for (index, (byte_index, ch)) in chars.iter().enumerate() {
        if *ch != 'e' {
            continue;
        }
        let previous_ok = index == 0
            || chars[index - 1].1.is_whitespace()
            || matches!(chars[index - 1].1, '@' | ':' | '\'' | '"' | '[' | '=' | '(');
        if !previous_ok {
            continue;
        }
        let digits_start = byte_index + ch.len_utf8();
        let digits = error[digits_start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>();
        if !digits.is_empty() {
            return Some(format!("e{digits}"));
        }
    }
    None
}

fn classify_stale_browser_error(error: &str) -> Option<BrowserSelectorHint> {
    if error.contains("role=")
        && error.contains("name=")
        && let Some((role, name)) = extract_role_name(error)
    {
        return Some(BrowserSelectorHint::RoleName { role, name });
    }
    if let Some(rest) = error.split_once("Selector ").map(|(_, tail)| tail)
        && let Some((raw, _)) = rest.split_once(" did not match any element")
    {
        let selector = raw.trim().trim_matches(['\'', '"']);
        if !selector.is_empty() {
            return Some(classify_selector_hint(selector));
        }
    }
    if let Some(selector) = extract_between(error, "Invalid selector '", "':") {
        return Some(classify_selector_hint(selector));
    }
    if let Some(rest) = error
        .split_once("Element not found: ")
        .map(|(_, tail)| tail)
    {
        let selector = rest.lines().next().unwrap_or("").trim();
        if !selector.is_empty() {
            return Some(classify_selector_hint(selector));
        }
    }
    if error.contains("Unknown ref")
        || error.contains("is stale")
        || error.contains("Stale ref")
        || error.contains("no longer loaded")
        || error.contains("fresh ref")
        || error.contains("does not exist")
    {
        return extract_ref_id(error).map(BrowserSelectorHint::Ref);
    }
    None
}

fn agent_browser_snapshot_args(args: &serde_json::Value) -> serde_json::Value {
    let mut snapshot_args = serde_json::Map::new();
    for key in ["namespace", "session", "restore", "restoreSave"] {
        if let Some(value) = args.get(key) {
            snapshot_args.insert(key.to_string(), value.clone());
        }
    }
    serde_json::Value::Object(snapshot_args)
}

fn parse_snapshot_entries(snapshot: &str) -> Vec<SnapshotEntry> {
    let mut entries = Vec::new();
    for line in snapshot.lines() {
        let trimmed = line.trim();
        let Some(ref_position) = trimmed.rfind("[ref=") else {
            continue;
        };
        let ref_value = &trimmed[ref_position + 5..];
        let Some(ref_end) = ref_value.find(']') else {
            continue;
        };
        let ref_id = &ref_value[..ref_end];
        if !is_agent_browser_ref_id(ref_id) {
            continue;
        }
        let content = trimmed.trim_start_matches('-').trim();
        let mut parts = content.splitn(2, char::is_whitespace);
        let role = parts.next().unwrap_or("").trim().to_string();
        let rest = parts.next().unwrap_or("");
        let name = rest
            .find('"')
            .and_then(|start| rest[start + 1..].split('"').next())
            .unwrap_or("")
            .to_string();
        entries.push(SnapshotEntry {
            ref_id: ref_id.to_string(),
            role,
            name,
            line: trimmed.to_string(),
        });
    }
    entries
}

fn normalized_match_token(selector: &str) -> String {
    selector
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn browser_match_distance(left: &str, right: &str) -> usize {
    let left = left.chars().collect::<Vec<_>>();
    let right = right.chars().collect::<Vec<_>>();
    if left.is_empty() {
        return right.len();
    }
    if right.is_empty() {
        return left.len();
    }
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    let mut current = vec![0; right.len() + 1];
    for (left_index, left_char) in left.iter().enumerate() {
        current[0] = left_index + 1;
        for (right_index, right_char) in right.iter().enumerate() {
            current[right_index + 1] = (previous[right_index]
                + usize::from(left_char != right_char))
            .min(previous[right_index + 1] + 1)
            .min(current[right_index] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn similarity_score(needle: &str, candidate: &str) -> Option<u32> {
    if candidate.is_empty() {
        return None;
    }
    let mut best = None;
    if candidate.contains(needle) || needle.contains(candidate) {
        best = Some(850);
    }
    let distance = browser_match_distance(needle, candidate);
    let max_len = needle.chars().count().max(candidate.chars().count()).max(1);
    if distance * 2 <= max_len {
        let similarity = ((max_len - distance) * 1_000 / max_len) as u32;
        let score = 300 + similarity / 2;
        best = Some(best.map_or(score, |current: u32| current.max(score)));
    }
    best
}

fn selector_match_score(selector: &str, needle: &str, entry: &SnapshotEntry) -> Option<u32> {
    let role = normalized_match_token(&entry.role);
    let name = normalized_match_token(&entry.name);
    let selector_scoped = matches!(selector.chars().next(), Some('#' | '.' | '['));
    if !selector_scoped && (name == needle || role == needle) {
        return Some(1_000);
    }
    let mut best = similarity_score(needle, &name);
    if !selector_scoped && let Some(role_score) = similarity_score(needle, &role) {
        best = Some(best.map_or(role_score, |score| score.max(role_score)));
    }
    if best.is_none() && entry.line.to_ascii_lowercase().contains(needle) {
        best = Some(400);
    }
    best
}

fn nearest_snapshot_entry<'a>(
    hint: &BrowserSelectorHint,
    entries: &'a [SnapshotEntry],
) -> Option<&'a SnapshotEntry> {
    match hint {
        BrowserSelectorHint::RoleName { role, name } => entries
            .iter()
            .find(|entry| {
                entry.role.eq_ignore_ascii_case(role) && entry.name.eq_ignore_ascii_case(name)
            })
            .or_else(|| {
                entries
                    .iter()
                    .find(|entry| entry.name.eq_ignore_ascii_case(name))
            }),
        BrowserSelectorHint::Selector(selector) => {
            let needle = normalized_match_token(selector);
            if needle.is_empty() {
                return None;
            }
            let mut best: Option<(u32, &SnapshotEntry)> = None;
            let mut tied = false;
            for entry in entries {
                let Some(score) = selector_match_score(selector, &needle, entry) else {
                    continue;
                };
                match best {
                    None => {
                        best = Some((score, entry));
                        tied = false;
                    }
                    Some((best_score, _)) if score > best_score => {
                        best = Some((score, entry));
                        tied = false;
                    }
                    Some((best_score, _)) if score == best_score => tied = true,
                    _ => {}
                }
            }
            if tied {
                None
            } else {
                best.map(|(_, entry)| entry)
            }
        }
        BrowserSelectorHint::Ref(_) => None,
    }
}

fn format_browser_recovery(
    original_error: &str,
    hint: &BrowserSelectorHint,
    snapshot: Option<&str>,
) -> String {
    let mut message = String::from(original_error.trim_end());
    message.push_str("\n\nElement refs go stale after any page re-render or navigation.");
    match snapshot {
        Some(snapshot) => {
            let entries = parse_snapshot_entries(snapshot);
            if let Some(entry) = nearest_snapshot_entry(hint, &entries) {
                message.push_str(&format!(
                    "\nNearest matching element: {} (use selector \"@{}\")",
                    entry.line, entry.ref_id
                ));
            }
            message.push_str(
                "\nUse a ref from this fresh snapshot; call agent_browser_snapshot again after the next re-render:\n",
            );
            if snapshot.len() > AGENT_BROWSER_MAX_SNAPSHOT_CHARS {
                let mut boundary = AGENT_BROWSER_MAX_SNAPSHOT_CHARS;
                while boundary > 0 && !snapshot.is_char_boundary(boundary) {
                    boundary -= 1;
                }
                message.push_str(&snapshot[..boundary]);
                message.push_str(
                    "\n... [snapshot truncated; call agent_browser_snapshot for the full snapshot]",
                );
            } else {
                message.push_str(snapshot);
            }
        }
        None => {
            message.push_str(
                " A fresh snapshot could not be captured; call agent_browser_snapshot and retry with a current ref.",
            );
        }
    }
    message
}

// ---------------------------------------------------------------------------
// External MCP Tool — wraps a single tool from an external server
// ---------------------------------------------------------------------------

/// A tool backed by an MCP server (external or platform).
pub struct ExternalMcpTool {
    model_tool_name: String,
    mcp_tool_name: String,
    tool_description: String,
    input_schema: serde_json::Value,
    server: Slug,
    pool: Arc<ExternalMcpPool>,
    forced_arguments: serde_json::Map<String, serde_json::Value>,
    default_arguments: serde_json::Map<String, serde_json::Value>,
    agent_browser: bool,
}

#[async_trait]
impl Tool for ExternalMcpTool {
    fn name(&self) -> &str {
        &self.model_tool_name
    }

    fn description(&self) -> &str {
        &self.tool_description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.input_schema.clone()
    }

    fn category(&self) -> ToolCategory {
        // External tools are always write — conservative default
        ToolCategory::Write
    }

    fn origin(&self) -> ToolOrigin {
        ToolOrigin::Mcp
    }

    async fn execute(&self, mut args: serde_json::Value) -> anyhow::Result<ToolResult> {
        apply_argument_policy(&mut args, &self.forced_arguments, &self.default_arguments)?;
        let snapshot_args = self
            .agent_browser
            .then(|| agent_browser_snapshot_args(&args));
        match self
            .pool
            .call_tool(&self.server, &self.mcp_tool_name, args)
            .await
        {
            Ok(output) => Ok(ToolResult {
                success: true,
                output: output.into(),
                error: None,
            }),
            Err(e) => {
                let mut error_text = e.to_string();
                if let Some(snapshot_args) = snapshot_args
                    && let Some(hint) = classify_stale_browser_error(&error_text)
                {
                    let snapshot = tokio::time::timeout(
                        AGENT_BROWSER_REFRESH_TIMEOUT,
                        self.pool.call_tool(
                            &self.server,
                            AGENT_BROWSER_SNAPSHOT_TOOL,
                            snapshot_args,
                        ),
                    )
                    .await
                    .ok()
                    .and_then(std::result::Result::ok);
                    error_text = format_browser_recovery(&error_text, &hint, snapshot.as_deref());
                }
                error!(tool = %self.mcp_tool_name, error = %error_text, "MCP tool call failed");
                Ok(ToolResult {
                    success: false,
                    output: String::new().into(),
                    error: Some(error_text),
                })
            }
        }
    }
}

fn apply_argument_policy(
    arguments: &mut serde_json::Value,
    forced: &serde_json::Map<String, serde_json::Value>,
    defaults: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<()> {
    if forced.is_empty() && defaults.is_empty() {
        return Ok(());
    }

    let arguments = arguments
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("MCP tool arguments must be an object"))?;
    for (key, value) in defaults {
        arguments
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
    for (key, value) in forced {
        arguments.insert(key.clone(), value.clone());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// External MCP Pool
// ---------------------------------------------------------------------------

/// Manages a pool of connected external MCP servers.
///
/// Servers are keyed by their slug. The pool is reconciled when bootstrap data
/// changes: servers no longer assigned are shut down, new ones are spawned.
pub struct ExternalMcpPool {
    servers: RwLock<HashMap<Slug, Arc<Mutex<ConnectedServer>>>>,
    reconcile_lock: Mutex<()>,
}

impl Default for ExternalMcpPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalMcpPool {
    pub fn new() -> Self {
        Self {
            servers: RwLock::new(HashMap::new()),
            reconcile_lock: Mutex::new(()),
        }
    }

    /// Reconcile the pool with the given set of MCP server definitions.
    ///
    /// - Servers not in `desired` are shut down (dropped).
    /// - Unchanged servers are kept; changed definitions reconnect.
    /// - New servers are connected.
    pub async fn reconcile(&self, desired: &[McpServerManifest]) -> anyhow::Result<()> {
        let _reconcile_guard = self.reconcile_lock.lock().await;
        let (desired, mut failures) = self.desired_specs(desired);
        let desired_slugs: HashSet<Slug> = desired
            .iter()
            .map(|server| server.manifest.slug.clone())
            .collect();

        // Remove servers no longer desired
        {
            let mut servers = self.servers.write().await;
            let to_remove: Vec<Slug> = servers
                .keys()
                .filter(|slug| !desired_slugs.contains(slug))
                .cloned()
                .collect();
            for slug in to_remove {
                info!(server = %slug, "Shutting down removed external MCP server");
                servers.remove(&slug);
            }
        }

        // Connect new or changed servers; skip-and-report invalid manifests.
        for spec in desired {
            let server_slug = spec.manifest.slug.clone();
            let existing = {
                let servers = self.servers.read().await;
                servers.get(&server_slug).cloned()
            };
            if let Some(existing) = existing {
                let matches = existing.lock().await.matches(&spec);
                if matches {
                    continue;
                }
                info!(server = %server_slug, "Reconnecting changed MCP server");
                self.servers.write().await.remove(&server_slug);
            }

            match ConnectedServer::connect(spec).await {
                Ok(server) => {
                    let mut servers = self.servers.write().await;
                    servers.insert(server_slug, Arc::new(Mutex::new(server)));
                }
                Err(e) => {
                    warn!(
                        server = %server_slug,
                        error = %e,
                        "Failed to connect MCP server"
                    );
                    failures.push(format!("{server_slug}: {e}"));
                }
            }
        }
        if !failures.is_empty() {
            anyhow::bail!(
                "failed to connect {} external MCP server(s): {}",
                failures.len(),
                failures.join("; ")
            );
        }
        Ok(())
    }

    fn desired_specs(&self, manifests: &[McpServerManifest]) -> (Vec<ServerSpec>, Vec<String>) {
        let mut specs = Vec::new();
        let mut skipped = Vec::new();
        for manifest in manifests {
            match resolve_server_spec(manifest) {
                Ok(spec) => specs.push(spec),
                Err(error) => {
                    warn!(
                        server = %manifest.name,
                        error = %error,
                        "Skipping external MCP server; other servers continue to reconcile"
                    );
                    skipped.push(format!("{}: {error}", manifest.name));
                }
            }
        }
        (specs, skipped)
    }

    /// Call a tool on a specific server.
    pub(crate) async fn call_skill_mcp_tool(
        &self,
        active_servers: &[Slug],
        requested_server: Option<&str>,
        tool_name: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<String> {
        if active_servers.is_empty() {
            anyhow::bail!(
                "No skill MCP servers are active. Activate a skill first with use_skill."
            );
        }

        let server_slug = if let Some(requested_server) = requested_server {
            let requested_slug = Slug::derive(requested_server);
            active_servers
                .iter()
                .find(|slug| slug.as_str() == requested_server || **slug == requested_slug)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "MCP server '{requested_server}' is not active for the current skill"
                    )
                })?
        } else {
            self.resolve_active_tool_server(active_servers, tool_name)
                .await?
        };

        self.call_tool(&server_slug, tool_name, args).await
    }

    pub(crate) async fn skill_mcp_tool_inventory(
        &self,
        active_servers: &[Slug],
    ) -> Vec<SkillMcpToolInfo> {
        let servers = {
            let connected = self.servers.read().await;
            active_servers
                .iter()
                .filter_map(|slug| connected.get(slug).cloned().map(|server| (slug, server)))
                .collect::<Vec<_>>()
        };
        let mut inventory = Vec::new();
        for (active_server, server) in servers {
            let server = server.lock().await;
            for tool in &server.tools {
                inventory.push(SkillMcpToolInfo {
                    server: active_server.clone(),
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                });
            }
        }
        inventory
    }

    async fn resolve_active_tool_server(
        &self,
        active_servers: &[Slug],
        tool_name: &str,
    ) -> anyhow::Result<Slug> {
        let servers = {
            let connected = self.servers.read().await;
            active_servers
                .iter()
                .filter_map(|slug| connected.get(slug).cloned().map(|server| (slug, server)))
                .collect::<Vec<_>>()
        };
        let mut matches = Vec::new();
        for (active_server, server) in servers {
            let server = server.lock().await;
            if server.tools.iter().any(|tool| tool.name == tool_name) {
                matches.push(active_server.clone());
            }
        }

        match matches.len() {
            0 => anyhow::bail!("MCP tool '{tool_name}' is not available for the active skill"),
            1 => Ok(matches.remove(0)),
            _ => anyhow::bail!(
                "MCP tool '{tool_name}' exists on multiple active skill servers; pass the server parameter"
            ),
        }
    }

    async fn call_tool(
        &self,
        server_slug: &Slug,
        tool_name: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<String> {
        let server = self
            .servers
            .read()
            .await
            .get(server_slug)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Server {server_slug} not connected"))?;
        let mut server = server.lock().await;
        server.call_tool(tool_name, args).await
    }

    /// Get tools from an agent's assigned MCP server slugs.
    ///
    /// When `scopes` is provided, only tools whose `scope` field matches the
    /// given scopes are included. This is used for the internal Nenjo platform
    /// server where each tool has a scope (e.g. "projects:read"). External servers
    /// have no per-tool scopes — pass `None` for those.
    pub async fn tools_for_agent(
        self: &Arc<Self>,
        mcp_servers: &[Slug],
        scopes: Option<&[String]>,
        execution_namespace: &str,
    ) -> Vec<Box<dyn Tool>> {
        let servers = {
            let connected = self.servers.read().await;
            mcp_servers
                .iter()
                .filter_map(|slug| {
                    connected
                        .get(slug)
                        .cloned()
                        .map(|server| (slug.clone(), server))
                })
                .collect::<Vec<_>>()
        };
        let mut tools: Vec<Box<dyn Tool>> = Vec::new();

        for (server_slug, server) in servers {
            let server = server.lock().await;
            for tool_def in &server.tools {
                // Scope filtering: if scopes are provided and the tool has a scope,
                // only include if the agent's scopes grant access.
                if let Some(agent_scopes) = scopes
                    && let Some(ref tool_scope) = tool_def.scope
                    && !has_scope(agent_scopes, tool_scope)
                {
                    continue;
                }

                let (forced_arguments, default_arguments) =
                    tool_argument_maps(server.policy.tools, execution_namespace);
                let mut tool_description = tool_def.description.clone().unwrap_or_default();
                let agent_browser = server.runtime == ServerRuntime::AgentBrowser;
                if agent_browser {
                    tool_description.push_str(AGENT_BROWSER_STALE_REF_DESCRIPTION);
                }
                tools.push(Box::new(ExternalMcpTool {
                    model_tool_name: format!("mcp_{}", tool_def.name),
                    mcp_tool_name: tool_def.name.clone(),
                    tool_description,
                    input_schema: tool_def.input_schema.clone(),
                    server: server_slug.clone(),
                    pool: Arc::clone(self),
                    forced_arguments,
                    default_arguments,
                    agent_browser,
                }));
            }
        }

        tools
    }

    /// Get metadata about connected external servers (for McpIntegrationContext).
    pub async fn server_info(&self, server_slugs: &[Slug]) -> Vec<(String, String)> {
        let servers = {
            let connected = self.servers.read().await;
            server_slugs
                .iter()
                .filter_map(|slug| connected.get(slug).cloned())
                .collect::<Vec<_>>()
        };
        let mut info = Vec::new();
        for server in servers {
            let server = server.lock().await;
            info.push((
                server.server_def.name.clone(),
                server.server_def.description.clone().unwrap_or_default(),
            ));
        }
        info
    }
}

#[async_trait]
impl crate::handlers::manifest::McpRuntime for ExternalMcpPool {
    async fn reconcile_mcp(&self, servers: &[McpServerManifest]) -> anyhow::Result<()> {
        self.reconcile(servers).await
    }
}

/// Check if the given scopes grant access to the required scope.
/// Empty scopes = full access. Write implies read.
fn has_scope(scopes: &[String], required: &str) -> bool {
    if scopes.is_empty() {
        return true;
    }
    if scopes.iter().any(|s| s == required) {
        return true;
    }
    // Write implies read
    if required.ends_with(":read") {
        let write_scope = required.replace(":read", ":write");
        return scopes.iter().any(|s| s == &write_scope);
    }
    false
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nenjo::manifest::McpServerManifest;
    use serde_json::json;

    use super::*;

    #[test]
    fn mcp_tool_call_outcome_preserves_all_text_blocks() {
        let outcome = McpToolCallOutcome::parse(json!({
            "content": [
                {"type": "text", "text": "first"},
                {"type": "text", "text": "second"}
            ]
        }))
        .unwrap();

        assert_eq!(outcome, McpToolCallOutcome::Success("first\nsecond".into()));
    }

    #[tokio::test]
    async fn mcp_is_error_becomes_a_failed_tool_result() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("error-server.sh");
        tokio::fs::write(&script, mcp_error_fixture_script())
            .await
            .unwrap();
        let manifest = fixture_manifest(&script, "error-server");
        let pool = Arc::new(ExternalMcpPool::new());

        pool.reconcile(std::slice::from_ref(&manifest))
            .await
            .unwrap();
        let tools = pool
            .tools_for_agent(std::slice::from_ref(&manifest.slug), None, "test-agent")
            .await;
        let result = tools[0].execute(json!({})).await.unwrap();

        assert!(!result.success);
        assert!(result.output.is_empty());
        assert_eq!(result.error.as_deref(), Some("browser connection failed"));
    }

    #[cfg(unix)]
    #[test]
    fn agent_browser_socket_directory_uses_a_short_unix_path() {
        use std::os::unix::ffi::OsStrExt;

        let socket_dir = agent_browser_socket_dir().unwrap();
        let path = socket_dir.path();

        assert!(path.starts_with("/tmp"));
        assert!(
            path.as_os_str().as_bytes().len() <= 32,
            "{}",
            path.display()
        );
        let longest_runtime_socket = path.join(format!(
            "nenjo-ephemeral-{}-default.sock",
            uuid::Uuid::nil()
        ));
        assert!(
            longest_runtime_socket.as_os_str().as_bytes().len() <= 103,
            "{}",
            longest_runtime_socket.display()
        );
    }

    #[tokio::test]
    async fn claude_plugin_mcp_runtime_uses_plugin_cwd_and_env() {
        let temp = tempfile::tempdir().unwrap();
        let plugin_dir = temp.path().join("plugin");
        tokio::fs::create_dir_all(&plugin_dir).await.unwrap();
        let server_script = plugin_dir.join("server.sh");
        tokio::fs::write(&server_script, mcp_fixture_script())
            .await
            .unwrap();

        let server = McpServerManifest {
            slug: nenjo::Slug::derive("ralph-loop-review-server"),
            name: "Ralph Loop: Review Server".to_string(),
            description: Some("Review server".to_string()),
            transport: "stdio".to_string(),
            command: Some("bash".to_string()),
            args: Some(vec!["server.sh".to_string()]),
            url: None,
            env_schema: json!([]),
            source_type: "package".to_string(),
            read_only: true,
            metadata: json!({
                "runtime": {
                    "cwd": plugin_dir.to_string_lossy().to_string(),
                    "env": {
                        "MODE": "local",
                        "PLUGIN_SENTINEL": "present"
                    }
                },
                "claude": {
                    "plugin": {
                        "slug": "ralph_loop",
                        "name": "Ralph Loop"
                    },
                    "mcp": {
                        "name": "review-server",
                        "slug": "review_server"
                    }
                }
            }),
        };
        let pool = Arc::new(ExternalMcpPool::new());

        pool.reconcile(std::slice::from_ref(&server)).await.unwrap();

        let tools = pool
            .tools_for_agent(std::slice::from_ref(&server.slug), None, "test-agent")
            .await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "mcp_review");
        let result = tools[0].execute(json!({})).await.unwrap();
        assert!(result.success);
        let expected_cwd = tokio::fs::canonicalize(&plugin_dir).await.unwrap();
        assert_eq!(
            result.output.text_content(),
            format!("cwd={};mode=local;sentinel=present", expected_cwd.display())
        );
    }

    #[tokio::test]
    async fn mcp_tools_are_hidden_without_an_agent_assignment() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("server.sh");
        tokio::fs::write(&script, mcp_fixture_script())
            .await
            .unwrap();
        let manifest = fixture_manifest(&script, "global-browser");
        let slug = manifest.slug.clone();
        let connected = ConnectedServer::connect(ServerSpec {
            manifest,
            runtime: ServerRuntime::Manifest,
            policy: ServerPolicy::STANDARD,
        })
        .await
        .unwrap();
        let pool = Arc::new(ExternalMcpPool::new());
        pool.servers
            .write()
            .await
            .insert(slug, Arc::new(Mutex::new(connected)));

        let tools = pool.tools_for_agent(&[], None, "test-agent").await;

        assert!(tools.is_empty());
    }

    #[test]
    fn agent_browser_connector_resolves_the_worker_local_cli() {
        let mut manifest = fixture_manifest(std::path::Path::new("unused"), "agent-browser");
        manifest.transport = "connector".to_string();
        manifest.command = None;
        manifest.args = None;
        manifest.metadata = json!({
            "nenjo": {
                "managed_connector": "agent_browser"
            }
        });

        let spec = resolve_server_spec_with(&manifest, || {
            Ok(std::path::PathBuf::from("/opt/nenjo/bin/agent-browser"))
        })
        .unwrap();

        assert_eq!(spec.runtime, ServerRuntime::AgentBrowser);
        assert_eq!(
            spec.policy.network,
            NetworkPolicy::Proxied(DestinationPolicy::PublicOnly)
        );
        assert_eq!(
            spec.manifest.command.as_deref(),
            Some("/opt/nenjo/bin/agent-browser")
        );
        assert_eq!(
            spec.manifest.args,
            Some(vec!["mcp".into(), "--tools".into(), "core".into()])
        );
        assert_eq!(spec.manifest.transport, "stdio");
        assert!(spec.manifest.url.is_none());
    }

    #[test]
    fn unknown_managed_connector_is_not_started_as_an_external_command() {
        let mut manifest = fixture_manifest(std::path::Path::new("unused"), "unknown");
        manifest.metadata = json!({
            "nenjo": {
                "managed_connector": "not-supported"
            }
        });

        assert!(resolve_server_spec_with(&manifest, || unreachable!()).is_err());
    }

    #[test]
    fn legacy_connector_metadata_is_not_started_as_an_external_command() {
        let mut manifest = fixture_manifest(std::path::Path::new("unused"), "legacy");
        manifest.metadata = json!({
            "runtime": {
                "connector": "agent_browser"
            }
        });

        assert!(resolve_server_spec_with(&manifest, || unreachable!()).is_err());
    }

    #[test]
    fn connector_tool_policy_hides_denies_and_forces_arguments() {
        let mut tools = vec![ExternalMcpToolDef {
            name: "agent_browser_open".to_string(),
            description: None,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "allowedDomains": {"type": "array", "items": {"type": "string"}},
                    "url": {"type": "string"},
                    "headed": {"type": "boolean"},
                    "namespace": {"type": "string"},
                    "restore": {"oneOf": [{"type": "boolean"}, {"type": "string"}]},
                    "restoreCheckFn": {"type": "string"},
                    "restoreCheckText": {"type": "string"},
                    "restoreCheckUrl": {"type": "string"},
                    "restoreSave": {"type": "string"},
                    "session": {"type": "string"},
                    "extraArgs": {"type": "array", "items": {"type": "string"}}
                }
            }),
            scope: None,
        }];

        let policy = agent_browser_server_policy().tools;
        apply_tool_schema_policy(&mut tools, policy);
        for hidden in policy.hidden_arguments {
            assert!(
                tools[0].input_schema["properties"].get(*hidden).is_none(),
                "{hidden} should be hidden"
            );
        }
        assert!(
            validate_tool_arguments(policy, &json!({"extraArgs": ["--proxy-bypass", "*"]}))
                .unwrap_err()
                .to_string()
                .contains("'extraArgs' is disabled")
        );
        assert!(
            validate_tool_arguments(policy, &json!({"headed": true}))
                .unwrap_err()
                .to_string()
                .contains("'headed' is disabled")
        );
        for argument in [
            "allowedDomains",
            "restoreCheckFn",
            "restoreCheckText",
            "restoreCheckUrl",
        ] {
            assert!(
                validate_tool_arguments(policy, &json!({(argument): "disabled"}))
                    .unwrap_err()
                    .to_string()
                    .contains(&format!("'{argument}' is disabled"))
            );
        }

        let (forced, defaults) = tool_argument_maps(policy, "nenjo-session-safe");
        let mut arguments = json!({
            "namespace": "attacker-selected",
            "restore": false,
            "restoreSave": "never",
            "session": "named-tab"
        });
        apply_argument_policy(&mut arguments, &forced, &defaults).unwrap();
        assert_eq!(arguments["namespace"], "nenjo-session-safe");
        assert_eq!(arguments["restore"], "default");
        assert_eq!(arguments["restoreSave"], "auto");
        assert_eq!(arguments["session"], "default");
    }

    fn fixture_manifest(script: &std::path::Path, name: &str) -> McpServerManifest {
        McpServerManifest {
            slug: nenjo::Slug::derive(name),
            name: name.to_string(),
            description: None,
            transport: "stdio".to_string(),
            command: Some("bash".to_string()),
            args: Some(vec![script.to_string_lossy().into_owned()]),
            url: None,
            env_schema: json!([]),
            source_type: "test".to_string(),
            read_only: false,
            metadata: serde_json::Value::Null,
        }
    }

    fn mcp_fixture_script() -> String {
        r#"#!/usr/bin/env bash
set -euo pipefail
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"fixture","version":"0.1.0"}}}'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"review","description":"Review","inputSchema":{"type":"object","properties":{}}}]}}'
      ;;
    *'"method":"tools/call"'*)
      text="cwd=$(pwd);mode=${MODE:-};sentinel=${PLUGIN_SENTINEL:-}"
      printf '{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$text"
      ;;
    *)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unknown method"}}'
      ;;
  esac
done
"#
        .to_string()
    }

    /// Mock streamable-HTTP MCP server: issues a fresh session id on every
    /// `initialize`, and answers 404 "Session not found" for any tools/* call
    /// whose `Mcp-Session-Id` does not match the current session or while the
    /// session has been marked expired.
    #[tokio::test]
    async fn http_transport_reinitializes_after_server_expires_session() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let expired = Arc::new(AtomicBool::new(false));
        let counter = Arc::new(AtomicU64::new(0));
        let current_session = Arc::new(tokio::sync::Mutex::new(String::new()));

        let app = {
            let expired = expired.clone();
            let counter = counter.clone();
            let current_session = current_session.clone();
            axum::Router::new().route(
                "/mcp",
                axum::routing::post(
                    move |headers: axum::http::HeaderMap, body: String| {
                        let expired = expired.clone();
                        let counter = counter.clone();
                        let current_session = current_session.clone();
                        async move {
                            let req: serde_json::Value =
                                serde_json::from_str(&body).expect("valid JSON-RPC");
                            let method =
                                req["method"].as_str().unwrap_or_default().to_string();

                            if method == "initialize" {
                                let sid = format!(
                                    "session-{}",
                                    counter.fetch_add(1, Ordering::SeqCst) + 1
                                );
                                *current_session.lock().await = sid.clone();
                                expired.store(false, Ordering::SeqCst);
                                return axum::response::Response::builder()
                                    .status(200)
                                    .header("mcp-session-id", sid)
                                    .header("content-type", "application/json")
                                    .body(axum::body::Body::from(
                                        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"mock","version":"0"}}}"#,
                                    ))
                                    .unwrap();
                            }

                            if req.get("id").is_none() {
                                // notifications/initialized etc.
                                return axum::response::Response::builder()
                                    .status(200)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            }

                            let presented = headers
                                .get("mcp-session-id")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or_default();
                            let session = current_session.lock().await.clone();
                            if expired.load(Ordering::SeqCst) || presented != session {
                                return axum::response::Response::builder()
                                    .status(404)
                                    .header("content-type", "application/json")
                                    .body(axum::body::Body::from(
                                        r#"{"error":"Session not found"}"#,
                                    ))
                                    .unwrap();
                            }

                            let result = if method == "tools/list" {
                                r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"tool","description":"Tool","inputSchema":{"type":"object","properties":{}}}]}}"#
                            } else {
                                r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"tool-ok"}]}}"#
                            };
                            axum::response::Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(result.to_string()))
                                .unwrap()
                        }
                    },
                ),
            )
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.expect("server") });

        let manifest = McpServerManifest {
            slug: nenjo::Slug::derive("session-google"),
            name: "Session Google".to_string(),
            description: None,
            transport: "http".to_string(),
            command: None,
            args: None,
            url: Some(format!("http://{addr}/mcp")),
            env_schema: json!([]),
            source_type: "test".to_string(),
            read_only: false,
            metadata: serde_json::Value::Null,
        };
        let mut connected = ConnectedServer::connect(ServerSpec {
            manifest,
            runtime: ServerRuntime::Manifest,
            policy: ServerPolicy::STANDARD,
        })
        .await
        .unwrap();

        // First call succeeds on the initial session.
        let out = connected
            .call_tool("tool", json!({}))
            .await
            .expect("initial call");
        assert_eq!(out, "tool-ok");

        // Server expires/drops the session the worker still holds.
        expired.store(true, Ordering::SeqCst);

        // The next call transparently re-initializes and succeeds.
        let out = connected
            .call_tool("tool", json!({}))
            .await
            .expect("call after session expiry");
        assert_eq!(out, "tool-ok");

        // A brand-new session was negotiated (not a replay of the old one).
        assert_eq!(*current_session.lock().await, "session-2");
    }

    fn mcp_error_fixture_script() -> String {
        r#"#!/usr/bin/env bash
set -euo pipefail
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"fixture","version":"0.1.0"}}}'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"review","description":"Review","inputSchema":{"type":"object","properties":{}}}]}}'
      ;;
    *'"method":"tools/call"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"browser connection failed"}],"isError":true}}'
      ;;
    *)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unknown method"}}'
      ;;
  esac
done
"#
        .to_string()
    }

    fn agent_browser_stale_ref_fixture_script() -> String {
        r#"#!/usr/bin/env bash
set -euo pipefail
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"agent-browser-fixture","version":"0.1.0"}}}'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"agent_browser_click","description":"Click element","inputSchema":{"type":"object","properties":{"selector":{"type":"string"}}}},{"name":"agent_browser_snapshot","description":"Snapshot page","inputSchema":{"type":"object","properties":{}}}]}}'
      ;;
    *'"name":"agent_browser_click"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"Could not locate element with role=button name=Submit"}],"isError":true}}'
      ;;
    *'"name":"agent_browser_snapshot"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"- heading \"Example\"\n- button \"Submit\" [ref=e3]\n- link \"Home\" [ref=e1]"}]}}'
      ;;
    *)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unknown method"}}'
      ;;
  esac
done
"#
        .to_string()
    }

    #[tokio::test]
    async fn agent_browser_stale_ref_error_includes_fresh_snapshot_and_nearest_match() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("agent-browser.sh");
        tokio::fs::write(&script, agent_browser_stale_ref_fixture_script())
            .await
            .unwrap();
        let manifest = fixture_manifest(&script, "agent-browser");
        let connected = ConnectedServer::connect(ServerSpec {
            manifest: manifest.clone(),
            runtime: ServerRuntime::AgentBrowser,
            policy: ServerPolicy::STANDARD,
        })
        .await
        .unwrap();
        let pool = Arc::new(ExternalMcpPool::new());
        pool.servers
            .write()
            .await
            .insert(manifest.slug.clone(), Arc::new(Mutex::new(connected)));

        let tools = pool
            .tools_for_agent(std::slice::from_ref(&manifest.slug), None, "test-agent")
            .await;
        let click = tools
            .iter()
            .find(|tool| tool.name() == "mcp_agent_browser_click")
            .expect("agent browser click tool");

        assert!(
            click
                .description()
                .contains("go stale after any page re-render or navigation")
        );

        let result = click
            .execute(json!({
                "selector": "@e28",
                "namespace": "test",
                "session": "default",
                "restore": "default",
                "restoreSave": "auto"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let error = result.error.expect("stale ref error");
        assert!(error.contains("Could not locate element with role=button name=Submit"));
        assert!(error.contains("Element refs go stale after any page re-render or navigation."));
        assert!(
            error.contains(
                "Nearest matching element: - button \"Submit\" [ref=e3] (use selector \"@e3\")"
            ),
            "{error}"
        );
        assert!(error.contains("- link \"Home\" [ref=e1]"), "{error}");
    }

    #[test]
    fn stale_snapshot_selector_error_includes_fresh_snapshot_refs() {
        let error = "Selector 'e28' did not match any element";
        let hint = classify_stale_browser_error(error).expect("stale selector");
        assert_eq!(hint, BrowserSelectorHint::Ref("e28".to_string()));
        let snapshot = "- button \"Submit\" [ref=e3]\n- link \"Home\" [ref=e1]\n";

        let recovered = format_browser_recovery(error, &hint, Some(snapshot));

        assert!(
            recovered.contains("Element refs go stale after any page re-render"),
            "{recovered}"
        );
        assert!(
            recovered.contains("- button \"Submit\" [ref=e3]"),
            "{recovered}"
        );
        assert!(
            recovered.contains("- link \"Home\" [ref=e1]"),
            "{recovered}"
        );
    }

    #[test]
    fn browser_selector_recovery_suggests_nearest_matching_selector() {
        let error = "Selector '#submitt' did not match any element";
        let hint = classify_stale_browser_error(error).expect("stale selector");
        let snapshot = "- form\n  - button \"Submit\" [ref=e3]\n  - link \"Cancel\" [ref=e4]\n";

        let recovered = format_browser_recovery(error, &hint, Some(snapshot));

        assert!(
            recovered.contains("Element refs go stale after any page re-render"),
            "{recovered}"
        );
        assert!(
            recovered.contains(
                "Nearest matching element: - button \"Submit\" [ref=e3] (use selector \"@e3\")"
            ),
            "{recovered}"
        );
        assert!(
            recovered.contains("- link \"Cancel\" [ref=e4]"),
            "{recovered}"
        );
    }

    #[test]
    fn snapshot_parser_uses_bracketed_ref_marker() {
        let entries = parse_snapshot_entries(
            "- link \"pref=docs\" [ref=e7]\n- button \"ref=e2 label\" [ref=e9]\n",
        );

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].ref_id, "e7");
        assert_eq!(entries[0].name, "pref=docs");
        assert_eq!(entries[1].ref_id, "e9");
        assert_eq!(entries[1].name, "ref=e2 label");
    }

    #[test]
    fn scoped_css_selector_does_not_match_button_roles() {
        let error = "Selector '#button' did not match any element";
        let hint = classify_stale_browser_error(error).expect("stale selector");
        let snapshot = "- button \"Submit\" [ref=e3]\n- button \"Cancel\" [ref=e4]\n";

        let recovered = format_browser_recovery(error, &hint, Some(snapshot));

        assert!(
            !recovered.contains("Nearest matching element"),
            "{recovered}"
        );
        assert!(
            recovered.contains("- button \"Submit\" [ref=e3]"),
            "{recovered}"
        );
        assert!(
            recovered.contains("- button \"Cancel\" [ref=e4]"),
            "{recovered}"
        );
    }

    #[test]
    fn ambiguous_selector_match_does_not_suggest_an_element() {
        let error = "Selector '#submitt' did not match any element";
        let hint = classify_stale_browser_error(error).expect("stale selector");
        let snapshot = "- button \"Submit\" [ref=e3]\n- button \"Submit\" [ref=e4]\n";

        let recovered = format_browser_recovery(error, &hint, Some(snapshot));

        assert!(
            !recovered.contains("Nearest matching element"),
            "{recovered}"
        );
        assert!(
            recovered.contains("- button \"Submit\" [ref=e3]"),
            "{recovered}"
        );
        assert!(
            recovered.contains("- button \"Submit\" [ref=e4]"),
            "{recovered}"
        );
    }

    #[test]
    fn ref_equals_error_recovers_fresh_snapshot() {
        let error = "Unknown ref ref=e28";
        let hint = classify_stale_browser_error(error).expect("stale ref");
        assert_eq!(hint, BrowserSelectorHint::Ref("e28".to_string()));
        let snapshot = "- button \"Submit\" [ref=e3]\n";

        let recovered = format_browser_recovery(error, &hint, Some(snapshot));

        assert!(
            recovered.contains("- button \"Submit\" [ref=e3]"),
            "{recovered}"
        );
    }
}
