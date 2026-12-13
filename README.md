# Nenjo

> **Beta** — Nenjo is under active development. APIs may change between releases.

An open-source Rust SDK and platform worker for building portable, provider-agnostic agentic AI workflows.

Nenjo gives you a programmable agent engine with tool use, persistent memory, multi-agent delegation, routine orchestration, and platform worker integration, while keeping the core SDK decoupled from any single LLM provider or transport.

## Install

```bash
curl -fsSL https://nenjo.ai/install | bash
```

The installer places the `nenjo`, `nenpm`, and `nenjoup` binaries in
`~/.nenjo/bin` by default. `nenjo update` and `nenpm update` update the
installed binary bundle through the bundled `nenjoup` updater. Set
`NENJO_NO_UPDATE_CHECK=1` to suppress passive update-available notices.

## Docker

The worker image is published to GitHub Container Registry:

```bash
docker run --rm \
  -e NENJO_API_KEY="$NENJO_API_KEY" \
  -e OPENAI_API_KEY="$OPENAI_API_KEY" \
  -v nenjo-data:/home/nenjo/.nenjo \
  ghcr.io/nenjo-ai/nenjo-worker:latest
```

The image runs `nenjo run` by default. Persist `/home/nenjo/.nenjo` to keep
worker config, manifests, package installs, memory, crypto state, and session
state across container restarts. Mount a host checkout when the worker should
operate on a specific workspace:

```bash
docker run --rm \
  -e NENJO_API_KEY="$NENJO_API_KEY" \
  -e OPENAI_API_KEY="$OPENAI_API_KEY" \
  -e NENJO_CAPABILITIES=chat,task,repo \
  -v nenjo-data:/home/nenjo/.nenjo \
  -v "$PWD:/home/nenjo/.nenjo/workspace" \
  ghcr.io/nenjo-ai/nenjo-worker:latest
```

Use versioned tags for pinned deployments:

```bash
docker pull ghcr.io/nenjo-ai/nenjo-worker:v0.12.0
```

Container updates should use `docker pull` and container replacement, not
`nenjo update`. The images set `NENJO_NO_UPDATE_CHECK=1` so container logs do
not suggest self-updating an immutable image.

Three image variants are published:

| Image | Use |
|-------|-----|
| `ghcr.io/nenjo-ai/nenjo-worker:<version>` / `latest` | Production worker baseline with `git`, `git-lfs`, shell utilities, `rg`, `curl`, `wget`, `jq`, Python, and TLS certificates |
| `ghcr.io/nenjo-ai/nenjo-worker:<version>-dev` / `dev` | Larger toolbox image with compilers, Rust, Node 24/npm, GitHub CLI, Docker CLI, editors, and debugging utilities |
| `ghcr.io/nenjo-ai/nenjo-worker:<version>-heavy` / `heavy` | Dev toolbox plus pinned `agent-browser` and Chromium for browser automation |

All variants run as `nenjo` (UID 10001). Python uses a user-owned virtual
environment at `~/.venv`, so `pip install` works directly. The dev and heavy
images keep npm's cache at `~/.npm`, global npm packages in `~/.local`, and
Rust tooling in `~/.cargo` and `~/.rustup`. Package installations run as `nenjo`,
and their executable directories are on `PATH`. These tool directories are
outside the `~/.nenjo` data volume and are recreated when the container is replaced.

Open an interactive shell in the dev image with:

```bash
docker run --rm -it \
  -v nenjo-data:/home/nenjo/.nenjo \
  -v "$PWD:/home/nenjo/.nenjo/workspace" \
  --entrypoint bash \
  ghcr.io/nenjo-ai/nenjo-worker:dev
```

Use the heavy image when agents need local browser automation:

```bash
docker run --rm -it \
  -v nenjo-data:/home/nenjo/.nenjo \
  -v "$PWD:/home/nenjo/.nenjo/workspace" \
  ghcr.io/nenjo-ai/nenjo-worker:heavy
```

The heavy image makes the `agent-browser` CLI available, but does not expose
browser tools automatically. Agent Browser MCP is the worker's browser automation
path; the legacy `browser`, `browser_open`, desktop `screenshot`, and `[browser]`
configuration surfaces have been removed. Browser access is installed and
assigned like any other MCP server. A Connectors package can declare the
worker-local integration without embedding a platform-specific executable path:

```yaml
schema: nenjo.mcp_server.v1
manifest:
  name: agent_browser
  display_name: Agent Browser
  description: Browser automation using the agent-browser CLI on the worker.
  transport: stdio
  command: agent-browser
  args:
    - mcp
    - --tools
    - core
  metadata:
    nenjo:
      managed_connector: agent_browser
```

After users install the package, they assign its Agent Browser MCP server to the
agents that need browser access. The worker resolves `agent-browser` from its own
`PATH`; if it is unavailable, the connector remains unavailable instead of
falling back to an untrusted command from the package. Assigned browser traffic
is routed through a loopback-only worker proxy that resolves destinations itself.
Connector security is composed from a destination policy, hidden or denied tool
arguments, default or forced arguments, and optional execution namespaces. Agent
Browser currently selects the public-only destination policy, denies arbitrary
MCP `extraArgs`, and forces a headless, auto-restored browser session inside an
isolated namespace per execution session. Cookies and local storage are saved as
worker-local plaintext under `~/.nenjo/browser-state`; the heavy image links
agent-browser's state directory there so the existing `~/.nenjo` volume preserves
it across browser, worker, and container restarts. Agent-browser expires saved
states after 30 days by default. Executions without a stable session id receive a
fresh ephemeral namespace instead of sharing state through the agent slug.

The worker host and its persistent volume are the browser-state trust boundary.
Anyone who can read that volume should be treated as able to access the saved web
sessions. The connector hides and overrides browser persistence controls so agents
cannot switch profiles, disable restore, enable a headed browser, or select another
execution's namespace.

Docker-backed sandboxing from inside the worker is an advanced setup. Mounting
the host Docker socket gives the container Docker access equivalent to the host
user:

```bash
-v /var/run/docker.sock:/var/run/docker.sock
```

## Crates

| Crate | Description |
|-------|-------------|
| [`nenjo`](crates/nenjo) | Core SDK: provider builder, agent turn loop, memory, manifests, abilities, domains, councils, and routines |
| [`nenjo-tool-api`](crates/tool-api) | Shared tool traits, specs, categories, calls, results, and SDK-level tool security inputs |
| [`nenjo-knowledge`](crates/knowledge) | Knowledge pack primitives, reusable knowledge tools, and optional embedded Nenjo documentation |
| [`nenjo-models`](crates/models) | LLM provider trait and implementations for OpenAI, Anthropic, Gemini, OpenRouter, Ollama, and OpenAI-compatible APIs |
| [`nenjo-xml`](crates/xml) | XML serialization and MiniJinja template rendering for structured prompt context |
| [`nenjo-events`](crates/events) | Typed command, response, stream, resource, and capability contracts for worker-to-platform messaging |
| [`nenjo-eventbus`](crates/eventbus) | Transport-agnostic event bus with NATS JetStream support |
| [`nenjo-secure-envelope`](crates/secure-envelope) | Secure envelope layer over the event bus, including encrypted payload helpers and codec traits |
| [`nenjo-crypto-auth`](crates/crypto-auth) | Worker enrollment, wrapped key state, and secure-envelope key provider primitives |
| [`nenjo-platform`](crates/platform) | Platform-backed manifest contracts, REST client, MCP tool contract, local backend, and access-policy helpers |
| [`nenjo-sessions`](crates/sessions) | Shared session contracts for runtime, worker, and future session services |
| [`nenjo-harness`](crates/harness) | Platform command handlers, active execution/session registries, event bridging, and trace/session runtime hooks around a provider |
| [`nenjo-worker`](crates/worker) | Platform worker implementation behind `nenjo run` |
| [`nenjo-nenpm`](crates/nenpm) | Package manager install planning and lockfile/materialization logic |
| [`nenjo-updater`](crates/updater) | Shared update checks and binary bundle installation logic |
| [`nenjo-cli`](bin) | CLI package that builds the `nenjo` binary |
| [`nenpm-cli`](bin/nenpm) | CLI package that builds the `nenpm` package-manager binary |
| [`nenjoup-cli`](bin/nenjoup) | CLI package that builds the `nenjoup` updater binary |
| [`nenjo-integration-tests`](testing/integrations) | Integration test crate for provider-backed SDK flows |

## Separation Boundaries

Nenjo is split so the SDK can be embedded without pulling in the platform worker:

| Layer | Crates | Owns |
|-------|--------|------|
| Core SDK | `nenjo`, `nenjo-tool-api`, `nenjo-models`, `nenjo-xml`, `nenjo-knowledge` | Agent execution, prompts, tool contracts, models, memory, manifests, knowledge packs |
| Platform contracts | `nenjo-events`, `nenjo-sessions` | Transport-neutral wire and session types |
| Platform transport | `nenjo-eventbus`, `nenjo-secure-envelope`, `nenjo-crypto-auth` | Event delivery, secure envelopes, worker enrollment and keys |
| Manifest bridge | `nenjo-platform` | Platform REST/MCP manifest operations and local/platform synchronization |
| Harness | `nenjo-harness` | Platform command handlers, provider swapping, active execution registries, session writes, traces, and event bridging |
| Worker and CLI | `nenjo-worker`, `nenjo-cli`, `nenpm-cli`, `nenjoup-cli`, `nenjo-updater` | Process lifecycle, config/bootstrap, event loop, provider/tool factories, concrete runtime tools, local stores, package-manager CLI, binary updates |

## CLI Worker

The `nenjo` binary is built by the `nenjo-cli` package. Its `run` command starts the `nenjo-worker` runtime, connects to the platform event bus, and processes chat messages, tasks, cron schedules, repository events, crypto enrollment, and manifest updates.

```bash
# Start the worker (uses NENJO_API_KEY from env or ~/.nenjo/config.toml)
nenjo run

# With verbose logging
nenjo run --log-level "info,nenjo=debug"

# Update the installed Nenjo command-line tools
nenjo update
```

The worker is resilient to service outages. Startup and the event loop use exponential backoff so the process can recover when platform services or NATS become available again.

### Diagnosing stalled abilities

Enable request and capacity diagnostics through the worker environment:

```bash
RUST_LOG=info,nenjo::agents::runner=debug,nenjo::concurrency=debug,nenjo_models::compatible=debug
```

Model request logs carry the agent name and request ID, including for child
abilities. Buffered calls report that they are still pending every 30 seconds.
Capacity logs identify queue waits and admissions; vLLM stream logs identify the
first response data, periodic byte counts while data arrives, and the `[DONE]`
marker. Provider retry warnings share the same request ID. These diagnostics
do not enable the full prompt or wire-payload log targets.

An ability may receive vLLM stream data internally while exposing no new
transcript entries until its model call completes. `wait` returning
`"status": "applied", "rejected": []` means the wait succeeded and no operation
was rejected. An empty `transcript_delta` alone does not establish a deadlock.

### vLLM response streaming

The first-class vLLM provider requests streamed Responses by default. This
keeps long local generations active as long as response data continues to
arrive. Interactive chat forwards text deltas to the live session UI; callers
with a buffered public API accumulate the same SSE response internally. The
defaults and optional generation settings are:

```toml
[vllm]
streaming = true
# /v1/responses is the default when api is omitted.
api = "responses"

# Optional worker defaults, applied only to vLLM Responses requests.
[vllm.responses]
reasoning_effort = "max" # Default when omitted.
max_output_tokens = 4096
```

`NENJO_VLLM_STREAMING` overrides the TOML value and accepts
`true`/`false`, `1`/`0`, `yes`/`no`, or `on`/`off`.
`NENJO_VLLM_API` overrides the API selection (`responses` or `chat_completions`).
Set `api = "chat_completions"` or `NENJO_VLLM_API=chat_completions` to explicitly
use the Chat Completions endpoint, including its audio/video input extensions.
`NENJO_VLLM_REASONING_EFFORT` and `NENJO_VLLM_MAX_OUTPUT_TOKENS` override the
generation settings. Unspecified effort defaults to `max`; explicit efforts,
including `none`, override it. An omitted output cap preserves the server default.
The cap must be a positive integer and includes reasoning tokens. Configuring
these controls with Chat Completions selected is an error.

Effort values are `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, and `max`,
subject to the served model's template. Mia's GLM 5.3 template gives distinct
enabled levels to `low`, `high`, and `max`; other enabled values map to `max`.
Use `none` to disable thinking on the tested vLLM revision. This controls generation,
not just visibility of reasoning text.

Responses mode streams text and reasoning, preserves function-call IDs and final
usage, and finishes on `response.completed`. Both buffered SDK calls and live
chat use this transport when streaming is enabled. Setting `streaming = false`
uses the same Responses endpoint with a buffered JSON reply. Nenjo sends full
local history with `store = false`; it does not depend on server-side history.
Output-limit, content-filter, cancellation, and other unsuccessful terminal
responses return typed errors and bypass retries and fallback. Partial function
calls are never executed. Transport failures still use the configured retry policy.

Set `RUST_LOG=info,nenjo_models::responses=debug` for generation settings, provider response
IDs, HTTP request IDs when supplied, first-event/first-delta timing, total duration,
and cached/reasoning token counts. These diagnostic events do not contain prompt
or generated text. Cache/reasoning counts are breakdowns of the existing totals,
not additional tokens. Missing breakdowns stay unknown.
The tested Mia build reports zero reasoning tokens even when it emits reasoning
deltas; Nenjo preserves that reported value, so zero alone does not mean thinking
was disabled.

Responses supports image and UTF-8 text artifacts in user attachments and tool
results. Model input modalities must also allow those artifacts. Video/audio
parts remain available through Chat Completions; raw PDF/document inputs require
the existing extraction or analysis route. Responses errors are surfaced without
silently switching APIs. Live regression instructions are in
[testing/integrations/README.md](testing/integrations/README.md).

A host-only vLLM base URL is normalized to the standard `/v1` API root. An
explicit path is preserved for deployments mounted below a custom API prefix.

### Concurrency, queues, and provider timeouts

Provider capacity, root executions, descendant work, and expensive tools have
separate budgets. Configure them in `~/.nenjo/config.toml` and restart the worker.
This example assigns independent limits to a local server and OpenAI:

```toml
[model_runtime]
# Defaults for providers without an explicit pool binding.
max_concurrent_requests = 6
max_queued_requests = 64
queue_timeout_secs = 300

[model_runtime.pools.local_vllm]
max_concurrent_requests = 1
max_queued_requests = 32
queue_timeout_secs = 300
request_timeout_secs = 0
read_timeout_secs = 600
connect_timeout_secs = 10

[model_runtime.pools.openai]
max_concurrent_requests = 10
max_queued_requests = 64
queue_timeout_secs = 120

[[model_runtime.bindings]]
provider = "vllm"
pool = "local_vllm"

[[model_runtime.bindings]]
provider = "openai-compatible:local"
pool = "local_vllm"

[[model_runtime.bindings]]
provider = "openai"
pool = "openai"

[execution]
max_active_roots = 5
max_queued_roots = 64
queue_timeout_secs = 300

[task_inbox]
max_concurrency = 5

[agent]
max_active_descendants = 6
max_active_nested_runs = 3
max_pending_nested_runs = 32
nested_queue_timeout_secs = 300
max_sub_agents_per_spawn = 3
max_delegation_depth = 3
parallel_tools = true

[pdf]
render_concurrency = 4
render_max_queued = 64
render_queue_timeout_secs = 300

[shell]
max_concurrent_processes = 4
max_queued_processes = 64
queue_timeout_secs = 300
```

A named provider pool is a physical resource budget. All bindings to that name
share capacity, even across different provider tags or URLs. A binding without
`base_url` matches every URL for that provider/tag. Add `base_url = "http://host:8000/v1"`
to select one exact configured URL; an exact match takes precedence. Bindings do
not change request routing or credentials. Unknown pools and duplicate bindings
are configuration errors. Unbound providers retain separate pools keyed by their
provider name/tag and configured URL.

Model requests queue before HTTP starts, including retries, fallback attempts,
and media calls. Pending requests receive slots in round-robin order by root
execution, with FIFO ordering within each root. Cancellation removes the queued
request. A full queue or expired queue deadline returns a local admission error;
`ReliableProvider` does not retry or fail over that error. HTTP failures retain
normal retry/fallback behavior, releasing provider capacity during backoff.

`execution` limits root chats and tasks sharing the worker's SDK provider.
`task_inbox.max_concurrency` remains an additional limit for durable manual and
scheduled tasks; it does not restrict chats or child agents. The durable inbox
can retain submissions before they reach execution admission. Roots hold their
root slots until completion or cancellation; descendants bypass that root gate.

`max_active_descendants` is shared across the entire execution tree.
`max_active_nested_runs` bounds runnable immediate children per parent. A runnable
phase is a model call or ordinary tool execution; parallel tools in the same
agent share one slot. Waiting for children, user input through harness controls,
or the next turn holds no descendant slot. Parents can therefore wait for children
with a one-slot tree budget without blocking them. Provider queue waits within a
model phase still count as runnable descendant work.

Each parent may track at most `max_active_nested_runs + max_pending_nested_runs`
unfinished children. Accepted children can wait for runnable capacity; exceeding
this bounded outstanding-operation budget is rejected. A spawn batch exceeding
`max_sub_agents_per_spawn` is rejected before launching children. The batch limit
must fit the active-plus-pending child capacity and cannot exceed 64. Depth is checked independently; zero
disables delegation/spawning. Descendant admission queues use
`nested_queue_timeout_secs`; deadlines apply separately to each resource wait.

PDF render partitions share one pool across documents prepared by the worker.
Shell tools share one process pool, including background commands. Rendering
permits remain held inside blocking jobs if their caller is cancelled. Shell
permits follow the process lifetime. These limits cover managed rendering and
shell work; they do not control subprocesses created outside those tools.

Waiting/acquired resource events identify the pool and are forwarded as worker
progress updates. Debug logs include the root identity and queue duration.
Separate worker processes have separate resource pools.

### HTTP timeouts and environment overrides

Pool-specific HTTP timeouts override `[reliability]` timeout values. Omitted
values preserve the existing provider defaults: 120 seconds total for hosted
providers, 300 seconds total for Ollama, and 300 seconds idle with no total
deadline for vLLM/OpenAI-compatible providers. Connections default to ten seconds.

`request_timeout_secs` bounds the entire HTTP attempt. `read_timeout_secs` bounds
waiting for response headers or between reads, resetting when data arrives.
`connect_timeout_secs` bounds connection establishment. Zero disables an HTTP
deadline. Queue deadlines must be positive; zero queue capacity allows immediate
admission only.

The local pool above lets an active stream continue indefinitely while detecting
ten minutes without data. Keep vLLM streaming enabled for incremental output;
non-streaming responses must finish their silent processing within the read
limit. These settings do not change vLLM server-side limits.

Existing environment overrides remain available:
`NENJO_MODEL_MAX_CONCURRENT_REQUESTS`, `NENJO_AGENT_MAX_ACTIVE_NESTED_RUNS`,
`NENJO_AGENT_MAX_SUB_AGENTS_PER_SPAWN`, `NENJO_AGENT_MAX_DELEGATION_DEPTH`, and
`NENJO_RELIABILITY_{REQUEST,READ,CONNECT}_TIMEOUT_SECS`.

Queue and tree overrides are `NENJO_MODEL_MAX_QUEUED_REQUESTS`,
`NENJO_MODEL_QUEUE_TIMEOUT_SECS`, `NENJO_EXECUTION_MAX_ACTIVE_ROOTS`,
`NENJO_EXECUTION_MAX_QUEUED_ROOTS`, `NENJO_EXECUTION_QUEUE_TIMEOUT_SECS`,
`NENJO_AGENT_MAX_ACTIVE_DESCENDANTS`, `NENJO_AGENT_MAX_PENDING_NESTED_RUNS`,
`NENJO_AGENT_NESTED_QUEUE_TIMEOUT_SECS`, `NENJO_PDF_RENDER_MAX_QUEUED`, and
`NENJO_PDF_RENDER_QUEUE_TIMEOUT_SECS`. Named pools and bindings are configured
in TOML. Explicit pool settings take precedence over the global defaults.

### Routine gate retries

Routine gate retries are configured independently from model-provider request
reliability:

```toml
[routines]
default_gate_max_retries = 3
max_gate_max_retries = 10
```

The default applies when a gate `on_fail` edge omits `max_retries`. An explicit
edge override above the worker maximum is rejected before execution. The
effective policy is stored in the run checkpoint, so changing worker config
does not alter an active or resumed run. Environment overrides are
`NENJO_ROUTINES_DEFAULT_GATE_MAX_RETRIES` and
`NENJO_ROUTINES_MAX_GATE_MAX_RETRIES`.

### PDF inputs

For models whose provider accepts native PDFs, the worker preserves that native
transport. Other providers, including vLLM, use a bounded local fallback: the
worker extracts embedded text and renders every accepted page to PNG. A
vision-capable primary model receives those page images directly. Otherwise,
the worker sends pages in bounded batches to the agent's assigned
`analyze_image` model. A text-only model can still use a PDF with embedded text;
an image-only/scanned PDF requires one of those image-capable routes.

A PDF whose page count exceeds the configured inline limit no longer fails the
request: the worker attaches nothing and instructs the agent to inspect the
document in chunks via the `read_pdf_pages` tool (at most 8 pages per call,
page-cited text or page-render image view). The agent is expected to iterate
over pages, write per-chunk notes to a workspace file or `save_memory`, and
publish a large final report as an artifact (for example via `upload_artifact`)
rather than replying inline. Each model request also carries a control message
reporting window tokens, the compaction trigger percent, and the estimated
usage; it is refreshed per call so the agent can record progress before
compaction replaces older detail with summaries.

PDF plaintext and rendered pages remain ephemeral request inputs. Durable
conversation history retains the immutable source artifact reference, and a
worker-process cache reuses deterministic derivatives for the same revision.
That cache is capped at 256 MiB and 16 completed entries. Encrypted PDFs are
rejected. Inputs are limited to 16 MiB, extracted text to 256 KiB, and each
encoded page to 16 MiB.

Defaults can be changed in `~/.nenjo/config.toml`:

```toml
[pdf]
max_pages = 50              # allowed range: 1..=200
render_concurrency = 4      # allowed range: 1..=16
vision_batch_pages = 4      # allowed range: 1..=50
render_max_edge = 1600      # allowed range: 256..=4096 pixels
max_total_pixels = 100000000
max_rendered_bytes = 134217728
```

The equivalent environment variables are `NENJO_PDF_MAX_PAGES`,
`NENJO_PDF_RENDER_CONCURRENCY`, `NENJO_PDF_VISION_BATCH_PAGES`,
`NENJO_PDF_RENDER_MAX_EDGE`, `NENJO_PDF_MAX_TOTAL_PIXELS`, and
`NENJO_PDF_MAX_RENDERED_BYTES`.

### Parallel web search

The worker-native `search_web` tool supports Parallel Search alongside the
default DuckDuckGo and optional Brave backends. Put the API key in the
environment and select Parallel in `~/.nenjo/config.toml`:

```bash
export PARALLEL_API_KEY="your-api-key"
```

```toml
[web_search]
enabled = true
provider = "parallel"
max_results = 8
timeout_secs = 10

[web_search.parallel]
base_url = "https://api.parallel.ai"
mode = "fast"
max_chars_total = 16000
```

Supported modes are `turbo`, `fast`, `basic`, and `advanced`. The tool accepts
a required search objective plus an optional list of one to five concise search
queries; when omitted, it searches the objective directly. Set
`PARALLEL_BASE_URL` to override the configured service origin. Multiple read-only
tool calls can also execute concurrently when the agent's `parallel_tools`
setting is enabled (the default). Search results use a versioned JSON envelope
with ranked source IDs, titles, URLs, publication dates, and evidence excerpts.
Agents are instructed to cite supporting sources as Markdown links using only
URLs present in that result.

### Local Firecrawl web fetch

The worker's `fetch_web_page` tool retrieves pages directly by default. To extract
pages through a local Firecrawl deployment, start Firecrawl on its default port
and configure `~/.nenjo/config.toml`:

```toml
[web_fetch]
enabled = true
provider = "firecrawl"
allowed_hosts = ["*"]
blocked_hosts = []
max_response_size = 500000
timeout_secs = 60

[web_fetch.firecrawl]
base_url = "http://127.0.0.1:3002"
only_main_content = true
max_age_ms = 3600000
```

Local deployments with authentication disabled do not need an API key. Set
`FIRECRAWL_API_KEY` when using an authenticated deployment and
`FIRECRAWL_BASE_URL` to override the configured service origin. Target URLs
still pass through `allowed_hosts`, `blocked_hosts`, and private-host checks
before they are sent to Firecrawl. A missing or empty `allowed_hosts` defaults
to `["*"]` for public websites; private and local targets remain blocked unless
they are separately enabled and explicitly allowlisted.

Together, Parallel handles fast source discovery and Firecrawl extracts the
selected pages through the model-independent Nenjo tool loop.

### Worker Capabilities

Workers can be scoped to handle only specific workloads:

| Capability | Handles |
|------------|---------|
| `chat` | Chat messages, domain sessions, session management |
| `task` | Task execution, pause, resume, cancel |
| `cron` | Cron schedule enable, disable, trigger |
| `manifest` | Resource change notifications for agents, models, routines, projects, and related manifests |
| `repo` | Repository sync and unsync |

Run multiple workers with different capabilities to distribute load across machines or isolate workloads.

## Platform Integration

Platform-connected workers compose several crates:

- `nenjo-events` defines typed commands, responses, stream events, capabilities, and encrypted payload metadata.
- `nenjo-eventbus` transports those events over NATS JetStream or another transport implementation.
- `nenjo-secure-envelope` wraps event transport with encryption-aware encode/decode behavior.
- `nenjo-crypto-auth` manages worker enrollment and content-key access for encrypted payloads.
- `nenjo-platform` fetches bootstrap manifests, persists manifest mutations, exposes manifest MCP tools, and classifies sensitive payload content.
- `nenjo-sessions` defines shared session storage and coordination traits used by runtime implementations.
- `nenjo-harness` handles platform commands around an assembled provider and records session/trace state through runtime traits.
- `nenjo-worker` owns concrete config, bootstrap, event loop, native tools, local project knowledge sync, file-backed sessions, and the trusted artifact cache.

## Key Features

- **Provider-agnostic** — swap LLM providers without changing application code
- **Turn loop engine** — automatic tool call execution, parallel tool dispatch, context compaction, and streaming
- **Multi-agent delegation** — agents delegate subtasks to other agents with cycle detection and depth limiting
- **Persistent memory** — project, core, and shared fact scopes with automatic prompt injection
- **Organization artifacts** — immutable platform revisions with catalog browsing and trusted worker-side plaintext caching
- **Routine orchestration** — DAG-based multi-step execution with gates, councils, terminals, and cron scheduling
- **Platform worker runtime** — capability-scoped event handling, secure envelopes, manifest sync, and session coordination
- **Knowledge packs** — built-in, project, and custom documentation packs with metadata-first search and graph traversal tools
- **Transport-agnostic messaging** — pluggable event bus with a production-ready NATS JetStream implementation

## Embedding The SDK

Use the core SDK directly when you want to run agents in your own application without the platform worker:

```rust
use nenjo::{Buffered, ChatInput, Provider, Streaming};

// Build a provider with your manifest, model factory, and tools.
let provider = Provider::builder()
    .with_loader(my_manifest_loader)
    .with_model_factory(my_model_factory)
    .with_tool_factory(my_tool_factory)
    .build()
    .await?;

// Look up an agent by name and run it.
let runner = provider
    .agent_by_name("coder")
    .await?
    .build()
    .await?;

let output = runner
    .chat(ChatInput::new("Refactor the auth module"), Buffered)
    .await?
    .output()
    .await?;
println!("{}", output.text);

let mut handle = runner
    .chat(ChatInput::new("Refactor the auth module"), Streaming)
    .await?;
while let Some(event) = handle.recv().await {
    match event {
        nenjo::TurnEvent::ToolCallStart { calls } => {
            for call in calls {
                println!("calling {}...", call.tool_name);
            }
        }
        nenjo::TurnEvent::Done { .. } => break,
        _ => {}
    }
}
let output = handle.output().await?;
```

You can also start from an empty provider and describe the agent at runtime.
This is useful for tests, embedded flows, or callers that keep their own agent
catalog:

```rust
use nenjo::manifest::AgentManifest;
use nenjo::Provider;

let agent_manifest = AgentManifest::builder()
    .with_name("reviewer")
    .with_system_prompt("Act as a focused review worker.")
    .with_developer_prompt("Be concise and evidence-driven.")
    .build()?;

let runner = Provider::builder()
    .with_model_factory(model_factory)
    .build()
    .await?
    .new_agent()
    .with_agent_manifest(agent_manifest)
    .with_model_manifest(model_manifest)
    .build()
    .await?;
```

Agent system/developer prompts are compiled as a static instruction prefix.
Project, memory, clock, task, routine, git, and gate data are supplied by the
runtime in typed session/turn context messages; they are not prompt template
variables. See [Runtime Prompt Context](docs/runtime-prompt-context.md).

## Architecture

```
Provider::builder()
    .with_loader(loader)          // ManifestLoader — fetches agents, models, routines
    .with_model_factory(factory)  // ModelProviderFactory — creates LLM providers
    .with_tool_factory(tools)     // ToolFactory — creates tools per agent
    .with_knowledge_packs([KnowledgePackEntry::new("docs:app", docs_pack)])
    .with_memory(memory)          // Project/core/shared persistent facts
    .build().await?
    -> Provider

provider.agent_by_name("coder").await? -> AgentBuilder -> .build().await? -> AgentRunner
provider.new_agent()                  -> AgentBuilder -> .build().await? -> AgentRunner
runner.chat(ChatInput::new("task"), Buffered).await?  -> ChatHandle<Buffered>
runner.chat(ChatInput::new("task"), Streaming).await? -> ChatHandle<Streaming>

nenjo run -> nenjo-cli -> nenjo-worker
          -> secure envelope event bus
          -> nenjo-harness handlers
          -> Provider / AgentRunner
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
