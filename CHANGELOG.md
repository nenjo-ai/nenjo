# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.49.0](https://github.com/nenjo-ai/nenjo/compare/v0.48.0...v0.49.0) - 2026-12-23

### Fixed

- *(harness,worker)* recover pending-session, async-wait, and search followups ([#155](https://github.com/nenjo-ai/nenjo/pull/155))
- *(harness,worker,platform)* resolve remaining audit remediation issues ([#154](https://github.com/nenjo-ai/nenjo/pull/154))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.48.0](https://github.com/nenjo-ai/nenjo/compare/v0.47.0...v0.48.0) - 2026-12-22

### Fixed

- *(harness,worker)* harden wait, session_read, search, and failure state ([#152](https://github.com/nenjo-ai/nenjo/pull/152))
- *(harness,worker)* stabilize turn lifecycle and tool transcript contracts ([#151](https://github.com/nenjo-ai/nenjo/pull/151))
- routine session failure visibility and scheduling ([#150](https://github.com/nenjo-ai/nenjo/pull/150))
- *(task-runtime)* anchor schedules to base slots and isolate invalid schedules ([#148](https://github.com/nenjo-ai/nenjo/pull/148))

### Other

- update Cargo.toml dependencies
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

### Added

- `session_read` includes `last_seq`, `event_count`, and `after_seq_beyond_last` in its envelope so past-end reads are distinguishable from zero-event sessions.
- `fetch_web_page` returns fallback guidance on Firecrawl HTTP 5xx or `SCRAPE_ALL_ENGINES_FAILED`, and its description documents the retry rule.
- `wait` reports `no_queued_updates` when matching operations are still open with no queued signal, and `wait(kind=task_execution)` without a registered watch returns an actionable hint instead of an instant empty success.
- `session_read(full=true)` returns long assistant messages and final outputs uncapped; the default 4000-char cap now marks truncation with an omitted-character count.
- `inspect(include_transcript=true)` records `model_call_in_progress` heartbeats every 30s during long model calls, with elapsed time and attempt, so ability, delegation, and sub-agent runs are distinguishable from hangs.
- Turns that cannot complete now emit a `turn_interrupted` event with a reason, and the harness finalizes a stream that closes without a terminal turn event.
- `upload_artifact` responses include the logical artifact's `catalog_path` on revisions too, with an explicit `catalog_path_status: "unfiled"` note when the lineage has no catalog placement.
- Agent Browser stale-ref failures automatically include a fresh snapshot and the nearest matching element, and the tool descriptions explain that snapshot refs go stale after re-renders or navigation.
- `get_routine` not-found errors name the nearest routine slug and list available routines.

### Changed

- `search(mode=files)` treats `dir/**` and `**` as recursive file patterns, and empty results point out an existing directory prefix with a `dir/**/*` suggestion.
- Chat sessions keep root admission queue timeout/full failures retryable (`pending`) instead of recording a terminal `session_failed`; entering `pending` or `completed` clears stale `last_error_summary`/`last_error_code`, and abandoned pending sessions expire through the parked-session timeout.
- The `read` tool returns a typed `{content, truncated, next_start_line, total_lines, truncation_reason, notice}` envelope; truncation notices are no longer spliced into file content and the returned shape is identical for bounded and full reads.
- Failed task executions carry a structured terminal reason, missed schedule occurrences are recorded as explicit execution history rows, and task records retain `last_error_summary`.
- Routine lanes that never start because worker capacity admission fails are skipped instead of failing the whole routine; step sessions record the queue wait duration and capacity.
- Routine-triggered sessions use a `routine:<slug>` attribution, and legacy null-agent task sessions are backfilled on recovery.
- Waiting and pending sessions expire to `cancelled` with a `parked_timeout` reason, and `session_list(status=waiting)` reports waiting age and reason.
- `shell` reports heredoc/here-string redirection as `output_redirection` and rejects `cd` prefixes with `no_cd` instead of misclassifying heredoc body tokens as outside-workspace paths.
- Stalled schedule catch-up is capped at 512 retained missed occurrences; when a stall outlasts the cap, the schedule jumps directly to the first future occurrence instead of replaying stale slots on every tick.
- Cancelling a routine run terminates its still-active step sessions with `cancelled` status and a `turn_interrupted` terminal event.

## [0.47.0](https://github.com/nenjo-ai/nenjo/compare/v0.46.0...v0.47.0) - 2026-12-18

### Fixed

- *(harness,worker,platform)* complete harness audit remediation (third pass) ([#146](https://github.com/nenjo-ai/nenjo/pull/146))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

### Changed

- Existing session transcripts, trace rows, and stream frames remain readable across the operation-id and task-session identity changes: legacy ability events without `operation_id`, legacy `message_compacted` trace phases, and legacy `MessageCompacted` stream frames are accepted, and task execution lookup falls back to historical `task_id`-keyed sessions.
- PDF page renders now count against the aggregate typed-input budget; renders that exceed the remaining budget are omitted with a `read_pdf_pages` notice.
- `shell` timeout is configurable via `shell.timeout_secs` (default 60, maximum 3600). Timeout results include `stdout`, `stderr`, `partial`, `timeout_secs`, and a hint.
- `session_list` reports `truncated` and `limit`, and each row carries `task_id` and `execution_run_id`.
- `session_list` rejects malformed `after`/`before` timestamps instead of silently dropping the filter.
- `write` accepts `append=true`; shell redirection remains blocked.
- `read_artifact` accepts `raw=true` for full UTF-8 text with newlines preserved.
- Script `ctx.<namespace>.raw(name, args)` returns the raw JSON string; decoded namespace methods remain the default. Oversized returns remain `success: true` with a `truncated: true` result envelope.
- `watch_execution_run` returns `result_type: "already_terminal"` with `terminal_reason` and the final progress snapshot instead of an error.
- Async waits report `requested_seconds`, `cap_seconds`, and per-operation `wait_budget_exhausted` with a terminal reason.
- Notification sends expose `notification_id`, `scope`, `recipient`, and `delivery`; delivery transitions are persisted. Agent-scoped notification history is available via `list_notifications(agent=...)`.
- External MCP connector resolution failures now fail reconciliation loudly instead of silently skipping the server.
- `get_task` returns `schedule.starts_at` as an RFC3339 timestamp with its UTC offset and validates sibling schedule timestamps instead of emitting truncated values.
- Consecutive scheduled task runs keep `last_run_at`, `next_run_at`, `occurrence_count`, dispatch state, and task status current; failed or rejected scheduled occurrences remain visible in `list_task_execution_runs`, and pre-start task failures persist a terminal reason on the task session.
- Worker schedule evaluation advances `next_run_at` from the base schedule slot, isolates invalid schedules without blocking later ones, and rejects partial schedule snapshots instead of dropping schedules from local state.

## [0.46.0](https://github.com/nenjo-ai/nenjo/compare/v0.45.0...v0.46.0) - 2026-12-13

### Added

- *(nenjo,worker)* bounded, page-cited PDF reads and context budget visibility ([#144](https://github.com/nenjo-ai/nenjo/pull/144))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

### Added

- Add the `read_pdf_pages` worker tool: bounded, page-cited reads of large PDF artifacts in chunks of at most 8 pages per call, with a `text` view (embedded text, no image route required) and an `image` view (page renders as typed model inputs).
- Inject a static `<context-budget>` guidance fragment once per session epoch as part of the session-control context (byte-stable for prompt caching). Each LLM call appends a compact `<context-budget>` control message (`scope="turn-usage"`) reporting window tokens, the configured compaction trigger percent, and estimated usage percent. Agents are instructed to persist progress to a workspace file or memory before compaction replaces older detail with summaries.
- `read_artifact` on a PDF now steers toward `read_pdf_pages`: the `view='text'` error names the paginated tool, and the `view='automatic'` attachment text for PDF artifacts appends one line pointing to it.

### Changed

- A current-turn PDF whose page count exceeds the configured inline limit no longer fails the request: the worker attaches nothing and instructs the agent to iterate with `read_pdf_pages`, write page-cited per-chunk notes to a workspace file or `save_memory`, and upload a large final report as an artifact instead of replying inline.

## [0.45.0](https://github.com/nenjo-ai/nenjo/compare/v0.44.0...v0.45.0) - 2026-12-11

### Added

- *(events,harness,nenjo)* persist every compaction level and report context usage ([#142](https://github.com/nenjo-ai/nenjo/pull/142))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.44.0](https://github.com/nenjo-ai/nenjo/compare/v0.43.0...v0.44.0) - 2026-12-07

### Other

- Make watch_execution_run cover task-runtime runs and wake wait on terminal ([#140](https://github.com/nenjo-ai/nenjo/pull/140))
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.43.0](https://github.com/nenjo-ai/nenjo/compare/v0.42.0...v0.43.0) - 2026-11-29

### Other

- Add agent session visibility: metadata + list/read/search tools ([#136](https://github.com/nenjo-ai/nenjo/pull/136))
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.42.0](https://github.com/nenjo-ai/nenjo/compare/v0.41.0...v0.42.0) - 2026-10-30

### Other

- Fix/context overflow compaction ([#133](https://github.com/nenjo-ai/nenjo/pull/133))
- update Cargo.toml dependencies
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.41.0](https://github.com/nenjo-ai/nenjo/compare/v0.40.0...v0.41.0) - 2026-10-22

### Added

- *(notifications)* let agents title notification conversations ([#130](https://github.com/nenjo-ai/nenjo/pull/130))

### Fixed

- *(worker)* re-initialize external MCP HTTP sessions after server ex… ([#129](https://github.com/nenjo-ai/nenjo/pull/129))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.40.0](https://github.com/nenjo-ai/nenjo/compare/v0.39.1...v0.40.0) - 2026-10-12

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))
- Replace pdf-extract with Pdfium for worker PDF text extraction ([#127](https://github.com/nenjo-ai/nenjo/pull/127))

### Changed

- Replaced `pdf-extract` with Google's Pdfium engine (via `pdfium-render`) for PDF text extraction in the worker. Malformed PDFs that previously crashed text extraction (e.g. Type3 fonts with missing glyph widths) no longer fail chat runs; extraction degrades to empty page text while rendered page images remain available. The worker image now bundles `libpdfium.so` (pinned to Chromium build 7881); set `NENJO_PDFIUM_LIBRARY` when running outside the image.

## [0.39.1](https://github.com/nenjo-ai/nenjo/compare/v0.39.0...v0.39.1) - 2026-10-02

### Added

- fetch voice input audio from platform object store ([#125](https://github.com/nenjo-ai/nenjo/pull/125))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.39.0](https://github.com/nenjo-ai/nenjo/compare/v0.38.0...v0.39.0) - 2026-10-01

### Added

- add worker-generated chat session titles ([#123](https://github.com/nenjo-ai/nenjo/pull/123))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.38.0](https://github.com/nenjo-ai/nenjo/compare/v0.37.0...v0.38.0) - 2026-09-29

### Other

- Jacob/boo 61 create scripting tool mcpscript runtimescript harnessscript ([#121](https://github.com/nenjo-ai/nenjo/pull/121))
- Fix/boo 60 delegated ability trace parenting ([#120](https://github.com/nenjo-ai/nenjo/pull/120))
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.37.0](https://github.com/nenjo-ai/nenjo/compare/v0.36.0...v0.37.0) - 2026-09-11

### Added

- add vLLM Responses streaming and harden ability execution ([#117](https://github.com/nenjo-ai/nenjo/pull/117))

### Fixed

- documentation checks ([#118](https://github.com/nenjo-ai/nenjo/pull/118))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.36.0](https://github.com/nenjo-ai/nenjo/compare/v0.35.0...v0.36.0) - 2026-09-11

### Fixed

- restructure concurrency limits and timeout configs ([#115](https://github.com/nenjo-ai/nenjo/pull/115))
- give cache dir permissions to nenjo user in docker image ([#114](https://github.com/nenjo-ai/nenjo/pull/114))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.35.0](https://github.com/nenjo-ai/nenjo/compare/v0.34.0...v0.35.0) - 2026-09-04

### Other

- Fix/knowledge scope ([#112](https://github.com/nenjo-ai/nenjo/pull/112))
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.34.0](https://github.com/nenjo-ai/nenjo/compare/v0.33.0...v0.34.0) - 2026-08-29

### Added

- added native support for parallel web search provider and web fetch provider ([#110](https://github.com/nenjo-ai/nenjo/pull/110))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.33.0](https://github.com/nenjo-ai/nenjo/compare/v0.32.0...v0.33.0) - 2026-08-29

### Added

- Added first-class vLLM provider support with streamed Chat Completions, configurable streaming behavior, model capability routing, and local endpoint support ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).
- Added bounded PDF input processing with native provider passthrough where available, embedded-text extraction, rendered-page vision fallback, deterministic derivative caching, and configurable resource limits ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).
- Added declarative task schedule configuration to `configure_task`, including enablement, IANA timezones, local start times, interval/daily/weekly/monthly/yearly/cron recurrence, and date- or occurrence-based end conditions ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).
- Added account- and API-key-bound worker enrollment storage so one worker identity can maintain isolated enrollments for multiple platform accounts ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).

### Changed

- Unified buffered and streaming chat execution behind typed chat handles and expanded turn, tool-call, session, and worker event delivery for reliable live output and durable finalization ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).
- Replaced operation-based manifest mutations with declarative configure documents for agents, abilities, commands, context blocks, domains, and routines. Omitted fields are preserved, `null` clears nullable fields, assignment arrays replace existing assignments, and successful writes return the canonical saved document ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).
- Allowed agent model and MCP-server assignments to use the standard configure path while leaving managed-resource authorization to the platform edit policy ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).
- Reworked routine configuration and execution around typed routine configuration, explicit entry steps and handoff data, stronger graph validation, human-step routing, and checkpointed gate retry limits ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).
- Task reads and configure responses now return normalized schedule state, including enabled status, occurrence count, and next/last run timestamps; omitting a schedule preserves it and passing `null` removes it ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).

### Security

- Bound enrollment refreshes and encrypted key material to the authenticated account/API-key pair to prevent one selected platform account from reading another account's local enrollment ([#108](https://github.com/nenjo-ai/nenjo/pull/108)).

## [0.32.0](https://github.com/nenjo-ai/nenjo/compare/v0.31.0...v0.32.0) - 2026-08-17

### Fixed

- open router transcription audio ([#104](https://github.com/nenjo-ai/nenjo/pull/104))

### Other

- Feat/human in the loop ([#105](https://github.com/nenjo-ai/nenjo/pull/105))
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.31.0](https://github.com/nenjo-ai/nenjo/compare/v0.30.0...v0.31.0) - 2026-07-23

### Other

- Fix/package installer dependencies ([#102](https://github.com/nenjo-ai/nenjo/pull/102))
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.30.0](https://github.com/nenjo-ai/nenjo/compare/v0.29.0...v0.30.0) - 2026-07-20

### Added

- add native agent browser support ([#99](https://github.com/nenjo-ai/nenjo/pull/99))

### Fixed

- host file system and async op tool improvements  ([#100](https://github.com/nenjo-ai/nenjo/pull/100))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.29.0](https://github.com/nenjo-ai/nenjo/compare/v0.28.0...v0.29.0) - 2026-07-18

### Added

- add task inbox for sole scheduling owner ([#97](https://github.com/nenjo-ai/nenjo/pull/97))

## [0.28.0](https://github.com/nenjo-ai/nenjo/compare/v0.27.2...v0.28.0) - 2026-07-15

### Added

- add support for voice transcription ([#95](https://github.com/nenjo-ai/nenjo/pull/95))

## [0.27.2](https://github.com/nenjo-ai/nenjo/compare/v0.27.1...v0.27.2) - 2026-07-12

### Fixed

- use user role instead of developer for steering ([#93](https://github.com/nenjo-ai/nenjo/pull/93))

## [0.27.1](https://github.com/nenjo-ai/nenjo/compare/v0.27.0...v0.27.1) - 2026-07-12

### Fixed

- set developer role support to false ([#91](https://github.com/nenjo-ai/nenjo/pull/91))

## [0.27.0](https://github.com/nenjo-ai/nenjo/compare/v0.26.0...v0.27.0) - 2026-07-12

### Fixed

- allow coexistence of multiple versions of a package ([#87](https://github.com/nenjo-ai/nenjo/pull/87))
- remove version from non dep resources ([#89](https://github.com/nenjo-ai/nenjo/pull/89))

### Other

- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.26.0](https://github.com/nenjo-ai/nenjo/compare/v0.25.0...v0.26.0) - 2026-07-08

### Added

- improved knowledge search ([#85](https://github.com/nenjo-ai/nenjo/pull/85))

## [0.25.0](https://github.com/nenjo-ai/nenjo/compare/v0.24.0...v0.25.0) - 2026-07-07

### Added

- Package runtime arguments for package-authored prompts, including typed `text`, `markdown`, `xml`, and `json` values, declared `args.*` selectors, provider-level bindings, and per-run bindings ([#83](https://github.com/nenjo-ai/nenjo/pull/83)).
- Worker package graph argument sync so platform-supplied org bindings are persisted with installed platform packages and loaded into the runtime provider after `package.graph_changed` ([#83](https://github.com/nenjo-ai/nenjo/pull/83)).
- External package dependency resolution across registries, including scoped dependency names, package source overrides, and package graph validation for external dependencies ([#82](https://github.com/nenjo-ai/nenjo/pull/82)).
- Routine package validation support for slug-based agent step references with ambiguity checks ([#83](https://github.com/nenjo-ai/nenjo/pull/83)).

### Changed

- Hardened `nenpm` provider source fetching for GitHub-backed registries with archive downloads, fetch limits, stale temporary directory cleanup, branch/tag ref handling, and unauthenticated retry behavior for public repositories ([#83](https://github.com/nenjo-ai/nenjo/pull/83)).
- Locked installs can now materialize from `nenpm.lock.yml` without reloading package registries, reducing drift between platform and worker package graph installs ([#83](https://github.com/nenjo-ai/nenjo/pull/83)).
- Prompt construction now returns errors instead of panicking when runtime argument bindings are missing or invalid.

### Fixed

- Updated Rayon's transitive Crossbeam dependencies so `crossbeam-epoch` resolves to `0.9.20` instead of the vulnerable `0.9.18`.

### Other

- update Cargo.toml dependencies

## [0.24.0](https://github.com/nenjo-ai/nenjo/compare/v0.23.0...v0.24.0) - 2026-07-01

### Fixed

- manifest caching and access policy ([#80](https://github.com/nenjo-ai/nenjo/pull/80))

## [0.23.0](https://github.com/nenjo-ai/nenjo/compare/v0.22.0...v0.23.0) - 2026-06-30

### Added

- Custom handoff JSON schema validation for routine edges and route outputs ([#78](https://github.com/nenjo-ai/nenjo/pull/78))
- Payload-aware context compaction to keep provider request bodies under a configurable byte budget ([#78](https://github.com/nenjo-ai/nenjo/pull/78))

### Changed

- Reworked routine routing and execution across agent, gate, council, fan-out, fan-in, retry, and failure flows ([#78](https://github.com/nenjo-ai/nenjo/pull/78))
- Expanded routine/task runtime event coverage and worker event bridging ([#78](https://github.com/nenjo-ai/nenjo/pull/78))
- Hardened related worker tools and package routine validation behavior ([#78](https://github.com/nenjo-ai/nenjo/pull/78))

## [0.22.0](https://github.com/nenjo-ai/nenjo/compare/v0.21.0...v0.22.0) - 2026-06-25

### Fixed

- add explicit hand off instructions in mcp tool surface ([#76](https://github.com/nenjo-ai/nenjo/pull/76))

## [0.21.0](https://github.com/nenjo-ai/nenjo/compare/v0.20.0...v0.21.0) - 2026-06-24

### Other

- Fix/cancellation ([#74](https://github.com/nenjo-ai/nenjo/pull/74))
- Finalized core feature improvements ([#56](https://github.com/nenjo-ai/nenjo/pull/56))

## [0.20.0](https://github.com/nenjo-ai/nenjo/compare/v0.19.0...v0.20.0) - 2026-06-23

### Added

- support agent to agent delegation ([#72](https://github.com/nenjo-ai/nenjo/pull/72))

### Fixed

- update `quinn-proto` to 0.11.15 to address RUSTSEC-2026-0185 ([#72](https://github.com/nenjo-ai/nenjo/pull/72))

## [0.19.0](https://github.com/nenjo-ai/nenjo/compare/v0.18.0...v0.19.0) - 2026-06-20

### Added

- Explicit chat response handling and turn input plumbing for runtime and worker chat flows ([#70](https://github.com/nenjo-ai/nenjo/pull/70))

### Fixed

- Preserve command content sidecars through package resolution, lockfiles, installs, and worker assembly ([#70](https://github.com/nenjo-ai/nenjo/pull/70))
- Reject zero interval routine schedules instead of accepting invalid configs ([#70](https://github.com/nenjo-ai/nenjo/pull/70))
- Include loader type context in provider manifest load errors ([#70](https://github.com/nenjo-ai/nenjo/pull/70))

## [0.18.0](https://github.com/nenjo-ai/nenjo/compare/v0.17.0...v0.18.0) - 2026-06-19

### Added

- Native Nenjo slash commands, including command manifests, platform MCP tooling, secure command sync, and worker-side command execution ([#67](https://github.com/nenjo-ai/nenjo/pull/67))
- Platform-backed handling for sensitive manifest instructions, including agent heartbeat instructions, cron routine task content, and routine step instructions ([#68](https://github.com/nenjo-ai/nenjo/pull/68))
- Stable routine step session ids so repeated routine loops preserve each step's transcript and tool context ([#68](https://github.com/nenjo-ai/nenjo/pull/68))
- Push notification tooling that supports recipient lookup, notification listing, user-scoped sends, and source session ids for follow-up chat context ([#68](https://github.com/nenjo-ai/nenjo/pull/68))

### Changed

- Routine manifests now retain cron task metadata and step instructions in the local manifest while platform sync keeps the persisted payload shape aligned ([#68](https://github.com/nenjo-ai/nenjo/pull/68))
- Notification tool descriptions now hide platform implementation details and expose only the agent-facing list, recipient lookup, and send workflows ([#68](https://github.com/nenjo-ai/nenjo/pull/68))

## [0.17.0](https://github.com/nenjo-ai/nenjo/compare/v0.16.0...v0.17.0) - 2026-06-18

### Added

- support model native tools for xai ([#65](https://github.com/nenjo-ai/nenjo/pull/65))

## [0.16.0](https://github.com/nenjo-ai/nenjo/compare/v0.15.0...v0.16.0) - 2026-06-16

### Added

- *(secure-bus)* enforce require-secured-commands config flag ([#63](https://github.com/nenjo-ai/nenjo/pull/63))


## [0.15.0](https://github.com/nenjo-ai/nenjo/compare/v0.14.0...v0.15.0) - 2026-06-14

### Added

- KnowledgePackLoader for dynamic pack discovery and always-on `list_knowledge_packs` tool
- Manifest resource contract for knowledge documents with inline edges in events and worker
- ProjectDetailRecord for REST settings surface and project settings loading in worker
- Async operations support for abilities; improved MCP tooling for abilities, domains, and context blocks

### Changed

- Manifest contract wire types: introduced wire module foundation, record types for resources (including KnowledgePackRecord, ContextBlockRecord, ProjectDetailRecord); completed worker/platform sync and API client consumption of records; removed knowledge_contract compatibility shim and legacy knowledge read backend/helpers
- Library/knowledge alignment: renamed pack_id to pack_slug, reconciled doc UUIDs, centralized discovery and paths, normalized write refs and exposed edge slugs in search, removed pack status from wire types; removed library manifest read tools and `library:read` scope; consolidated wire types in knowledge_contract
- Platform client: added retry policy; refactored subscribe and respond to use org id
- Removed uuids completely and tightened backend to worker contracts
- Moved abilities to async operations; various mcp and manifest tooling improvements

### Fixed

- Worker knowledge sync to only uploaded library knowledge from platform; sync between platform and local cache
- Project settings load from ProjectDetailRecord; resource id sidecar on slug rename/delete
- Domain prompt updates; provider knowledge prompt vars refresh from pack loader
- Agent manifest tooling; manifest tooling fixes

## [0.14.0](https://github.com/nenjo-ai/nenjo/compare/v0.13.0...v0.14.0) - 2026-06-07

### Added

- enable raw web fetch for packages & plugins ([#59](https://github.com/nenjo-ai/nenjo/pull/59))

## [0.13.0](https://github.com/nenjo-ai/nenjo/compare/v0.12.0...v0.13.0) - 2026-06-06

### Added

- bundle `nenjo`, `nenpm`, and `nenjoup` in binary release artifacts
- add binary bundle update commands and update-available notices
- add cron task and heartbeat instructions
- add create knowledge pack MCP tooling
- add encrypted push notifications
- add Claude plugin support
- add chat with councils
- support context block imports of other context blocks

### Changed

- `nenpm update` now updates the installed binary bundle; use `nenpm upgrade`
  to re-resolve package dependencies and rewrite `nenpm.lock.yml`
- `nenpm upgrade` now keeps locked packages within their current major version
  by default; use `nenpm upgrade --major` for explicit major upgrades

### Fixed

- fix routine task execution with git repo
- fix cron routine execution

## [0.12.0](https://github.com/nenjo-ai/nenjo/compare/v0.11.0...v0.12.0) - 2026-05-17

### Added

- add workspace library knowledge packs ([#48](https://github.com/nenjo-ai/nenjo/pull/48))
- improved abilites, domains, and turn loop events
- added configurable nenjo dir
- git worktree isolation, agent identity tracking, and config-driven git identity
- improve memory and resource system
- per user nat account isolation
- inject chat message into agent prompt, harden config defaults, add worker ping
- add nenjo

### Fixed

- release worker to crates io ([#31](https://github.com/nenjo-ai/nenjo/pull/31))
- concurrency nonce for manifest sync
- propagate custom workspace dir
- address dependabot and codeql findings
- nenjo git config stays local
- clean up log output
- ability and domain scoping
- pass manifest into use_ability

### Other

- Feat/packages and plugins ([#51](https://github.com/nenjo-ai/nenjo/pull/51))
- refactor folder structure for mems and res
- add release workflows

## [0.11.0](https://github.com/nenjo-ai/nenjo/compare/v0.10.0...v0.11.0) - 2026-05-04

### Added

- token usage metrics, delegate to enhancment, nats connection info in bootstrap

### Other

- Big changes ([#44](https://github.com/nenjo-ai/nenjo/pull/44))

## [0.10.0](https://github.com/nenjo-ai/nenjo/compare/v0.9.0...v0.10.0) - 2026-04-12

### Added

- send stream events to steam subject ([#39](https://github.com/nenjo-ai/nenjo/pull/39))

### Other

- Session store api ([#38](https://github.com/nenjo-ai/nenjo/pull/38))

## [0.9.0](https://github.com/nenjo-ai/nenjo/compare/v0.8.0...v0.9.0) - 2026-04-11

### Added

- add agent heartbeats ([#35](https://github.com/nenjo-ai/nenjo/pull/35))

### Other

- reduce log contents ([#36](https://github.com/nenjo-ai/nenjo/pull/36))

## [0.8.0](https://github.com/nenjo-ai/nenjo/compare/v0.7.1...v0.8.0) - 2026-04-11

### Fixed

- e2e test all model providers ([#33](https://github.com/nenjo-ai/nenjo/pull/33))

## [0.7.1](https://github.com/nenjo-ai/nenjo/compare/v0.7.0...v0.7.1) - 2026-04-10

### Added

- added configurable nenjo dir

### Fixed

- release worker to crates io ([#31](https://github.com/nenjo-ai/nenjo/pull/31))
- address dependabot and codeql findings
- clean up log output

## [0.7.0](https://github.com/nenjo-ai/nenjo/compare/v0.6.0...v0.7.0) - 2026-04-09

### Added

- improved abilites, domains, and turn loop events

## [0.6.0](https://github.com/nenjo-ai/nenjo/compare/v0.5.0...v0.6.0) - 2026-04-05

### Fixed

- propagate custom workspace dir

## [0.5.0](https://github.com/nenjo-ai/nenjo/compare/v0.4.0...v0.5.0) - 2026-04-05

### Added

- git worktree isolation, agent identity tracking, and config-driven git identity

### Fixed

- address dependabot and codeql findings
- clean up log output

### Other

- refactor folder structure for mems and res

## [0.4.0](https://github.com/nenjo-ai/nenjo/compare/v0.3.2...v0.4.0) - 2026-04-04

### Added

- improve memory and resource system

## [0.3.2](https://github.com/nenjo-ai/nenjo/compare/v0.3.0...v0.3.2) - 2026-04-03

### Fixed

- try force 0.3.2

### Other

- consolidate releases, tags, and changelogs
- release v0.3.1

## [0.3.1](https://github.com/nenjo-ai/nenjo/compare/v0.3.0...v0.3.1) - 2026-04-03

### Fixed

- try force 0.3.2
