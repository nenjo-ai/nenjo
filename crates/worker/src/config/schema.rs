use super::{ExecutionConfig, ModelRuntimeConfig, ShellConfig};
use crate::providers::ModelProviders;
use anyhow::{Context, Result};
use directories::UserDirs;
use nenjo::{AgentConfig, Slug};
use nenjo_events::Capability;
use nenjo_models::MediaOperation;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;

use std::path::{Path, PathBuf};
use toml;

// ── Top-level config ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// The `.nenjo/` directory (e.g. `~/.nenjo/`) — computed, not serialized.
    #[serde(skip)]
    pub config_dir: PathBuf,
    /// Workspace directory (e.g. `~/.nenjo/workspace/`) — computed, not serialized.
    #[serde(skip)]
    pub workspace_dir: PathBuf,
    /// State directory (e.g. `~/.nenjo/state/`) — computed, not serialized.
    ///
    /// Contains agent memories and resources. This is the single directory
    /// users can back up to preserve all agent-generated state. Always resolved
    /// as an absolute path from `~/.nenjo/` so it remains accessible regardless
    /// of the current working directory (including worktrees).
    #[serde(skip)]
    pub state_dir: PathBuf,
    /// Directory for cached manifest data (`~/.nenjo/manifests/`) — computed, not serialized.
    #[serde(skip)]
    pub manifests_dir: PathBuf,

    /// Base URL for the backend API. Defaults to `https://api.nenjo.ai`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_api_url: Option<String>,
    /// API key attached to every request to the backend.
    pub api_key: String,
    /// NATS server URL for direct backend↔worker communication. Defaults to `tls://nats.nenjo.ai`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nats_url: Option<String>,

    /// Api keys for the llm model providers
    pub model_provider_api_keys: HashMap<ModelProviders, String>,

    /// Provider/model bindings available for native media capabilities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media_providers: Vec<MediaProviderConfig>,

    #[serde(default)]
    pub autonomy: AutonomyConfig,

    #[serde(default)]
    pub reliability: ReliabilityConfig,

    /// Worker-wide model admission control shared by chats, tasks, abilities,
    /// delegated agents, and media analyzers.
    #[serde(default)]
    pub model_runtime: ModelRuntimeConfig,
    #[serde(default)]
    pub execution: ExecutionConfig,
    #[serde(default)]
    pub shell: ShellConfig,

    #[serde(default)]
    pub routines: RoutineConfig,

    #[serde(default)]
    pub vllm: VllmConfig,

    #[serde(default)]
    pub pdf: PdfConfig,

    #[serde(default)]
    pub security: SecurityConfig,

    #[serde(default)]
    pub agent: AgentConfig,

    #[serde(default)]
    pub memory: MemoryConfig,

    #[serde(default)]
    pub sessions: SessionConfig,

    /// Unified durable queue for manual and scheduled task executions.
    #[serde(default)]
    pub task_inbox: TaskInboxConfig,

    #[serde(default)]
    pub web: WebConfig,

    #[serde(default)]
    pub http_request: HttpRequestConfig,

    #[serde(default)]
    pub web_search: WebSearchConfig,

    #[serde(default)]
    pub web_fetch: WebFetchConfig,

    #[serde(default)]
    pub git: GitConfig,

    /// Worker capabilities — which command types this worker handles.
    /// Empty means all capabilities (full runner mode).
    #[serde(default)]
    pub capabilities: Vec<Capability>,

    /// Optional user-defined worker name shown in the platform UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_name: Option<String>,

    /// Optional user-defined worker labels shown in the platform UI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harness_labels: Vec<String>,
}

const DEFAULT_BACKEND_API_URL: &str = "https://api.nenjo.ai";
const DEFAULT_NATS_URL: &str = "tls://nats.nenjo.ai";

fn default_true() -> bool {
    true
}

// ── Native media providers ─────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaProviderConfig {
    pub slug: Slug,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub capabilities: Vec<MediaOperation>,
}

// ── vLLM ────────────────────────────────────────────────────────

/// Worker-local behavior for first-class vLLM endpoints.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct VllmConfig {
    /// Wire API: `responses` (default) or `chat_completions`.
    #[serde(default)]
    pub api: nenjo_models::VllmApi,
    /// Request OpenAI-compatible SSE responses instead of one buffered response.
    #[serde(default = "default_true")]
    pub streaming: bool,
    /// Generation defaults applied when the Responses API is selected.
    /// Unspecified reasoning effort resolves to `max` in the vLLM adapter.
    #[serde(default)]
    pub responses: nenjo_models::ResponsesOptions,
}

impl Default for VllmConfig {
    fn default() -> Self {
        Self {
            api: nenjo_models::VllmApi::default(),
            streaming: true,
            responses: nenjo_models::ResponsesOptions::default(),
        }
    }
}

impl VllmConfig {
    /// Reject generation controls that the selected vLLM API cannot apply.
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.api == nenjo_models::VllmApi::Responses
                || self.responses == nenjo_models::ResponsesOptions::default(),
            "vLLM Responses generation controls require api = responses"
        );
        Ok(())
    }
}

// ── Browser (friendly-service browsing only) ───────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebConfig {
    /// Allow web tools to reach private/local hosts when explicitly listed in
    /// that tool's `allowed_hosts`.
    #[serde(default)]
    pub allow_private_hosts: bool,
}

// ── Web search ───────────────────────────────────────────────────

/// Backend used by the worker-native `search_web` tool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchProvider {
    /// Scrape DuckDuckGo's HTML search results.
    #[default]
    #[serde(rename = "duckduckgo", alias = "ddg")]
    DuckDuckGo,
    /// Use the Brave Search API.
    Brave,
    /// Use Parallel's Search API.
    Parallel,
}

/// Parallel Search API latency and quality preset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParallelSearchMode {
    /// Lowest-latency search.
    Turbo,
    /// High-quality search within a roughly one-second latency budget.
    #[default]
    Fast,
    /// Low-latency search optimized for a few strong queries.
    Basic,
    /// Highest-quality retrieval and compression.
    Advanced,
}

/// Parallel Search API configuration (`[web_search.parallel]` section).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallelSearchConfig {
    /// Parallel service origin. Nenjo appends `/v1/search`.
    #[serde(default = "default_parallel_search_base_url")]
    pub base_url: String,
    /// Parallel API key. Prefer the `PARALLEL_API_KEY` environment variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Search latency and quality preset.
    #[serde(default)]
    pub mode: ParallelSearchMode,
    /// Upper bound on total excerpt characters returned across results.
    #[serde(default = "default_parallel_search_max_chars_total")]
    pub max_chars_total: usize,
}

fn default_parallel_search_base_url() -> String {
    "https://api.parallel.ai".into()
}

fn default_parallel_search_max_chars_total() -> usize {
    16_000
}

impl Default for ParallelSearchConfig {
    fn default() -> Self {
        Self {
            base_url: default_parallel_search_base_url(),
            api_key: None,
            mode: ParallelSearchMode::Fast,
            max_chars_total: default_parallel_search_max_chars_total(),
        }
    }
}

/// Web search tool configuration (`[web_search]` section).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebSearchConfig {
    /// Enable `search_web` for web searches (default: true, uses DuckDuckGo)
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Search backend.
    #[serde(default)]
    pub provider: WebSearchProvider,
    /// Brave Search API key (required if provider is "brave")
    #[serde(default)]
    pub brave_api_key: Option<String>,
    /// Maximum results per search (1-10)
    #[serde(default = "default_web_search_max_results")]
    pub max_results: usize,
    /// Request timeout in seconds
    #[serde(default = "default_web_search_timeout_secs")]
    pub timeout_secs: u64,
    /// Parallel-specific settings, used when `provider = "parallel"`.
    #[serde(default)]
    pub parallel: ParallelSearchConfig,
}

fn default_web_search_max_results() -> usize {
    5
}

fn default_web_search_timeout_secs() -> u64 {
    15
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: WebSearchProvider::DuckDuckGo,
            brave_api_key: None,
            max_results: default_web_search_max_results(),
            timeout_secs: default_web_search_timeout_secs(),
            parallel: ParallelSearchConfig::default(),
        }
    }
}

// ── Web fetch ────────────────────────────────────────────────────

/// Backend used by the worker-native `fetch_web_page` tool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebFetchProvider {
    /// Fetch the target URL directly from the worker.
    #[default]
    Direct,
    /// Ask a Firecrawl deployment to scrape the target URL.
    Firecrawl,
}

/// Firecrawl scrape backend configuration (`[web_fetch.firecrawl]` section).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirecrawlConfig {
    /// Firecrawl service origin. Nenjo appends `/v2/scrape`.
    #[serde(default = "default_firecrawl_base_url")]
    pub base_url: String,
    /// Optional API key. Local deployments with authentication disabled do not need one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Exclude navigation, footers, and other non-primary page content.
    #[serde(default = "default_true")]
    pub only_main_content: bool,
    /// Maximum age of a cached scrape accepted by Firecrawl, in milliseconds.
    #[serde(default = "default_firecrawl_max_age_ms")]
    pub max_age_ms: u64,
}

fn default_firecrawl_base_url() -> String {
    "http://127.0.0.1:3002".into()
}

fn default_firecrawl_max_age_ms() -> u64 {
    3_600_000
}

impl Default for FirecrawlConfig {
    fn default() -> Self {
        Self {
            base_url: default_firecrawl_base_url(),
            api_key: None,
            only_main_content: true,
            max_age_ms: default_firecrawl_max_age_ms(),
        }
    }
}

/// Web fetch tool configuration (`[web_fetch]` section).
///
/// Fetches web pages and converts HTML to plain text for LLM consumption.
/// Host filtering: `allowed_hosts` controls which hosts are reachable (use `["*"]`
/// for all public hosts). `blocked_hosts` takes priority over `allowed_hosts`.
/// If `allowed_hosts` is missing or empty, it defaults to `["*"]`; private and local
/// addresses remain blocked unless separately enabled and explicitly allowlisted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebFetchConfig {
    /// Enable `fetch_web_page` for fetching web page content
    #[serde(default)]
    pub enabled: bool,
    /// Backend used to retrieve and extract page content.
    #[serde(default)]
    pub provider: WebFetchProvider,
    /// Allowed hosts for web fetch (exact/subdomain match; optional `:port`; `["*"]` = all public hosts)
    #[serde(default = "default_web_fetch_allowed_hosts")]
    pub allowed_hosts: Vec<String>,
    /// Blocked hosts (exact/subdomain match; optional `:port`; always takes priority over allowed_hosts)
    #[serde(default)]
    pub blocked_hosts: Vec<String>,
    /// Maximum response size in bytes (default: 500KB, plain text is much smaller than raw HTML)
    #[serde(default = "default_web_fetch_max_response_size")]
    pub max_response_size: usize,
    /// Request timeout in seconds (default: 30)
    #[serde(default = "default_web_fetch_timeout_secs")]
    pub timeout_secs: u64,
    /// Firecrawl-specific settings, used when `provider = "firecrawl"`.
    #[serde(default)]
    pub firecrawl: FirecrawlConfig,
}

fn default_web_fetch_max_response_size() -> usize {
    500_000 // 500KB
}

fn default_web_fetch_allowed_hosts() -> Vec<String> {
    vec!["*".into()]
}

fn default_web_fetch_timeout_secs() -> u64 {
    30
}

impl Default for WebFetchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: WebFetchProvider::Direct,
            allowed_hosts: default_web_fetch_allowed_hosts(),
            blocked_hosts: vec![],
            max_response_size: default_web_fetch_max_response_size(),
            timeout_secs: default_web_fetch_timeout_secs(),
            firecrawl: FirecrawlConfig::default(),
        }
    }
}

// ── HTTP request tool ───────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HttpRequestConfig {
    /// Enable `http_request` tool for API interactions
    #[serde(default)]
    pub enabled: bool,
    /// Allowed hosts for HTTP requests (exact/subdomain match; optional `:port`)
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Maximum response size in bytes (default: 1MB)
    #[serde(default = "default_http_max_response_size")]
    pub max_response_size: usize,
    /// Request timeout in seconds (default: 30)
    #[serde(default = "default_http_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_http_max_response_size() -> usize {
    1_000_000 // 1MB
}

fn default_http_timeout_secs() -> u64 {
    30
}

// ── Memory ───────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryConfig {
    #[serde(default = "default_memory_backend")]
    pub backend: String,
}

fn default_memory_backend() -> String {
    "markdown".into()
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            backend: default_memory_backend(),
        }
    }
}

// ── Sessions ───────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionConfig {
    /// Enable cleanup of file-backed terminal session data.
    #[serde(default = "default_true")]
    pub cleanup_enabled: bool,
    /// Retain terminal file-backed sessions for this many days before cleanup.
    #[serde(default = "default_session_retention_days")]
    pub retention_days: u64,
    /// Run cleanup once when the worker starts.
    #[serde(default = "default_true")]
    pub cleanup_on_startup: bool,
    /// Run periodic cleanup every N hours. Set to 0 to disable periodic cleanup.
    #[serde(default = "default_session_cleanup_interval_hours")]
    pub cleanup_interval_hours: u64,
    /// Cancel parked waiting or pending sessions after this many hours without resume.
    /// Set to 0 to disable parked-session expiry.
    #[serde(default = "default_session_parked_timeout_hours")]
    pub parked_timeout_hours: u64,
}

/// Worker-local task queue and concurrency controls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInboxConfig {
    /// Maximum manual and scheduled task executions running at once.
    #[serde(default = "default_task_inbox_concurrency")]
    pub max_concurrency: usize,
    /// Terminal inbox receipts retained for restart idempotency.
    #[serde(default = "default_task_inbox_terminal_receipts")]
    pub terminal_receipts: usize,
}

fn default_task_inbox_concurrency() -> usize {
    5
}

fn default_task_inbox_terminal_receipts() -> usize {
    1_000
}

impl Default for TaskInboxConfig {
    fn default() -> Self {
        Self {
            max_concurrency: default_task_inbox_concurrency(),
            terminal_receipts: default_task_inbox_terminal_receipts(),
        }
    }
}

fn default_session_retention_days() -> u64 {
    30
}

fn default_session_cleanup_interval_hours() -> u64 {
    24
}

fn default_session_parked_timeout_hours() -> u64 {
    24
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            cleanup_enabled: true,
            retention_days: default_session_retention_days(),
            cleanup_on_startup: true,
            cleanup_interval_hours: default_session_cleanup_interval_hours(),
            parked_timeout_hours: default_session_parked_timeout_hours(),
        }
    }
}

// ── Autonomy / Security ──────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutonomyConfig {
    pub workspace_only: bool,
    pub blocked_commands: Vec<String>,
    pub forbidden_paths: Vec<String>,
    pub max_actions_per_hour: u32,
    pub max_cost_per_day_cents: u32,

    /// Block high-risk shell commands even if not on the blocklist.
    #[serde(default = "default_true")]
    pub block_high_risk_commands: bool,
}

impl Default for AutonomyConfig {
    fn default() -> Self {
        Self {
            workspace_only: true,
            blocked_commands: vec![
                // Destructive / filesystem
                "rm".into(),
                "mkfs".into(),
                "dd".into(),
                // System power
                "shutdown".into(),
                "reboot".into(),
                "halt".into(),
                "poweroff".into(),
                // Privilege escalation
                "sudo".into(),
                "su".into(),
                // Permissions / user management
                "chown".into(),
                "chmod".into(),
                "useradd".into(),
                "userdel".into(),
                "usermod".into(),
                "passwd".into(),
                // Mount / unmount
                "mount".into(),
                "umount".into(),
                // Firewall
                "iptables".into(),
                "ufw".into(),
                "firewall-cmd".into(),
                // Network / data exfiltration
                "curl".into(),
                "wget".into(),
                "nc".into(),
                "ncat".into(),
                "netcat".into(),
                "scp".into(),
                "ssh".into(),
                "ftp".into(),
                "telnet".into(),
                // Process / service management
                "killall".into(),
                "kill".into(),
                "pkill".into(),
                "crontab".into(),
                "at".into(),
                "systemctl".into(),
                "service".into(),
            ],
            forbidden_paths: vec![
                "/etc".into(),
                "/root".into(),
                "/home".into(),
                "/usr".into(),
                "/bin".into(),
                "/sbin".into(),
                "/lib".into(),
                "/opt".into(),
                "/boot".into(),
                "/dev".into(),
                "/proc".into(),
                "/sys".into(),
                "/var".into(),
                "/tmp".into(),
                "~/.ssh".into(),
                "~/.gnupg".into(),
                "~/.aws".into(),
                "~/.config".into(),
            ],
            max_actions_per_hour: 1000,
            max_cost_per_day_cents: 500,
            block_high_risk_commands: true,
        }
    }
}

// ── Reliability / supervision ────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReliabilityConfig {
    /// Total HTTP attempt deadline in seconds; omitted preserves provider defaults, zero disables.
    #[serde(default)]
    pub request_timeout_secs: Option<u64>,
    /// Maximum idle time between HTTP reads; omitted preserves provider defaults, zero disables.
    #[serde(default)]
    pub read_timeout_secs: Option<u64>,
    /// Connection establishment deadline; omitted uses ten seconds, zero disables.
    #[serde(default)]
    pub connect_timeout_secs: Option<u64>,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_backoff_ms")]
    pub backoff_ms: u64,
    #[serde(default)]
    pub fallback_providers: Vec<String>,
    #[serde(default)]
    pub model_fallbacks: std::collections::HashMap<String, Vec<String>>,
}

fn default_max_retries() -> u32 {
    2
}

fn default_backoff_ms() -> u64 {
    500
}

impl Default for ReliabilityConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: None,
            read_timeout_secs: None,
            connect_timeout_secs: None,
            max_retries: default_max_retries(),
            backoff_ms: default_backoff_ms(),
            fallback_providers: Vec::new(),
            model_fallbacks: std::collections::HashMap::new(),
        }
    }
}

// ── Routine execution ───────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RoutineConfig {
    #[serde(default = "default_gate_max_retries")]
    pub default_gate_max_retries: u32,
    #[serde(default = "max_gate_max_retries")]
    pub max_gate_max_retries: u32,
}

fn default_gate_max_retries() -> u32 {
    3
}

fn max_gate_max_retries() -> u32 {
    10
}

impl RoutineConfig {
    pub fn execution_config(self) -> Result<nenjo::routines::RoutineExecutionConfig> {
        nenjo::routines::RoutineExecutionConfig::new(
            nenjo::routines::GateRetryLimit::new(self.default_gate_max_retries),
            nenjo::routines::GateRetryLimit::new(self.max_gate_max_retries),
        )
        .map_err(Into::into)
    }
}

impl Default for RoutineConfig {
    fn default() -> Self {
        Self {
            default_gate_max_retries: default_gate_max_retries(),
            max_gate_max_retries: max_gate_max_retries(),
        }
    }
}

// ── PDF document processing ──────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfConfig {
    /// Maximum accepted pages per PDF. The hard configuration ceiling is 200.
    #[serde(default = "default_pdf_max_pages")]
    pub max_pages: usize,
    /// Maximum number of blocking page-render workers used for one PDF.
    #[serde(default = "default_pdf_render_concurrency")]
    pub render_concurrency: usize,
    /// Waiting render partitions across all PDFs in the worker.
    #[serde(default = "default_pdf_render_max_queued")]
    pub render_max_queued: usize,
    #[serde(default = "default_pdf_render_queue_timeout_secs")]
    pub render_queue_timeout_secs: u64,
    /// Pages sent together to an assigned image-analysis model.
    #[serde(default = "default_pdf_vision_batch_pages")]
    pub vision_batch_pages: usize,
    /// Pixel length of each rendered page's longest edge.
    #[serde(default = "default_pdf_render_max_edge")]
    pub render_max_edge: u16,
    /// Aggregate decoded pixel budget across all rendered pages.
    #[serde(default = "default_pdf_max_total_pixels")]
    pub max_total_pixels: u64,
    /// Aggregate encoded PNG byte budget across all rendered pages.
    #[serde(default = "default_pdf_max_rendered_bytes")]
    pub max_rendered_bytes: u64,
}

fn default_pdf_max_pages() -> usize {
    50
}

fn default_pdf_render_max_queued() -> usize {
    64
}
fn default_pdf_render_queue_timeout_secs() -> u64 {
    300
}

fn default_pdf_render_concurrency() -> usize {
    4
}

fn default_pdf_vision_batch_pages() -> usize {
    4
}

fn default_pdf_render_max_edge() -> u16 {
    1_600
}

fn default_pdf_max_total_pixels() -> u64 {
    100_000_000
}

fn default_pdf_max_rendered_bytes() -> u64 {
    128 * 1024 * 1024
}

impl PdfConfig {
    fn validate(&self) -> Result<()> {
        if !(1..=200).contains(&self.max_pages) {
            anyhow::bail!("pdf.max_pages must be between 1 and 200");
        }
        if self.render_max_queued > 4096 || !(1..=86400).contains(&self.render_queue_timeout_secs) {
            anyhow::bail!(
                "pdf render queue must have at most 4096 entries and a deadline between 1 and 86400 seconds"
            );
        }
        if !(1..=16).contains(&self.render_concurrency) {
            anyhow::bail!("pdf.render_concurrency must be between 1 and 16");
        }
        if !(1..=50).contains(&self.vision_batch_pages) {
            anyhow::bail!("pdf.vision_batch_pages must be between 1 and 50");
        }
        if !(256..=4_096).contains(&self.render_max_edge) {
            anyhow::bail!("pdf.render_max_edge must be between 256 and 4096");
        }
        if self.max_total_pixels == 0 {
            anyhow::bail!("pdf.max_total_pixels must be greater than zero");
        }
        if self.max_rendered_bytes == 0 {
            anyhow::bail!("pdf.max_rendered_bytes must be greater than zero");
        }
        Ok(())
    }
}

impl Default for PdfConfig {
    fn default() -> Self {
        Self {
            max_pages: default_pdf_max_pages(),
            render_concurrency: default_pdf_render_concurrency(),
            render_max_queued: default_pdf_render_max_queued(),
            render_queue_timeout_secs: default_pdf_render_queue_timeout_secs(),
            vision_batch_pages: default_pdf_vision_batch_pages(),
            render_max_edge: default_pdf_render_max_edge(),
            max_total_pixels: default_pdf_max_total_pixels(),
            max_rendered_bytes: default_pdf_max_rendered_bytes(),
        }
    }
}

// ── Security Config ─────────────────────────────────────────────────

/// Security configuration for sandboxing and audit logging
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SecurityConfig {
    /// Secure event bus policy.
    #[serde(default)]
    pub secure_bus: SecureBusConfig,

    /// Sandbox configuration
    #[serde(default)]
    pub sandbox: SandboxConfig,

    /// Audit logging configuration
    #[serde(default)]
    pub audit: AuditConfig,
}

/// Secure event bus policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecureBusConfig {
    /// Require sensitive inbound commands to include encrypted payload fields.
    #[serde(default = "default_true")]
    pub require_secured_commands: bool,
}

impl Default for SecureBusConfig {
    fn default() -> Self {
        Self {
            require_secured_commands: true,
        }
    }
}

/// Sandbox configuration for OS-level isolation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxConfig {
    /// Enable sandboxing (None = auto-detect, Some = explicit)
    #[serde(default)]
    pub enabled: Option<bool>,

    /// Sandbox backend to use
    #[serde(default)]
    pub backend: SandboxBackend,

    /// Custom Firejail arguments (when backend = firejail)
    #[serde(default)]
    pub firejail_args: Vec<String>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: None, // Auto-detect
            backend: SandboxBackend::Auto,
            firejail_args: Vec::new(),
        }
    }
}

/// Sandbox backend selection
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SandboxBackend {
    /// Auto-detect best available (default)
    #[default]
    Auto,
    /// Landlock (Linux kernel LSM, native)
    Landlock,
    /// Firejail (user-space sandbox)
    Firejail,
    /// Bubblewrap (user namespaces)
    Bubblewrap,
    /// Docker container isolation
    Docker,
    /// No sandboxing (application-layer only)
    None,
}

/// Audit logging configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditConfig {
    /// Enable audit logging
    #[serde(default = "default_audit_enabled")]
    pub enabled: bool,

    /// Path to audit log file (relative to nenjo dir)
    #[serde(default = "default_audit_log_path")]
    pub log_path: String,

    /// Maximum log size in MB before rotation
    #[serde(default = "default_audit_max_size_mb")]
    pub max_size_mb: u32,

    /// Sign events with HMAC for tamper evidence
    #[serde(default)]
    pub sign_events: bool,
}

fn default_audit_enabled() -> bool {
    true
}

fn default_audit_log_path() -> String {
    "audit.log".to_string()
}

fn default_audit_max_size_mb() -> u32 {
    100
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            enabled: default_audit_enabled(),
            log_path: default_audit_log_path(),
            max_size_mb: default_audit_max_size_mb(),
            sign_events: false,
        }
    }
}

// ── Skills config ─────────────────────────────────────────────────

// ── Git configuration ───────────────────────────────────────────

/// Git identity and signing configuration (`[git]` section).
///
/// ```toml
/// [git]
/// user_name = "neni-nenjo"
/// user_email = "gitops@boonlabs.co"
/// signing_key = "~/.ssh/id_ed25519.pub"
/// ```
///
/// The signing key path supports `~` expansion. When set, all agent commits
/// are signed with SSH and will show as "Verified" on GitHub (provided the
/// public key is added to the GitHub account's SSH signing keys).
///
/// Environment variable overrides: `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`,
/// `GIT_SIGNING_KEY`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GitConfig {
    /// Git author/committer name (e.g. "neni-nenjo")
    #[serde(default)]
    pub user_name: Option<String>,
    /// Git author/committer email (e.g. "gitops@boonlabs.co")
    #[serde(default)]
    pub user_email: Option<String>,
    /// Path to SSH signing key (e.g. "~/.ssh/id_ed25519.pub").
    /// When set, commits are signed with SSH (`gpg.format = ssh`).
    #[serde(default)]
    pub signing_key: Option<String>,
}

// ── Git credential helper setup ──────────────────────────────────

/// Write an isolated git config for all worker git operations.
///
/// Sets `GIT_CONFIG_GLOBAL` in the process environment so every git command
/// run by the worker (and any subprocess that inherits the env) uses
/// `~/.nenjo/gitconfig` instead of `~/.gitconfig`.  This prevents system
/// credential helpers (e.g. osxkeychain) from interfering.
///
/// The only required user configuration is the `GITHUB_TOKEN` environment
/// variable — no `gh` CLI installation or manual auth steps needed.
///
/// **Step A** — Write `~/.nenjo/git-credential-helper.sh`.
/// **Step B** — Write `~/.nenjo/gitconfig` pointing at the helper.
/// **Step C** — Set `GIT_CONFIG_GLOBAL=~/.nenjo/gitconfig` in the process env.
fn setup_git_credential_helper(home: &Path, git_config: &GitConfig) {
    // If GITHUB_TOKEN is not set, skip the entire git setup so the system's
    // native git credentials (e.g. osxkeychain, credential-manager) are used.
    let has_github_token = std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .is_some();

    if !has_github_token {
        tracing::debug!("GITHUB_TOKEN not set — using system git credentials");

        // Still set identity env vars if configured, so they survive env_clear()
        // in the tools. The gitconfig and credential helper are skipped.
        let git_name = git_config.user_name.as_deref().unwrap_or("");
        let git_email = git_config.user_email.as_deref().unwrap_or("");
        #[allow(unsafe_code)]
        unsafe {
            if !git_name.is_empty() {
                std::env::set_var("GIT_AUTHOR_NAME", git_name);
                std::env::set_var("GIT_COMMITTER_NAME", git_name);
            }
            if !git_email.is_empty() {
                std::env::set_var("GIT_AUTHOR_EMAIL", git_email);
                std::env::set_var("GIT_COMMITTER_EMAIL", git_email);
            }
        }
        return;
    }

    let nenjo_dir = home.join(".nenjo");
    let nenjo_gitconfig = nenjo_dir.join("gitconfig");
    let helper_script = nenjo_dir.join("git-credential-helper.sh");

    // Step A: write the credential helper script
    //
    // Git calls credential helpers with a single argument ("get", "store", or
    // "erase"). We only need to handle "get" — output the token as a
    // username/password pair and exit 0 for all other invocations.
    let script = r#"#!/bin/sh
# Nenjo git credential helper — reads GITHUB_TOKEN from the environment.
# Git calls this script with one argument: get | store | erase
case "$1" in
  get)
    echo "username=x-access-token"
    echo "password=${GITHUB_TOKEN}"
    ;;
esac
"#;

    if let Err(e) = fs::write(&helper_script, script) {
        tracing::warn!(error = %e, path = %helper_script.display(), "Failed to write git credential helper script");
    } else {
        // Make executable (unix only — Windows is unsupported for now)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = fs::set_permissions(&helper_script, fs::Permissions::from_mode(0o755)) {
                tracing::warn!(error = %e, "Failed to chmod git credential helper script");
            }
        }
        tracing::debug!(path = %helper_script.display(), "Git credential helper script written");
    }

    // Step B: write ~/.nenjo/gitconfig
    // Priority: env var > config.toml > empty
    let git_name = std::env::var("GIT_AUTHOR_NAME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| git_config.user_name.clone())
        .unwrap_or_default();
    let git_email = std::env::var("GIT_AUTHOR_EMAIL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| git_config.user_email.clone())
        .unwrap_or_default();
    let signing_key = std::env::var("GIT_SIGNING_KEY")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| git_config.signing_key.clone())
        .map(|k| {
            // Expand ~ to home directory
            if let Some(rest) = k.strip_prefix("~/") {
                home.join(rest).to_string_lossy().to_string()
            } else {
                k
            }
        });
    let helper_path = helper_script.to_string_lossy();

    // Include the user's own gitconfig so signing, aliases, and other
    // personal settings carry through. The nenjo-specific sections below
    // (credential helper, user identity) take precedence over included values
    // because they appear after the [include].
    //
    // Skip the include if the user's gitconfig references the nenjo gitconfig
    // (e.g. a stale `includeIf` from a previous version), which would cause
    // a circular include loop (fatal: exceeded maximum include depth).
    let user_gitconfig = home.join(".gitconfig");
    let include_user_gitconfig = user_gitconfig.exists()
        && !fs::read_to_string(&user_gitconfig)
            .unwrap_or_default()
            .contains(".nenjo/gitconfig");

    let user_gitconfig_path = user_gitconfig.to_string_lossy();

    let mut contents = if include_user_gitconfig {
        format!(
            r#"[include]
    path = {user_gitconfig_path}
[credential "https://github.com"]
    helper = {helper_path}
[user]
    name = {git_name}
    email = {git_email}
"#
        )
    } else {
        if user_gitconfig.exists() {
            tracing::warn!(
                "Skipping include of ~/.gitconfig — references .nenjo/gitconfig (circular include)"
            );
        }
        format!(
            r#"[credential "https://github.com"]
    helper = {helper_path}
[user]
    name = {git_name}
    email = {git_email}
"#
        )
    };

    if let Some(ref key) = signing_key {
        contents.push_str(&format!(
            r#"    signingkey = {key}
[commit]
    gpgsign = true
[tag]
    gpgsign = true
[gpg]
    format = ssh
"#
        ));
        tracing::info!(signing_key = %key, "Git commit signing enabled (SSH)");
    }

    if let Err(e) = fs::write(&nenjo_gitconfig, &contents) {
        tracing::warn!(error = %e, path = %nenjo_gitconfig.display(), "Failed to write ~/.nenjo/gitconfig");
    }

    // Step C: set GIT_CONFIG_GLOBAL so all git commands in this process (and
    // any subprocess that inherits the environment)
    // use our isolated config instead of ~/.gitconfig.
    //
    // Also set GIT_CONFIG_NOSYSTEM=1 so git ignores the system-level gitconfig
    // (e.g. /etc/gitconfig or the Xcode CLT git config on macOS), which often
    // sets `credential.helper = osxkeychain`. Without this, osxkeychain is
    // called first and may return stale credentials, overriding our helper.
    //
    // SAFETY: called once at startup before any threads are spawned.
    // Also set GIT_AUTHOR_*/GIT_COMMITTER_* env vars so they survive
    // env_clear() in the git and shell tools (they're on the safe list).
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", &nenjo_gitconfig);
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        if !git_name.is_empty() {
            std::env::set_var("GIT_AUTHOR_NAME", &git_name);
            std::env::set_var("GIT_COMMITTER_NAME", &git_name);
        }
        if !git_email.is_empty() {
            std::env::set_var("GIT_AUTHOR_EMAIL", &git_email);
            std::env::set_var("GIT_COMMITTER_EMAIL", &git_email);
        }
    }
}

// ── Config impl ──────────────────────────────────────────────────

impl Default for Config {
    fn default() -> Self {
        let home =
            UserDirs::new().map_or_else(|| PathBuf::from("."), |u| u.home_dir().to_path_buf());
        let nenjo_dir = home.join(".nenjo");

        Self {
            config_dir: nenjo_dir.clone(),
            workspace_dir: nenjo_dir.join("workspace"),
            state_dir: nenjo_dir.join("state"),
            manifests_dir: nenjo_dir.join("manifests"),
            model_provider_api_keys: HashMap::new(),
            media_providers: Vec::new(),
            api_key: String::new(),
            backend_api_url: None,
            nats_url: None,
            autonomy: AutonomyConfig::default(),
            reliability: ReliabilityConfig::default(),
            model_runtime: ModelRuntimeConfig::default(),
            execution: ExecutionConfig::default(),
            shell: ShellConfig::default(),
            routines: RoutineConfig::default(),
            vllm: VllmConfig::default(),
            pdf: PdfConfig::default(),
            security: SecurityConfig::default(),
            agent: AgentConfig::default(),
            memory: MemoryConfig::default(),
            sessions: SessionConfig::default(),
            task_inbox: TaskInboxConfig::default(),
            web: WebConfig::default(),
            http_request: HttpRequestConfig::default(),
            web_search: WebSearchConfig::default(),
            web_fetch: WebFetchConfig::default(),
            git: GitConfig::default(),
            capabilities: Vec::new(),
            harness_name: None,
            harness_labels: Vec::new(),
        }
    }
}

impl Config {
    pub fn new_for_dir(nenjo_dir: PathBuf) -> Self {
        Self {
            config_dir: nenjo_dir.clone(),
            workspace_dir: nenjo_dir.join("workspace"),
            state_dir: nenjo_dir.join("state"),
            manifests_dir: nenjo_dir.join("manifests"),
            ..Self::default()
        }
    }

    /// Resolved backend API URL (falls back to production default).
    pub fn backend_api_url(&self) -> &str {
        self.backend_api_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_BACKEND_API_URL)
    }

    /// Resolved NATS URL (falls back to production default).
    pub fn nats_url(&self) -> &str {
        self.nats_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_NATS_URL)
    }

    /// Explicitly configured NATS URL, if one was provided in config/env/CLI.
    pub fn configured_nats_url(&self) -> Option<&str> {
        self.nats_url.as_deref().filter(|s| !s.is_empty())
    }

    pub fn load_or_init(nenjo_dir_override: Option<&str>) -> Result<Self> {
        let home = UserDirs::new()
            .map(|u| u.home_dir().to_path_buf())
            .context("Could not find home directory")?;
        let nenjo_dir = match nenjo_dir_override {
            Some(dir) => PathBuf::from(dir),
            None => home.join(".nenjo"),
        };
        let config_path = nenjo_dir.join("config.toml");

        fs::create_dir_all(&nenjo_dir).context("Failed to create nenjo directory")?;
        fs::create_dir_all(nenjo_dir.join("workspace"))
            .context("Failed to create workspace directory")?;
        fs::create_dir_all(nenjo_dir.join("state")).context("Failed to create state directory")?;
        fs::create_dir_all(nenjo_dir.join("manifests"))
            .context("Failed to create manifests directory")?;

        let mut config = if config_path.exists() {
            let contents =
                fs::read_to_string(&config_path).context("Failed to read config file")?;
            let mut config: Config =
                toml::from_str(&contents).context("Failed to parse config file")?;
            // Set computed paths that are skipped during serialization
            config.config_dir = nenjo_dir.clone();
            config.workspace_dir = nenjo_dir.join("workspace");
            config.state_dir = nenjo_dir.join("state");
            config.manifests_dir = nenjo_dir.join("manifests");
            config
        } else {
            let config = Config::new_for_dir(nenjo_dir.clone());
            config.save()?;
            config
        };

        config.apply_env_overrides()?;
        config.validate()?;

        // Configure git credentials, identity, and signing.
        // Must happen after config is loaded so [git] values are available.
        setup_git_credential_helper(&home, &config.git);

        Ok(config)
    }

    /// Apply environment variable overrides to config.
    ///
    /// Environment variables take precedence over values from config.toml.
    /// For model provider API keys, each provider has one or more candidate
    /// env vars (e.g. `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`). The first
    /// non-empty match wins and is inserted into `model_provider_api_keys`,
    /// overriding any value from the config file.
    pub fn apply_env_overrides(&mut self) -> Result<()> {
        if let Ok(val) = std::env::var("NENJO_API_URL") {
            let val = val.trim().to_string();
            if !val.is_empty() {
                self.backend_api_url = Some(val);
            }
        }

        if let Ok(val) = std::env::var("NENJO_API_KEY") {
            let val = val.trim().to_string();
            if !val.is_empty() {
                self.api_key = val;
            }
        }

        if let Ok(val) = std::env::var("NATS_URL") {
            let val = val.trim().to_string();
            if !val.is_empty() {
                self.nats_url = Some(val);
            }
        }

        if let Ok(val) = std::env::var("FIRECRAWL_BASE_URL") {
            let val = val.trim().to_string();
            if !val.is_empty() {
                self.web_fetch.firecrawl.base_url = val;
            }
        }

        if let Ok(val) = std::env::var("FIRECRAWL_API_KEY") {
            let val = val.trim().to_string();
            if !val.is_empty() {
                self.web_fetch.firecrawl.api_key = Some(val);
            }
        }

        if let Ok(val) = std::env::var("PARALLEL_BASE_URL") {
            let val = val.trim().to_string();
            if !val.is_empty() {
                self.web_search.parallel.base_url = val;
            }
        }

        if let Ok(val) = std::env::var("PARALLEL_API_KEY") {
            let val = val.trim().to_string();
            if !val.is_empty() {
                self.web_search.parallel.api_key = Some(val);
            }
        }

        // ── Model provider API key overrides ─────────────────
        let provider_vars = crate::providers::provider_env_vars();
        for (provider, env_var_candidates) in &provider_vars {
            for env_var in env_var_candidates {
                if let Ok(val) = std::env::var(env_var) {
                    let val = val.trim().to_string();
                    if !val.is_empty() {
                        self.model_provider_api_keys.insert(provider.clone(), val);
                        break; // first non-empty candidate wins
                    }
                }
            }
        }

        for (name, target) in [
            (
                "NENJO_RELIABILITY_REQUEST_TIMEOUT_SECS",
                &mut self.reliability.request_timeout_secs,
            ),
            (
                "NENJO_RELIABILITY_READ_TIMEOUT_SECS",
                &mut self.reliability.read_timeout_secs,
            ),
            (
                "NENJO_RELIABILITY_CONNECT_TIMEOUT_SECS",
                &mut self.reliability.connect_timeout_secs,
            ),
        ] {
            if let Ok(value) = std::env::var(name) {
                *target =
                    Some(value.trim().parse().with_context(|| {
                        format!("Invalid {name}: expected nonnegative seconds")
                    })?);
            }
        }

        apply_numeric_env("NENJO_PDF_MAX_PAGES", &mut self.pdf.max_pages)?;
        apply_numeric_env(
            "NENJO_ROUTINES_DEFAULT_GATE_MAX_RETRIES",
            &mut self.routines.default_gate_max_retries,
        )?;
        apply_numeric_env(
            "NENJO_ROUTINES_MAX_GATE_MAX_RETRIES",
            &mut self.routines.max_gate_max_retries,
        )?;
        apply_numeric_env(
            "NENJO_PDF_RENDER_CONCURRENCY",
            &mut self.pdf.render_concurrency,
        )?;
        apply_numeric_env(
            "NENJO_PDF_VISION_BATCH_PAGES",
            &mut self.pdf.vision_batch_pages,
        )?;
        apply_numeric_env("NENJO_PDF_RENDER_MAX_EDGE", &mut self.pdf.render_max_edge)?;
        apply_numeric_env("NENJO_PDF_MAX_TOTAL_PIXELS", &mut self.pdf.max_total_pixels)?;
        apply_numeric_env(
            "NENJO_PDF_MAX_RENDERED_BYTES",
            &mut self.pdf.max_rendered_bytes,
        )?;
        apply_numeric_env(
            "NENJO_MODEL_MAX_CONCURRENT_REQUESTS",
            &mut self.model_runtime.max_concurrent_requests,
        )?;
        apply_numeric_env(
            "NENJO_AGENT_MAX_DELEGATION_DEPTH",
            &mut self.agent.max_delegation_depth,
        )?;
        apply_numeric_env(
            "NENJO_AGENT_MAX_ACTIVE_NESTED_RUNS",
            &mut self.agent.max_active_nested_runs,
        )?;
        apply_numeric_env(
            "NENJO_AGENT_MAX_SUB_AGENTS_PER_SPAWN",
            &mut self.agent.max_sub_agents_per_spawn,
        )?;
        apply_numeric_env(
            "NENJO_MODEL_MAX_QUEUED_REQUESTS",
            &mut self.model_runtime.max_queued_requests,
        )?;
        apply_numeric_env(
            "NENJO_MODEL_QUEUE_TIMEOUT_SECS",
            &mut self.model_runtime.queue_timeout_secs,
        )?;
        apply_numeric_env(
            "NENJO_EXECUTION_MAX_ACTIVE_ROOTS",
            &mut self.execution.max_active_roots,
        )?;
        apply_numeric_env(
            "NENJO_EXECUTION_MAX_QUEUED_ROOTS",
            &mut self.execution.max_queued_roots,
        )?;
        apply_numeric_env(
            "NENJO_EXECUTION_QUEUE_TIMEOUT_SECS",
            &mut self.execution.queue_timeout_secs,
        )?;
        apply_numeric_env(
            "NENJO_AGENT_MAX_ACTIVE_DESCENDANTS",
            &mut self.agent.max_active_descendants,
        )?;
        apply_numeric_env(
            "NENJO_AGENT_MAX_PENDING_NESTED_RUNS",
            &mut self.agent.max_pending_nested_runs,
        )?;
        apply_numeric_env(
            "NENJO_AGENT_NESTED_QUEUE_TIMEOUT_SECS",
            &mut self.agent.nested_queue_timeout_secs,
        )?;
        apply_numeric_env(
            "NENJO_PDF_RENDER_MAX_QUEUED",
            &mut self.pdf.render_max_queued,
        )?;
        apply_numeric_env(
            "NENJO_PDF_RENDER_QUEUE_TIMEOUT_SECS",
            &mut self.pdf.render_queue_timeout_secs,
        )?;
        apply_bool_env("NENJO_VLLM_STREAMING", &mut self.vllm.streaming)?;
        if let Ok(api) = std::env::var("NENJO_VLLM_API") {
            self.vllm.api =
                serde_json::from_value(serde_json::Value::String(api)).map_err(|error| {
                    anyhow::anyhow!("NENJO_VLLM_API must be chat_completions or responses: {error}")
                })?;
        }
        if let Ok(effort) = std::env::var("NENJO_VLLM_REASONING_EFFORT") {
            self.vllm.responses.reasoning_effort = Some(
                serde_json::from_value(serde_json::Value::String(effort))
                    .context("invalid NENJO_VLLM_REASONING_EFFORT")?,
            );
        }
        if let Ok(limit) = std::env::var("NENJO_VLLM_MAX_OUTPUT_TOKENS") {
            self.vllm.responses.max_output_tokens = Some(
                limit
                    .parse()
                    .context("NENJO_VLLM_MAX_OUTPUT_TOKENS must be a positive integer")?,
            );
        }
        Ok(())
    }

    /// Write the config to `{config_dir}/config.toml`.
    pub fn save(&self) -> Result<()> {
        if self.config_dir.as_os_str().is_empty() {
            return Ok(()); // no config dir set (e.g. tests)
        }
        let path = self.config_dir.join("config.toml");
        let toml = toml::to_string_pretty(self).context("Failed to serialize config")?;
        fs::write(&path, toml)
            .with_context(|| format!("Failed to write config to {}", path.display()))?;
        Ok(())
    }

    /// Validate that required fields are present.
    pub fn validate(&self) -> Result<()> {
        if self.api_key.is_empty() {
            anyhow::bail!(
                "NENJO_API_KEY is required. Set it via --api-key, NENJO_API_KEY env var, or api_key in ~/.nenjo/config.toml"
            );
        }
        self.validate_media_providers()?;
        self.vllm.validate()?;
        self.model_runtime.validate()?;
        self.execution.validate()?;
        self.shell.validate()?;
        if !(1..=64).contains(&self.model_runtime.max_concurrent_requests) {
            anyhow::bail!("model_runtime.max_concurrent_requests must be between 1 and 64");
        }
        if !(1..=64).contains(&self.agent.max_active_descendants)
            || self.agent.max_pending_nested_runs > 4096
            || !(1..=86400).contains(&self.agent.nested_queue_timeout_secs)
        {
            anyhow::bail!(
                "agent descendant concurrency must be 1..=64, pending capacity <=4096, and queue deadline 1..=86400 seconds"
            );
        }
        if self.agent.max_delegation_depth > 16 {
            anyhow::bail!("agent.max_delegation_depth must be between 0 and 16");
        }
        if !(1..=64).contains(&self.agent.max_active_nested_runs) {
            anyhow::bail!("agent.max_active_nested_runs must be between 1 and 64");
        }
        let child_capacity = self.agent.max_active_nested_runs + self.agent.max_pending_nested_runs;
        if !(1..=64).contains(&self.agent.max_sub_agents_per_spawn)
            || self.agent.max_sub_agents_per_spawn > child_capacity
        {
            anyhow::bail!(
                "agent.max_sub_agents_per_spawn must be 1..=64 and fit active plus pending child capacity"
            );
        }
        self.pdf.validate()?;
        self.routines.execution_config()?;
        Ok(())
    }

    fn validate_media_providers(&self) -> Result<()> {
        let mut provider_slugs = std::collections::HashSet::new();
        for provider in &self.media_providers {
            if provider.capabilities.is_empty() {
                anyhow::bail!(
                    "media provider '{}' must declare at least one capability",
                    provider.slug
                );
            }
            if !provider_slugs.insert(provider.slug.clone()) {
                anyhow::bail!("duplicate media provider slug '{}'", provider.slug);
            }
        }

        Ok(())
    }

    pub fn can_run_routine(&self) -> bool {
        !self.model_provider_api_keys.is_empty()
    }
}

fn apply_numeric_env<T>(name: &str, target: &mut T) -> Result<()>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let Ok(raw) = std::env::var(name) else {
        return Ok(());
    };
    *target = raw
        .trim()
        .parse()
        .map_err(|error: T::Err| anyhow::anyhow!("{name} must be a valid integer: {error}"))?;
    Ok(())
}

fn apply_bool_env(name: &str, target: &mut bool) -> Result<()> {
    let Ok(raw) = std::env::var(name) else {
        return Ok(());
    };
    *target = match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => anyhow::bail!("{name} must be a boolean (true/false, 1/0, yes/no, or on/off)"),
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AgentConfig, Config, MediaProviderConfig, ModelRuntimeConfig, ParallelSearchMode,
        PdfConfig, RoutineConfig, SecureBusConfig, SecurityConfig, SessionConfig, VllmConfig,
        WebFetchProvider, WebSearchProvider,
    };
    use nenjo::Slug;
    use nenjo_models::MediaOperation;

    #[test]
    fn secure_bus_config_requires_secured_commands_by_default() {
        let config = SecureBusConfig::default();

        assert!(config.require_secured_commands);
    }

    #[test]
    fn pdf_config_has_bounded_operational_defaults() {
        let config = PdfConfig::default();

        assert_eq!(config.max_pages, 50);
        assert_eq!(config.render_concurrency, 4);
        assert_eq!(config.vision_batch_pages, 4);
        assert_eq!(config.render_max_edge, 1_600);
        config.validate().unwrap();
    }

    #[test]
    fn routine_retry_config_deserializes_independently_from_provider_reliability() {
        let config: Config = toml::from_str(
            r#"
api_key = "test"

[model_provider_api_keys]

[routines]
default_gate_max_retries = 4
max_gate_max_retries = 7
"#,
        )
        .unwrap();

        let execution = config.routines.execution_config().unwrap();
        assert_eq!(execution.default_gate_max_retries.get(), 4);
        assert_eq!(execution.max_gate_max_retries.get(), 7);
    }

    #[test]
    fn routine_retry_config_rejects_default_above_ceiling() {
        let config = RoutineConfig {
            default_gate_max_retries: 8,
            max_gate_max_retries: 7,
        };

        assert!(config.execution_config().is_err());
    }

    #[test]
    fn vllm_defaults_to_responses_with_streaming_and_preserves_explicit_api_selection() {
        assert!(VllmConfig::default().streaming);
        assert_eq!(VllmConfig::default().api, nenjo_models::VllmApi::Responses);

        let config: Config = toml::from_str(
            r#"
api_key = "test"

[model_provider_api_keys]

[vllm]
streaming = false
[vllm.responses]
reasoning_effort = "low"
max_output_tokens = 4096
"#,
        )
        .unwrap();

        assert!(!config.vllm.streaming);
        assert_eq!(config.vllm.api, nenjo_models::VllmApi::Responses);
        assert_eq!(
            config.vllm.responses.reasoning_effort,
            Some(nenjo_models::ReasoningEffort::Low)
        );
        assert_eq!(config.vllm.responses.max_output_tokens.unwrap().get(), 4096);
        assert!(toml::from_str::<VllmConfig>("[responses]\nmax_output_tokens = 0").is_err());
        assert!(toml::from_str::<VllmConfig>("api = 'unknown'").is_err());
        config.vllm.validate().unwrap();
        let mut incompatible = config.vllm;
        incompatible.api = nenjo_models::VllmApi::ChatCompletions;
        assert!(incompatible.validate().is_err());
        VllmConfig::default().validate().unwrap();
        let explicit: VllmConfig = toml::from_str("api = 'chat_completions'").unwrap();
        assert_eq!(explicit.api, nenjo_models::VllmApi::ChatCompletions);
        explicit.validate().unwrap();
    }

    #[test]
    fn model_runtime_defaults_to_six_physical_provider_requests() {
        assert_eq!(ModelRuntimeConfig::default().max_concurrent_requests, 6);

        let config = Config {
            api_key: "test".into(),
            model_runtime: ModelRuntimeConfig {
                max_concurrent_requests: 0,
                ..ModelRuntimeConfig::default()
            },
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn nested_run_limits_are_bounded_and_consistent() {
        let defaults = Config::default();
        assert_eq!(defaults.agent.max_active_nested_runs, 3);
        assert_eq!(defaults.agent.max_sub_agents_per_spawn, 3);

        let too_wide = Config {
            api_key: "test".into(),
            agent: AgentConfig {
                max_active_nested_runs: 2,
                max_pending_nested_runs: 0,
                max_sub_agents_per_spawn: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(too_wide.validate().is_err());
        let mut queued_batch = too_wide;
        queued_batch.agent.max_pending_nested_runs = 1;
        assert!(queued_batch.validate().is_ok());
    }

    #[test]
    fn web_fetch_config_selects_local_firecrawl() {
        let config: Config = toml::from_str(
            r#"
api_key = "test"

[model_provider_api_keys]

[web_fetch]
provider = "firecrawl"
timeout_secs = 45

[web_fetch.firecrawl]
base_url = "http://127.0.0.1:3002"
only_main_content = true
max_age_ms = 3600000
"#,
        )
        .unwrap();

        assert_eq!(config.web_fetch.provider, WebFetchProvider::Firecrawl);
        assert_eq!(config.web_fetch.allowed_hosts, vec!["*"]);
        assert_eq!(config.web_fetch.firecrawl.base_url, "http://127.0.0.1:3002");
        assert_eq!(config.web_fetch.firecrawl.api_key, None);
        assert!(config.web_fetch.firecrawl.only_main_content);
        assert_eq!(config.web_fetch.firecrawl.max_age_ms, 3_600_000);
        assert_eq!(config.web_fetch.timeout_secs, 45);
    }

    #[test]
    fn web_search_config_selects_parallel_fast_mode() {
        let config: Config = toml::from_str(
            r#"
api_key = "test"

[model_provider_api_keys]

[web_search]
provider = "parallel"
max_results = 8
timeout_secs = 10

[web_search.parallel]
base_url = "https://api.parallel.ai"
mode = "fast"
max_chars_total = 12000
"#,
        )
        .unwrap();

        assert_eq!(config.web_search.provider, WebSearchProvider::Parallel);
        assert_eq!(config.web_search.parallel.mode, ParallelSearchMode::Fast);
        assert_eq!(config.web_search.parallel.api_key, None);
        assert_eq!(config.web_search.parallel.max_chars_total, 12_000);
        assert_eq!(config.web_search.max_results, 8);
        assert_eq!(config.web_search.timeout_secs, 10);
    }

    #[test]
    fn pdf_config_rejects_values_beyond_the_hard_page_limit() {
        let config = PdfConfig {
            max_pages: 201,
            ..PdfConfig::default()
        };

        assert!(config.validate().unwrap_err().to_string().contains("200"));
    }

    #[test]
    fn security_config_deserializes_secure_bus_command_requirement() {
        let config: SecurityConfig = toml::from_str(
            r#"
[secure_bus]
require_secured_commands = false
"#,
        )
        .unwrap();

        assert!(!config.secure_bus.require_secured_commands);
    }

    #[test]
    fn media_provider_config_deserializes() {
        let config: Config = toml::from_str(
            r#"
api_key = "test"

[model_provider_api_keys]

[[media_providers]]
slug = "xai_video"
provider = "xai"
model = "grok-imagine-video"
capabilities = ["generate_video", "reference_to_video"]
"#,
        )
        .unwrap();

        assert_eq!(config.media_providers.len(), 1);
        assert_eq!(config.media_providers[0].slug, Slug::derive("xai_video"));
        config.validate().unwrap();
    }

    #[test]
    fn media_provider_must_declare_capabilities() {
        let mut config = Config {
            api_key: "test".to_string(),
            media_providers: vec![MediaProviderConfig {
                slug: Slug::derive("xai_video"),
                provider: "xai".to_string(),
                model: "grok-imagine-video".to_string(),
                capabilities: Vec::new(),
            }],
            ..Config::default()
        };

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("must declare at least one capability"));

        config.media_providers[0]
            .capabilities
            .push(MediaOperation::GenerateVideo);
        config.validate().unwrap();
    }

    #[test]
    fn security_config_defaults_missing_secure_bus_command_requirement() {
        let config: SecurityConfig = toml::from_str("").unwrap();

        assert!(config.secure_bus.require_secured_commands);
    }

    #[test]
    fn session_config_defaults_enable_cleanup() {
        let config = SessionConfig::default();

        assert!(config.cleanup_enabled);
        assert_eq!(config.retention_days, 30);
        assert!(config.cleanup_on_startup);
        assert_eq!(config.cleanup_interval_hours, 24);
    }

    #[test]
    fn session_config_deserializes_user_retention_settings() {
        let config: SessionConfig = toml::from_str(
            r#"
cleanup_enabled = true
retention_days = 7
cleanup_on_startup = false
cleanup_interval_hours = 6
"#,
        )
        .unwrap();

        assert!(config.cleanup_enabled);
        assert_eq!(config.retention_days, 7);
        assert!(!config.cleanup_on_startup);
        assert_eq!(config.cleanup_interval_hours, 6);
    }
}
