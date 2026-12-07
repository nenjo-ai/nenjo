# Runtime execution watch semantics

`watch_execution_run` registers a model-visible `task_execution` async operation for
an execution owned by this worker. Two durable sources are covered:

- **Routine executions** — the local routine engine registry tracks per-step progress
  (`total_steps`, step events) for routine-targeted executions. Watches prefer this
  source and fall back to the task-runtime inbox when no routine entry exists.
- **Task-runtime invocations** — the local, file-backed task-runtime inbox tracks
  lifecycle transitions for manual, retry, and scheduled `task.execute` commands,
  whatever their target (routine or direct agent). A watch on a task-runtime receipt
  subscribes to `Running` and `WaitingForHuman` states with `total_steps=1`; `Queued`
  receipts are not watchable yet, and terminal receipts cannot be watched.

The same `watch_execution_run` tool and `task_execution` operation kind serve both
kinds of run. The agent should call `wait({ "kind": "task_execution", "seconds": N })`
afterwards; progress ticks stay quiet until the run finishes. `WaitingForHuman` is a
resumable, terminal-like condition: it wakes `wait` as a `needs_input` signal instead
of completing the operation.

Watching the same run twice returns `{"result_type": "already_watching"}` with the
existing `operation_id` instead of registering a second operation.

Watches only follow runs this worker owns. When no local task-runtime receipt or
routine execution exists, or the run is not watchable, the tool fails with a typed
error naming the reason:

- `queued` — the run was accepted but has not started; retry after dispatch.
- `already_terminal` — the run reached a terminal state before the watch attached.
- `not_owned` — no local task inbox item and no active local routine execution for
  the run id; it may be queued, assigned to another worker, already pruned, or a
  run this worker does not own (for example a target the worker does not drive).

Multi-worker deployments may receive a `not_owned` answer for a run another worker
owns; watching cross-worker runs is out of scope.
