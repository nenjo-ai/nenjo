# Compaction Strategy

## Goal

The turn loop keeps chat history within the model context budget and the outbound provider request payload budget while preserving the most useful recent state for the next LLM call.

The implementation lives in `crates/nenjo/src/agents/runner/turn_loop.rs`.

## Token Estimate

The context budget is denominated in estimated tokens. The estimator divides serialized UTF-8 byte length by a bytes-per-token divisor:

- default divisor is 4 (calibrated for English-centric tokenizers)
- a model manifest can override it per model via `estimated_bytes_per_token`
- `AgentConfig.compaction_bytes_per_token` can override it per `"provider/model"` key from worker/agent config, which takes precedence over the manifest — useful when model manifests are synced from the platform and cannot carry tokenizer-specific fields
- configured values are clamped to `1..=8`; CJK-heavy tokenizers (e.g. GLM, roughly 3 bytes per token) should use a lower value so estimates stay at or above real tokenizer counts
- provider tool schemas are part of the rendered prompt but invisible to the message estimator; the turn loop subtracts the serialized tool bytes (divided by the same bytes-per-token divisor) from the context budget before compaction decisions, so tool-heavy prompts compact or fail before the server limit rather than after it

## Context-Overflow Recovery

If the provider rejects a request because the prompt exceeded the model's maximum context length, the turn loop does not fail the turn. It recognizes the rejection either as an HTTP 400 input-token overflow (typed `nenjo_models::ContextOverflowError`) or as a terminal Responses-API failure (`nenjo_models::ResponseTerminationError`) whose message describes the context limit — the shape vLLM uses when the rendered prompt has no room for a reply. The turn loop then runs one emergency compaction pass (`compact_messages_emergency`: truncation phases plus oldest-message dropping, no model summarization call) at half the normal context budget — on the chat messages and, for the artifact-prepared variant, on the prepared artifact request messages without a persisted transcript rewrite — and retries the request once. A second overflow failure propagates as a normal turn-loop error.

## Chronological Strategy

Context compaction runs at the start of each turn-loop iteration after deferred tool-argument truncation. Payload compaction runs later, immediately before the next provider chat call, after hook-added context and the visible tool list are known.

### Pre-step: Deferred Tool Argument Truncation

Before compaction starts, the turn loop may truncate old assistant tool-call arguments when the conversation is already near the model limit.

This step:

- activates at the configured compaction trigger percent of the context budget
- defaults to 60% via `AgentConfig.context_compaction_trigger_percent`
- preserves recent tool-call arguments intact
- reduces the chance that the model sees and imitates truncation markers in fresh tool calls

### Phase 1: Truncate Old Tool Results

If the message buffer is still over budget, the turn loop first truncates large old `tool` messages outside the protected recent tail.

This phase:

- preserves the tool result message structure
- keeps `tool_call_id` intact
- rewrites only the bulky result content
- exits early if the history is back under budget

### Phase 2: Compact Old Assistant Tool Calls

If phase 1 is insufficient, the turn loop rewrites older assistant tool-call JSON messages so their `arguments` fields become `{}`.

This phase:

- keeps the assistant tool-call message parseable
- preserves tool names and call IDs
- keeps provider tool-call reconstruction working
- exits early if the history is back under budget

### Phase 2.5: Truncate Large Plain-Text Assistant Messages

If the buffer is still too large, the turn loop truncates older plain-text assistant messages, such as artifact-heavy outputs from domain sessions.

This phase:

- only targets assistant messages that are not tool-call JSON
- preserves recent assistant messages
- exits early if the history is back under budget

### Phase 3: Summarize Old Completed Turn Groups

If deterministic shrinking is still insufficient, the turn loop attempts semantic summarization.

This phase:

- selects the oldest eligible span outside the protected recent tail
- operates on complete message groups, not arbitrary individual messages
- never splits an assistant tool-call message from its following tool-result messages
- skips existing synthetic summary messages
- replaces the selected span with one synthetic assistant summary message beginning with `[history summary]`

The summarizer is an internal provider call with no tools enabled. It is instructed to preserve:

- user goals and requests
- decisions and conclusions
- important tool calls and outputs
- files, paths, branches, artifacts, and other durable references
- unresolved work and constraints

The summary is accepted only if:

- the provider returns plain text rather than tool calls
- the result is non-empty
- the result fits within the summary character cap
- the replacement materially reduces the token estimate for the summarized span

If summarization succeeds, the turn loop emits `TurnEvent::CompactionApplied { level: history_summarized, .. }`, which the harness bridges to `SessionTranscriptEventPayload::HistoryCompacted` and `StreamEvent::CompactionApplied`.

### Phase 4: Drop Oldest Messages as Fallback

If the history is still over budget after summarization, the turn loop falls back to destructive dropping.

This phase:

- removes the oldest non-system messages
- keeps at least the system message plus a recent tail
- removes trailing tool-result messages when their preceding assistant tool-call message is dropped

This is the final context-budget fallback when truncation and summarization are not enough.

### Payload Guard: Compact Serialized Request Bodies

Some providers and gateways can reject a request because the serialized HTTP body is too large even when the model context estimate is acceptable. OpenRouter reports this as `payload_too_large` / HTTP `413`; this is distinct from `context_length_exceeded`.

Immediately before constructing the provider request, the turn loop estimates serialized message bytes and reserves room for visible tool schemas. If the message payload exceeds `AgentConfig.max_model_request_payload_bytes`, it performs a payload-only compaction pass.

This pass:

- is driven by serialized byte size, not token estimates
- truncates bulky `tool` result content first, including recent tool results if necessary
- compacts assistant tool-call arguments next
- truncates other large non-system messages only after tool content is not enough
- protects the latest user message until the last resort
- writes `[payload compacted — ...]` markers so payload compaction is distinguishable from context compaction

The default payload budget is 8 MiB because OpenRouter documents the `413` error category but does not publish a numeric JSON request-body limit.

## Protected Invariants

Across all phases, the implementation preserves these invariants:

- the system message at index `0` is never removed by compaction
- the recent protected tail is preserved as much as possible
- assistant tool-call messages and their following tool results remain grouped
- synthetic history summaries are represented as plain assistant text
- payload compaction is only triggered by serialized request size, not by the token heuristic
- compaction failure never fails the user-facing turn

## Levels and Eventing

Each compaction level emits `TurnEvent::CompactionApplied { level, ai_assisted, messages_before, messages_after, estimated_tokens_before, estimated_tokens_after, percent_used, messages }`. The levels are:

| Level (snake_case in events) | ai_assisted | What it does |
| --- | --- | --- |
| `tool_arguments_deferred` | no | pre-step deferred truncation of old tool-call arguments |
| `tool_results_truncated` | no | phase 1: truncate old tool-result bodies |
| `tool_call_arguments_compacted` | no | phase 2: empty old tool-call arguments |
| `assistant_text_truncated` | no | phase 2.5: truncate large plain-text assistant messages |
| `history_summarized` | yes | phase 3: AI-generated summary replaces the oldest span |
| `history_dropped` | no | phase 4: destructive drop of the oldest messages |
| `payload_compacted` | no | payload-guard rewrite before the provider call |
| `emergency_compaction` | no | post-overflow emergency pass (truncation + drop) |

The harness converts `CompactionApplied` into `SessionTranscriptEventPayload::HistoryCompacted` (recorded on the current turn) and `StreamEvent::CompactionApplied { run_id, level, ai_assisted, messages_before, messages_after, estimated_tokens_before, estimated_tokens_after, percent_used }`. `ai_assisted` marks levels produced by the model; chat clients should surface those as AI-authored events.

`percent_used` is the percent of the raw model context window consumed after the pass, clamped to `0..=100`.

## Context Usage

The turn loop emits `TurnEvent::ContextUsage` twice per provider request:

- before the call (`source: "estimated"`), with the locally estimated rendered-prompt size (message estimate plus tool-schema bytes)
- after the call (`source: "reported"`), with the server-reported rendered prompt size (`usage.input_tokens`)

The harness converts it into `StreamEvent::ContextUsage { run_id, request_id, used_tokens, window_tokens, percent_used, source }` so chat clients can show users how much of the context window is left.

## Persistence

Every level records `SessionTranscriptEventPayload::HistoryCompacted { level, ai_assisted, messages_before, messages_after, estimated_tokens_before, estimated_tokens_after, messages }` on the transcript. The payload carries the complete rewritten message list, not a delta.

Transcript replay (`replay_transcript_history`) initializes history from the session and per-turn runtime contexts, then folds events in order. On `HistoryCompacted` it replaces the accumulated history wholesale with the carried message list; later events append to the rewritten history as usual. Every level therefore persists, so resuming a session sees the compacted state instead of re-expanding the full pre-compaction span.

## Failure Behavior

Summarization is best-effort only.

If the provider call fails, returns tool calls, returns empty text, exceeds the summary cap, or does not reduce the summarized span enough, the turn loop discards the summary attempt and continues into phase 4 fallback.

Compaction remains an optimization, not a correctness dependency.

## Current Summary Format

Synthetic summary messages are stored as plain assistant text and begin with this exact marker:

```text
[history summary]
```

This marker is used so later compaction passes can recognize existing synthetic summaries and avoid re-summarizing them immediately.

## Test Coverage

The current test coverage in `turn_loop.rs` verifies:

- deterministic phases still behave as before
- phase 3 inserts a synthetic summary marker
- phase 3 lowers token pressure
- phase 3 emits a compaction event
- phase 3 candidate selection keeps assistant tool-call groups intact
