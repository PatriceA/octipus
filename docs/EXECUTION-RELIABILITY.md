# Execution reliability

This guide explains cancellation, tool permissions and restart reconciliation for operators and contributors working with the Rust backend.

## Runtime behavior

- Tool dispatch checks cancellation before internal tools, parallel child
  groups and execution after asynchronous permission or hook work. Cancellation
  travels through a runtime execution scope, rather than serialized agent data.
- Shell tools pass that signal to the subprocess runner. A cancelled call does
  not start a new subprocess; a running local command is terminated with its
  process group. Deadlines still apply when the immediate child has exited but
  descendants retain its output pipes.
- Failed shell commands appear as failures and retain their diagnostic output.
  Expected nonzero outcomes, such as grep finding no matches, remain distinct
  from errors.
- Shutdown waits for worker execution and tool batches to settle, including
  workers removed from the visible registry. This wait is bounded; the result
  reports work that remains unsettled when the deadline expires.
- Cancellation during final synthesis cannot overwrite stopped status with
  completed status. Native workers release permission subscriptions when their
  run ends.
- Approval creation and waiting follow cancellation, including cancellation
  during database insertion and vendor CLI permission requests. An early answer
  or cancellation is retained until the caller consumes it.
- Audit logging failures after a saved approval decision or a successful action
  are logged separately. They do not turn that action into a contradictory tool
  failure or leave the approval waiter blocked. The audit record itself can
  still be missing; these changes do not add durable audit retries.

## Automated checks

The regression tests exercise production worker, executor and middleware code
with controlled providers and repository failures. Database-backed tests use
PostgreSQL. Shell checks include
real local subprocesses and a check that pre-aborted execution never calls spawn.

| Area | Evidence |
| --- | --- |
| Dispatch after cancellation | Internal tools, parallel groups, cancellation between calls and during a pre-tool hook |
| Middleware cancellation | An abort during auditing prevents a real filesystem write |
| Approvals | Creation/decision audit failures, cancellation during insertion, early cancellation, parent cancellation, CLI signal propagation |
| Shell | Actual executor-to-middleware-to-process cancellation, deadlines with surviving descendants, pre-aborted no-spawn check |
| Terminal state | Cancellation during child-result synthesis and a provider returning after cancellation cannot complete the worker |
| Shutdown | Status becoming stopped before execution settles, bounded waits, removed workers still draining |
| Restart reconciliation | Persisted interrupted pipeline fixtures become paused/resumable; completed pipelines stay completed; live stages reset |
| Permissions and persistence | Existing real-middleware authorization, workspace, tenant isolation and task-state repository tests |

See [tool recovery](../rust/crates/octipus-tools/src/recovery.rs), the [agent runtime](../rust/crates/octipus-agent/src), and [API integration tests](../rust/crates/octipus-api/tests) for implementation and verification.

## Recovery limits

Run one active backend per database. Startup reconciliation does not establish ownership leases between backend instances, so a second instance can invalidate active work.

An interrupted stage can run again after resume. External actions may succeed before their results reach the journal. [Action recovery](ACTION-RECOVERY.md) describes the approval required for unresolved mutations and pipeline replay.

Cancellation stops local shell process groups. Work already submitted to a remote service can continue after cancellation or shutdown.

**Last updated 2026-12-21.** Checked against the Rust source and local documentation links. Runtime examples were not executed.
