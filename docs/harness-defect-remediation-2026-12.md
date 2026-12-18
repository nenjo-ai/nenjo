# Harness defect remediation plan — 2026-12-15 audit

Status: third pass, 2026-12-15. Source: `2026-12-15-harness.md` (read-only audit
of 24 sessions). The finding ledger at the end records one disposition per audit ID
and per defect introduced by earlier passes. Implemented: H1, H2, H4, H6–H10,
H12, H14–H18, N1, N2, N4, N5, N7–N9, N11–N19, 4.1–4.5, D2–D5, D7–D10.
Withdrawn: H3 and P3 (secret redaction removed entirely, no replacement).
Deferred: H5 (selector nearest-match suggestion), H11 (provider latency), H13
(timestamp offset drift). N18 is source-verified and marked needs-deployment-verification.

Third-pass scope override: the second pass's secret redaction was backed out
completely — `redact_secrets()`, `redact_transcript_message()`, the `preview()`
call site, the `memory_recall` call, the re-export, the `sha2` dependency, and its
test. Transcript text and `recall_memory` output now contain exactly what was
emitted.
Scope: `nenjo` (harness/worker/sessions) and `platform` where a fix crosses the API
boundary. `dashboard` only if notification delivery state or task titles are surfaced.

## Principles

- Fix the emitting side, not the transcript reader. Several findings are projections
  of a correct payload; do not add compensating fields in the UI.
- One ordered writer per session transcript. Do not spawn per-event writers.
- Terminal states carry a machine-readable reason. `status: failed` with no reason is
  not a terminal state.
- Prefer structured, bounded error payloads over prose. Never make the model infer
  whether a side effect happened.
- Cross-repo changes stay on the same branch in both repositories. Current branch in
  both: `chat-compaction-visibility`.

## Triage

| ID | Sev | Repo | Root cause (confidence) | Disposition |
|---|---|---|---|---|
| N12 | HIGH | platform + nenjo | `list_notifications` filters to `channel_type='notification'` owned by the API-key user; chat-source sends are written to the source chat session, and task-source sends are fanned out to recipient-owned notification sessions. `send_notification` returns no id or delivery state. (high) | Fix persistence + agent-scoped history; return id and queued state. |
| N13 | MED | nenjo | Notification REST calls inherit reqwest's 30s default timeout and collapse all failures into prose. Sink absence is a separate local error. (high) | Structured error codes, explicit timeout, retryability. |
| N14 | HIGH | nenjo | `ctx.mcp`/`ctx.runtime` expose the full tool names (`mcp_*`); a missing method throws bare QuickJS `not a function`; no namespace enumeration. (high) | Proxy with named/nearest-match error, `ctx.list()`, spec update. |
| N15 | MED | nenjo | Return-value cap discards the whole result. The spec documents the limits, but the model-facing tool description does not. (high) | Truncation envelope with per-key sizes; put limits in the tool description. |
| N16 | MED | nenjo | `record_events_best_effort` spawns one task per event; each task races to acquire the session lease, so enqueue order is not preserved. `route_next_steps` is recorded through this path. (high) | Single FIFO best-effort queue; ordering test. |
| N17 | MED | nenjo | `SessionTransition` has no reason field; `last_error_summary` is read but never written; zero-event shells have no terminal event. (high) | Terminal reason event + summary; distinguish pre-start vs mid-run. |
| N18 | LOW | nenjo | `view='automatic'` PDF pointer was added 2026-12-13; audit session predates it. Page count still absent. (medium) | Verify deployed build; add page count if cheap. |
| N19 | LOW | nenjo | Persisted `tool_calls` carries `tool_names`; `session_read` drops tool names when projecting `AssistantToolCalls`. (medium) | Add tool names to that projection; regression test. |

Recurrences addressed in later phases: H2, H9, H10, H12, H15, H16, H7, N1/H4/H8/N4,
N2, N7, N8, N9. H11 (model-turn latency) and H13 (timestamp offset drift) are deferred.

## Phase 0 — Verify stale findings and ship contained fixes

Goal: close the high-DX script defects and the cheap transcript/artifact gaps without
touching turn lifecycle.

### 0.1 N14 — script namespace discoverability

Files: `crates/worker/src/tools/script/engine.rs`, `crates/worker/src/tools/script/mod.rs`,
`docs/script-runtime-spec.md`.

Change:
- Wrap each namespace in a JS `Proxy`. On a missing property, throw
  `TypeError: ctx.mcp.<name> is not a function; nearest match: ctx.mcp.<full_name>`
  using suffix/Levenshtein matching against the catalog.
- Add `ctx.list()` returning `{namespaces: {mcp: [...], runtime: [...]}, harnessKeys: [...]}`.
- Keep `ctx.<ns>.list()` returning schemas.
- Document that namespace keys are the full dispatched tool names and that a dispatch
  failure is always `{ok:false, error}`.

Acceptance:
- Unit test: `ctx.mcp.get_accounts()` fails with an error naming `ctx.mcp` and
  `mcp_get_accounts`; `ctx.list()` lists both namespaces; `ctx.mcp.list()` still works.
- Test: a tool returning `success:false` produces `ok:false` in the script, never
  `success:true` for the script call.

### 0.2 N15 — script limits and truncation

Files: `crates/worker/src/tools/script/engine.rs`, `crates/worker/src/tools/script/mod.rs`,
`docs/script-runtime-spec.md`.

Change:
- The spec already documents the limits; add them to the model-facing tool
  description: default 30s, max 120s, 1 MiB return cap, 512 KiB script cap, log caps.
- On return-cap overflow, return `success:true` with
  `{result: null, truncated: true, original_bytes, returned_bytes, top_level_keys: {key: bytes}, log, hint}`
  instead of a bare error. Do not discard the computation.
- Add a sharding hint in the envelope.

Acceptance:
- Test: oversized return yields `truncated:true`, per-key sizes, and a non-empty log.
- Description contains all four limits; spec describes the truncation envelope.

### 0.3 N19 / H9 — transcript projection

Files: `crates/worker/src/tools/session_history.rs`, `crates/sessions/src/types.rs`.

Change:
- Persisted `tool_calls` already carries `tool_names`; add a test that pins it.
- Project `AssistantToolCalls` with `tool_names` (and keep `text`); this is the
  remaining projection gap. If the audit's reader was not `session_read`, verify the
  deployed build before changing the payload.
- Project `RuntimeContext` as `type: "runtime_context"` with `scope`/`authority`
  instead of a `conversation_message` with null role/text.
- Add a regression test that `session_read` emits `tool_names` for both `tool_calls`
  and `assistant_tool_calls`.

Acceptance:
- Test: a transcript containing both event shapes returns tool names in both rows.
- Test: a session whose first events are runtime context no longer shows null/null.

### 0.4 N18 — artifact envelope

Files: `crates/platform/src/artifact_tools.rs`, `CHANGELOG.md`.

Change:
- Confirm the deployed worker includes the 2026-12-13 PDF pointer; if not, deploy it.
- Add `page_count` to the automatic-view envelope for PDFs when `lopdf` parsing is
  available; include `next_tool: "read_pdf_pages"` explicitly.
- Document the view modes and outputs in the tool description.

Acceptance:
- Test: automatic view on a PDF includes `next_tool` and `page_count` (or omits page
  count on parse failure without failing the read).

### 0.5 N8 — http_request exposure

Files: `crates/worker/src/tools/factory.rs`, `crates/worker/src/tools/http_request.rs`.

Change:
- Do not expose `http_request` when `enabled` is true but `allowed_hosts` is empty.
  Log once at factory build. Alternatively default to `["*"]` only if product agrees;
  the conservative fix is to hide the unusable tool.

Acceptance:
- Test: factory omits `http_request` for empty `allowed_hosts`; includes it when set.

## Phase 1 — Transcript ordering and terminal reasons

Goal: make the transcript auditable at turn boundaries and make failures diagnosable.

### 1.1 N16 — ordered best-effort writes

Files: `crates/harness/src/session.rs`, `crates/harness/src/task_session.rs`.

Change:
- Replace the per-call `tokio::spawn` in `record_events_best_effort` with one FIFO
  queue consumed by a single writer task. The writer acquires the lease, records the
  batch, and releases it in receive order. Use the existing `SessionEventWriter`
  channel; add a batch variant carrying `owner_kind` and no pre-acquired grant.
- Route `record_routine_step_turn_event` and `transition_routine_step_session` through
  the ordered queue.
- Add an explicit invariant: `TurnCompleted` is enqueued only after every
  `ToolCallEnd` for that turn.

Acceptance:
- Test: 50 sequential best-effort events for one session persist in call order.
- Test: a routine step whose terminal tool is `route_next_steps` has the tool result
  before `turn_completed`.
- Test: concurrent writers for different sessions do not block each other.

### 1.2 N17 / H12 — terminal reasons

Files: `crates/sessions/src/runtime.rs`, `crates/sessions/src/types.rs`,
`crates/harness/src/local_runtime/runtime.rs`, `crates/harness/src/run/task.rs`,
`crates/harness/src/run/chat.rs`, `crates/harness/src/task_session.rs`,
`crates/worker/src/handlers/task/mod.rs`.

Change:
- Add `SessionTerminalReason { code, summary }` and
  `SessionTransition.reason: Option<SessionTerminalReason>`. Update all 19 construction
  sites; the compiler enforces coverage.
- On a terminal failed/cancelled transition, write `summary.last_error_code` and
  `summary.last_error_summary`.
- Append a terminal transcript event (`TurnInterrupted` or a new `SessionFailed`) with
  the reason on every failure path, including zero-event shells.
- Record `started` vs `mid-run`: zero transcript events or zero tool calls means
  `failed_before_start`.
- Ensure success paths emit `TurnCompleted`; cancellation emits `TurnInterrupted`.
- Map provider failures to `model_provider_error`, budget to `budget_exhausted`,
  cancellation to `cancelled`, everything else to `internal`.

Acceptance:
- Test: a task that fails before its first tool call has `status: failed`,
  `last_error_summary`, a terminal event, and `code: failed_before_start`.
- Test: a mid-run failure has a terminal event and the original error summary.
- Test: cancellation emits `TurnInterrupted` and not `TurnCompleted`.

### 1.3 H2 — task session titles

Files: `crates/harness/src/task_session.rs`, `crates/sessions/src/runtime.rs`,
`crates/worker/src/handlers/task/mod.rs`.

Change:
- Add `title: Option<String>` to `TaskSessionUpsert`; populate it from the task title
  or first prompt and persist it into `summary.title` (bounded to 120 chars).

Acceptance:
- Test: a task session created with a title has a non-empty `title` in `session_list`.

### 1.4 H10 — zero-event shells

Files: `crates/harness/src/session.rs`, `crates/harness/src/task_session.rs`.

Change:
- Emit a `session_started` transcript event on the first upsert, or defer record
  creation until the first event. Investigate the duplicate shells whose timestamps
  match adjacent real sessions to 1-3 ms; likely a duplicate upsert from the spawn
  path.

Acceptance:
- Test: creating a task session always yields at least one transcript event.
- Test: duplicate upserts with the same session id do not create a second record.

## Phase 2 — Notification history and delivery

Goal: an agent can prove what it sent, to whom, and whether the platform accepted it.

### 2.1 N12 — notification identity and agent-scoped history

Repos: `nenjo` (`crates/platform/src/tools.rs`, `crates/platform/src/client.rs`,
`crates/platform/src/rest/notifications.rs`) and `platform`
(`crates/api-server/src/routes/notifications.rs`,
`crates/api-server/src/routes/worker_responses.rs`,
`crates/services/src/chat_messages/{queries,service}.rs`).

Change:
- Return `notification_id` (the encrypted payload `object_id`) plus `recipient`,
  `scope`, and `delivery: "queued"` from `send_notification`. Keep `sent` for
  compatibility but document that it means "accepted by the platform", not delivered.
- Add an agent-scoped notification history query:
  `GET /notifications?agent=<slug>&source_session_id=<id>` (or a dedicated
  `/notifications/sent`) that filters by `m.agent_id`, org, and
  `metadata->>'kind' = 'agent_update'`, independent of channel type. This makes
  chat-source and task-source sends visible to the sending agent.
- Persist a delivery state in message metadata: `queued`, `delivered`, `failed`,
  `no_subscription`, `push_unconfigured`. Update it after push attempts in
  `worker_responses.rs`; expose it in the list response.
- Document the retention window and the idempotency key (`agent-update:<object_id>`).

Acceptance:
- Integration test: send, then list in the next run returns the same notification id
  and a delivery state.
- Test: redelivery with the same object id does not create a duplicate.
- Test: a chat-source send and a task-source send are both visible to the agent.

### 2.2 N13 — structured notification errors

Files: `crates/platform/src/tools.rs`, `crates/platform/src/client.rs`.

Change:
- Add a notification error mapper returning
  `{code: "sink_unavailable" | "recipient_lookup_failed" | "recipient_lookup_timeout" | "delivery_unknown", retryable, hint}`.
- Set an explicit per-request timeout (for example 10s) on notification lookups and
  map timeouts to `recipient_lookup_timeout` with `retryable:true`.
- Return the structured payload in `error` (JSON string) and keep `success:false`.
- Add a recovery hint for unresolvable handles: list candidates from
  `search_notification_recipients`.

Acceptance:
- Test: sink unavailable yields `sink_unavailable`, no 30s stall.
- Test: a slow lookup yields `recipient_lookup_timeout` within the configured timeout.
- Test: an unknown handle yields `recipient_lookup_failed` with a hint.

## Phase 3 — Async operations, search, and session size

### 3.1 N1 / H4 / H8 / N4 — wait/inspect consistency

Files: `crates/nenjo/src/agents/async_ops.rs`,
`crates/nenjo/src/agents/async_ops/controls.rs`.

Change:
- Drain queued signals before checking `has_open_model_visible_matching`; return
  settled operations whose signal has not been delivered instead of
  `no_matching_operations`.
- Make `elapsed_seconds` the actual elapsed time and include `open_operations` and
  `matched_operations` counts in the no-match payload.
- Test the `script` kind specifically; it was the reported mismatch.

Acceptance:
- Test: a completed script operation with an undelivered signal is returned by `wait`.
- Test: `no_matching_operations` includes counts and elapsed time; a timeout reports
  elapsed >= requested seconds.

### 3.2 H7 — session search coverage

Files: `crates/harness/src/local_runtime/session_search.rs`,
`crates/worker/src/tools/session_history.rs`.

Change:
- Report `documents_scanned` and per-term coverage separately from matched sessions;
  rename the misleading `sessions_scanned`.
- When a conjunction query yields zero hits, retry with OR/BM25 ranking and report
  which terms matched.
- If the index build fails, say so instead of silently returning an empty index result.

Acceptance:
- Test: a query with one matching term returns an OR-ranked hit and reports coverage.
- Test: an empty corpus reports `documents_scanned: 0` and a hint, not a bare empty list.

### 3.3 H16 — ability operation identity

Files: `crates/sessions/src/types.rs`, `crates/harness/src/session.rs`,
`crates/nenjo/src/agents/abilities/events.rs`.

Change:
- Add `operation_id`/`parent_call_id` to `AbilityStarted`/`AbilityCompleted` and to
  child tool events, so parent/child interleaving is attributable.

Acceptance:
- Test: an ability with child tool calls emits matching operation ids on both sides.

### 3.4 H15 — per-run task sessions

Files: `crates/harness/src/task_session.rs`,
`crates/worker/src/handlers/task/mod.rs`, `crates/harness/src/run/task.rs`.

Change:
- Create a new task session per `execution_run_id` instead of reusing one session for
  every weekly run. Keep the parent task id in metadata.
- Add a rotation threshold for long-running sessions if per-run identity is not
  feasible.

Acceptance:
- Test: two executions of the same task create two session ids.
- Test: the session for one execution contains only that run's events.

### 3.5 N9 — typed input cap

Files: `crates/worker/src/media/input_preparer.rs`,
`crates/worker/src/media/artifact_router.rs`.

Change:
- Enforce an aggregate typed-input byte cap before the model request; on overflow,
  route UTF-8 artifacts to bounded reads and return an actionable error naming the
  artifact and the cap. Do not fail after the model call.

Acceptance:
- Test: an 8 MB typed input is rejected or routed before the provider call, with a
  clear message.

## Phase 4 — Shell and policy polish (optional)

- N2: list blocked executables in the `shell` tool description or make the denial
  explain that `command -v` does not bypass the compatibility policy.
- N7: document that `ctx.<ns>` content is decoded; add a `raw` dispatch option if
  double-decoding keeps occurring.
- H5: add a nearest-match suggestion to selector errors.
- H6: include partial output in shell timeout errors.

## Verification

Per phase, run only the affected crates:

```
cargo test -p nenjo-worker tools::script
cargo test -p nenjo-harness
cargo test -p nenjo-platform
cargo test -p nenjo-sessions
cargo test -p nenjo agents::async_ops
just lint
```

Platform repo:

```
cargo test -p api-server notifications
cargo test -p services chat_messages
```

Every behavior change needs a regression test that would fail on the old behavior.
Transcript-ordering and terminal-reason tests must assert on persisted event order, not
on emitted channel order.

## Risks

- N12 requires a platform migration and push-worker changes. Ship id + agent-scoped
  history first; delivery state second.
- N16 changes a shared writer path used by every routine step. Land it with the
  ordering test before enabling per-run sessions.
- N17 touches 19 transition sites; the compiler catches omissions, but audit the
  semantic mapping for each path.
- N15 changes the script contract from failure to a truncated success envelope; update
  callers and tests together.
- N14's Proxy must not break `Object.keys(ctx.mcp)` or `ctx.mcp.list()`.

## Deferred

- H11: model-turn latency. Add a progress heartbeat only if the gap is not provider
  latency.
- H13: timestamp offset drift on shell-created sessions. Fix in the serialization
  layer after the terminal-state work.
- H5/H6: error-text polish; no data loss.

## Finding ledger

Legend: **fixed** = code + regression test in this branch; **deferred** = decision
recorded, follow-up named; **rejected** = evidence-based justification. Tests are in
the crate named by the ID unless stated otherwise. Every row is source-verified;
rows marked *needs deployment* were about deployed behavior and still require a
build check.

| ID | Status | Evidence / test |
|---|---|---|
| H1 | fixed | Per-operation cumulative wait budget (`WAIT_BUDGET_SECONDS`), terminal `wait_budget_exhausted` with operation id and elapsed seconds. `cumulative_wait_budget_marks_the_operation_terminal`. |
| H2 | fixed | Task session titles and `error_code`/`error_summary`; `task_session` tests. |
| H3 | withdrawn | Secret-shaped redaction was removed entirely in the third pass; transcripts and `recall_memory` carry the emitted text unchanged. P3 is withdrawn with it. |
| H4 | fixed | Wait drains queued signals before deciding; `wait_returns_queued_signals_before_blocking`. |
| H5 | deferred | Selector nearest-match suggestion is UX polish; current error lists valid selectors. Follow-up: selector hint in `ast_edit`/`read`. |
| H6 | fixed | `shell.timeout_secs` (default 60, max 3600) surfaced in description; timeout envelope `{stdout, stderr, partial, timeout_secs, hint}`. `shell_description_lists_blocked_executables_and_timeout_override`, `shell_timeout_envelope_reports_partial_output_and_effective_cap`. |
| H7 | fixed | `SessionSearchReport` with scanned/matched counts, OR fallback, index-error hint. `local_runtime::session_search` tests. |
| H8 | fixed | Wait reports `open_operations`, `matched_operations`, `elapsed_seconds`. `wait_returns_immediately_when_no_open_operation_matches_kind_and_control`. |
| H9 | fixed | `session_read` projects `tool_names` and runtime-context scope/authority. `session_read_projects_tool_names_and_runtime_context`. |
| H10 | fixed | Durable `SessionStarted` before the first turn; duplicate upserts do not duplicate it. `session_upsert_emits_started_and_duplicate_upsert_is_idempotent`. |
| H11 | deferred | Provider latency is a provider/infra concern; no harness change. Follow-up: provider timing spans. |
| H12 | fixed | Best-effort writes go through the single FIFO writer per event, so mid-run transcript is persisted as emitted; terminal transition flushes unconditionally with terminal reason. `best_effort_events_preserve_enqueue_order`. |
| H13 | deferred | Timestamp offset drift is a data-quality issue in stored timestamps; no harness change. Follow-up: normalize offsets at ingestion. |
| H14 | fixed | `RuntimeExecutionProgress.terminal_reason`; `watch_execution_run` returns `already_terminal`; `inspect_operations` now falls back to a bounded terminal archive for pruned completed runs instead of `NotFound`. `terminal_reason_distinguishes_completed_and_failed_runs`, `terminal_operation_retention_is_bounded`. |
| H15 | fixed | Task executions use `execution_run_id` as session identity; parent `task_id` in metadata and rows. `task_session_upsert_uses_execution_run_id_as_session_identity`. |
| H16 | fixed | Nested tool calls/results carry `parent_operation_id` (ability and delegation paths). `parent_ids_are_added_without_overwriting_nested_attribution`. |
| H17 | fixed | Strict RFC3339 validation on `after`/`before`; malformed values are rejected with the accepted format instead of dropping the filter. `session_history_tools_list_paginate_read_and_search` (malformed timestamp rejection). |
| H18 | fixed | Ability final output is bounded with `truncated` and `terminal_reason` distinguishing `completed_output_truncated` from `failed_output_truncated`; child events stream to the parent transcript. `oversized_ability_output_reports_completion_without_dropping_the_signal`. |
| N1 | fixed | Async wait consistency (drain, counts, pre-check). See H1/H4/H8. |
| N2 | fixed | Shell description lists blocked executables, states `command -v` does not bypass policy, and documents `write append=true`; denial message names the policy. `shell_description_lists_blocked_executables_and_timeout_override`. |
| N3 | fixed | Connector resolution/attach failures fail reconciliation loudly with server name and cause; unsupported/invalid metadata rejected. `unknown_managed_connector_is_not_started_as_an_external_command`. |
| N4 | fixed | Wait returns `requested_seconds` and `cap_seconds`; no silent clamping. `wait_returns_queued_signals_before_blocking`. |
| N5 | fixed | `organization`/`org` accepted as org-scope aliases in `send_notification`. `organization_aliases_select_org_scope`. |
| N6 | fixed | `fetch_web_page` accepts `raw=true` (no HTML conversion) and supports `text/csv`/`application/csv`; `read_artifact raw=true` preserves newlines. `csv_and_raw_text_content_types_are_returned_without_conversion`, `raw_artifact_read_preserves_newlines_and_trailing_whitespace`. |
| N7 | fixed | Script description documents decoded dispatch and `ctx.<namespace>.raw(name, args)`; raw dispatch returns the undecoded string. `raw_namespace_dispatch_returns_the_undecoded_string`. |
| N8 | fixed | `http_request` hidden when `allowed_hosts` is empty. `worker_factory_hides_http_request_without_allowed_hosts`. |
| N9 | fixed | 8 MiB aggregate typed-input cap, bounded UTF-8 fallback, PDF render bytes included in accounting. `aggregate_typed_input_cap_rejects_oversized_non_utf8_batch`, `pdf_render_bytes_count_against_the_aggregate_inline_budget`. |
| N10 | fixed | Intra-call duplicates are rejected; cross-call duplicates are dropped by `(routine_run_id, target_step, handoff_digest)` with a warning. `route_tool_requires_all_targets_once`, `duplicate_cross_call_handoffs_are_dropped_for_the_same_run_and_target`. |
| N11 | fixed | Named QuickJS exception instead of a bare `not a function`. `unknown_namespace_method_reports_the_full_tool_name`. |
| N12 | fixed | Agent-scoped notification history on the platform, delivery state persisted (`queued`/`delivered`/`failed`/`no_subscription`/`push_unconfigured`), idempotency key `agent-update:<object_id>`. `agent_update_flow` platform tests. |
| N13 | fixed | Typed `NotificationRequestError` with timeout/status/decode/transport kinds mapped to stable codes and retryability; 10 s timeout. `notification_errors_are_structured`. |
| N14 | fixed | `ctx` Proxy with named/nearest-match errors and `ctx.list()`. `ctx_list_enumerates_namespaces_and_harness_keys`. |
| N15 | fixed | Truncation envelope with per-key sizes; limits in the tool description. `oversized_return_value_is_truncated_with_key_sizes`. |
| N16 | fixed | Single FIFO best-effort writer; no per-event writer tasks. `best_effort_events_preserve_enqueue_order`. |
| N17 | fixed | Terminal reasons and `last_error_code`/`last_error_summary`; failure classification distinguishes pre-start, provider, budget, internal. `failure_classification_distinguishes_pre_start_and_provider_errors`. |
| N18 | fixed, needs deployment verification | `read_pdf_pages` pointer and page count present; platform `artifact` tests cover `model_input_pdf_includes_page_count_and_next_tool`. Verify the deployed build predates/contains the 2026-12-13 change. |
| N19 | fixed | `AssistantToolCalls` projection carries `tool_names`. `session_read_projects_tool_names_and_runtime_context`. |
| 4.1 | fixed | Wait keeps a cheap pre-check after draining queued signals, so a dead op does not block. `wait_returns_immediately_when_no_open_operation_matches_kind_and_control`, `wait_returns_queued_signals_before_blocking`. |
| 4.2 | fixed | PDF render bytes are charged before attaching; renders exceeding the remaining budget are omitted with a `read_pdf_pages` notice. `pdf_render_bytes_count_against_the_aggregate_inline_budget`. |
| 4.3 | fixed | Notification errors are typed at the call site; an unrelated 404 no longer maps to `recipient_lookup_failed`. `notification_errors_are_structured`. |
| 4.4 | fixed | Script truncation remains `success: true` with `result.truncated`; spec and CHANGELOG state the contract; callers audited (no caller branched on `success:false` for truncation). `oversized_return_value_is_truncated_with_key_sizes`. |
| 4.5 | fixed | `session_list` rows keep `task_id` and `execution_run_id`; shape documented in CHANGELOG. `session_history_tools_list_paginate_read_and_search` (truncation + task ids). |

## Third-pass defect ledger

| ID | Status | Change / test |
|---|---|---|
| D1 | withdrawn | Secret redaction changed emitted transcript text; removed with H3. |
| D2 | fixed | Both `failure_code` calls in `run/task.rs` pass `execution_run_id`; `failure_code_reads_the_execution_run_transcript_not_the_parent_task` fails on `b2756a2`. |
| D3 | fixed | `AgentConfig.wait_budget_seconds` default 1800; budget counts consecutive empty waits only and resets on any update; terminal state is `budget_exhausted`, not `Failed`. `cumulative_wait_budget_marks_the_operation_terminal`, `a_queued_update_resets_the_consecutive_empty_wait_counter`. |
| D4 | fixed | `McpRuntime::reconcile_mcp` returns `Result`; callers log failures instead of `unwrap()`. |
| D5 | fixed | Invalid connector manifests are skipped and reported after valid servers reconcile; one bad server no longer blocks the rest. |
| D6 | withdrawn | The redaction test was removed with D1/H3. |
| D7 | fixed | PDF render budget reserves only non-routable inputs; routable UTF-8 text no longer suppresses renders. `pdf_render_bytes_count_against_the_aggregate_inline_budget`. |
| D8 | fixed | `ShellTool::with_timeout_secs` no longer silently clamps; config validation owns the range. |
| D9 | fixed | `session_list` reports `requested_limit` and `limit_cap` alongside the effective `limit`. `session_history_tools_list_paginate_read_and_search`. |
| D10 | fixed | Raw artifact truncation hint points at `raw=false` + `start_line`/`line_count`. |

Deployment verification: N18 only. All other rows are source-verified in this branch
with the tests listed. H11/H13 are recorded as deferred because they are
provider/infra data-quality concerns, not harness defects.

## Do not touch (second-pass fixes that are correct)

These are guard-tested and must not be reworked by later passes: FIFO best-effort
transcript writes, durable `SessionStarted`, terminal failure classification,
per-run task session identity, `parent_operation_id` tagging, `session_read`
tool-name/runtime-context projection, async signal drain and counts, wait pre-check,
8 MiB aggregate cap, PDF `read_pdf_pages` fallback, notification history/delivery
state/typed errors, connector loud failure, configurable shell timeout, `write
append=true`, `read_artifact raw=true`, `ctx.<ns>.raw()`, org-scope aliases,
`http_request` allowlist hiding, session-list truncation/task ids, strict RFC3339
filters, `terminal_reason`/`already_terminal`, bounded ability output, and the
script truncation envelope.

## Do not

- Do not revert H15 (per-run session identity) to make D2 disappear; fix the reader
  site to use `execution_run_id`.
- Do not mark a finding fixed because a description string changed.
- Do not replace the withdrawn redaction with a reader-side workaround.
- Do not spawn per-event transcript writers.
- Do not silently clamp, silently drop a filter, or silently discard a return value.
