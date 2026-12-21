# bc9cb17d — 3j-3b-2 Dark agent persistence

Item `bc9cb17d-46a1-4710-9f84-0c291056ceae`. Dark port: `native-routes.json`, `src/`, `mcp-server/` and `web/` are unchanged, and no Node bridge was added.

## Completed work

- `rust/crates/octipus-agent/src/persistence/mod.rs` (new) adds `AgentPersistence`, a single ordered writer task attached to `AgentManager`. It writes:
  - the spawn: session context `activeAgentId`/`currentTopic`, audit `agent_spawned`, and an `agents` row with Node's metadata, source and origin;
  - one `agent_events` row per buffered event (not `text_delta`). Nothing is written for content-storage-off sessions;
  - the terminal update plus audit `agent_completed`/`agent_failed`. A stop is not audited, as in Node;
  - the zombie-row stop (`Stopped manually (not in memory)`);
  - the DB cascade over `swarm_nodes.parent_node_id` (`cascade_cancelled_from_ancestor`).

  The same file also has:
  - `create_root_node`/`finish_root_node`, `cleanup_stale_agents`, `delete_events_older_than`;
  - `boot()`, which runs in Node's order: release orphaned permission requests, clean up stale agents, delete events older than one day, run the `start_at_boot` reaper first pass, then `reconcileAllIncomplete`;
  - `resolve_agent_origin`/`source_for_channel`;
  - `HubSwarmEvents`, which implements `SwarmEvents` and forwards to the Hub.
- `rust/crates/octipus-agent/src/agent_manager.rs` adds:
  - the new `SpawnOptions` fields: model name, run id, origin, content-storage-off, companion briefing, dispatch id, execution environment;
  - companion-briefing muting: events are persisted but not forwarded;
  - `spawn_admitted` with the `SpawnAdmission` seam: real-user check, concurrent-agent quota, and the spend budget (Exceeded refuses, Unavailable warns);
  - `stop_all(timeout, silence_listeners)`;
  - `recheck_environments`;
  - a stop hook;
  - billable-token and activity tracking;
  - `impl swarm::Workers for AgentManager`.
- `rust/crates/octipus-agent/src/permissions.rs` (new) adds `PermissionManager`:
  - `request_approval`, which installs the prepared waiter before notifying listeners;
  - `wait_for_approval`, which has no TTL, as in Node;
  - owner-checked `approve`/`deny` and `resolve_as_admin` (D9);
  - `cancel_waits`, `expire_for_user*` and `release_orphaned_requests`;
  - audit `permission_requested`/`granted`/`denied`;
  - `pending_view`/`respond_view` route bodies (dark);
  - `bridge_permissions`, which publishes Node's event-bridge shapes on the Hub, cancels waits on stop, and drives `set_blocked`.
- `rust/crates/octipus-agent/src/narration.rs` (new) adds the narration bridge, which publishes `swarm.narration` with `{text, sourceEventId, sourceEventType}`. It also adds `PgNarrationSource`, which reads session owner and profile facts.
- `rust/crates/octipus-agent/src/runner.rs` is outside the item's `touches` (deliberate). The loop now emits Node's two thoughts: `{model, messageCount}` before each model call, and `{text, truncated}` for non-empty assistant content. It also reports billable tokens to the handle. Without these thoughts the `agent_events` rows cannot match Node. `tests/root_turn_runtime.rs` was updated for the extra events. No other lane touches these two files.

## Acceptance evidence

All of these tests are in `rust/crates/octipus-agent/tests/agent_persist_pg.rs`, on a real Postgres container with the repository migrations, and use the Node peer `tests/agent-persist-peer.ts` (tsx) where noted.

1. **Row parity for the recorded gateway-ws turn.**
   - `fixture_matches_the_conformance_baseline`: `fixtures/agent-rows-node.json` equals the session-220 rows of `conformance/baseline/25-gateway-ws.json` (not re-recorded).
   - `writes_the_node_recorded_turn_rows`: Rust spawn + events + completion produce an empty normalized diff against those rows (`agents`, `agent_events`, `swarm_nodes`, `audit_log`, session context).
   - `the_live_loop_writes_the_same_rows_but_its_prompt_shape`: the real `AgentLoop` produces the same rows. The one exception is `messageCount` 2 vs Node 3; see Deviations.
   - `stops_zombies_and_cascades_over_swarm_nodes` and `failures_storage_off_and_companion_briefings_write_like_node` cover the remaining spawn, stop and cascade paths.
2. **Boot reaper.** `boot_reconciles_a_crashed_ledger_like_node` seeds a crashed ledger. It contains an orphaned permission request, a stale running agent, an old event, two lost workers (one of them back-dated 1 h), a detached uncollected child, and an incomplete root. The test runs Node's boot through the peer and Rust's `boot()` on identical copies. Both match `fixtures/agent-persist-boot.json` (released 1, stale 1, deleted 1, reaped 2, uncollected detached 1, resumed roots 1 / reconciled 1) and both leave the same tables.
3. **Permission round trip.** `permission_round_trip_matches_node` runs request → approve/deny/admin resolve/expire against the Node `PermissionManager` and the Rust one. Listener events, answers, `permission_requests` rows, audit rows and the Hub (`permission.request`/`permission.resolved`) shapes are equal. The test also covers an answer that arrives before the wait starts, and the release of a zombie (ghost) request.
4. **Gates.** See the gate record below.

## Deviations and scope cuts

- `messageCount` is 2 in Rust and 3 in Node because of the C3 install-prefix split in prompt composition. The owner is 3j-3b-3 (`b04ea41d`). The live-loop test asserts 2 and patches the value before it compares rows.
- `root_turn.rs` is not yet wired to `create_root_node`/`finish_root_node`, `origin`, `run_id` or `model_name`. That file belongs to 3j-3b-3 (`b04ea41d`). The functions are public and tested here.
- Only the `SpawnAdmission` seam exists. The concrete quota and spend-budget providers (`security/quotas.ts`, `spend-budgets.ts`) are not ported; they go to the agent/gateway routes owner 3k-2 (`c9764a53`).
- The permission route handlers are bodies only (`pending_view`/`respond_view`). 3j-3b-5 mounts them.
- Not ported:
  - the permission rule engine `check`;
  - FCM push;
  - the CLI-question answer check;
  - `acknowledgeRecoveryApproval`;
  - `completionReason`/`failureReason` agent metadata;
  - the persona YAML registry loader (`PgNarrationSource` takes the presets map).

## Next-stage instructions

- 3j-3b-3 (`b04ea41d`): in `root_turn.rs`, call `create_root_node` before the turn and `finish_root_node` after it, and pass `origin`, `run_id` and `model_name` in `SpawnOptions`. Then remove the `messageCount` patch in `the_live_loop_writes_the_same_rows_but_its_prompt_shape`.
- Gateway boot: call `persistence::boot()` after `AgentPersistence::attach`, `bridge_permissions` and `install_narration_bridge`. Pass `HubSwarmEvents` to the swarm store.

## Implementation gate record

Base `HEAD` before this commit: `be3fea9d3626675276bc308aed8f48e095325f4a`. The commands ran from `rust/` on the working tree that is committed with this handoff.

| Command | Exit |
|---|---|
| `cargo fmt --all --check` | 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 |
| `cargo deny check` | 0 |
| `cargo nextest run -p octipus-agent -p octipus-db --no-fail-fast` | 0 — 368 run, 368 passed, 10 skipped; all 9 `agent_persist_pg` tests passed |

Per D11, the full workspace suite was not run in this implementation stage.

## Known-issue candidates

None found.

## Parked follow-ups

- `rust/crates/octipus-agent/src/permissions.rs`: port the rule engine `check` and FCM push once a consumer needs them.
- `rust/crates/octipus-agent/src/narration.rs`: add a persona YAML registry loader in place of the injected presets map.
- `rust/crates/octipus-agent/src/persistence/mod.rs`: write the `completionReason`/`failureReason` metadata keys on terminal updates.

## Testing stage — 2026-12-08

Added six tests in `rust/crates/octipus-agent/tests/agent_persist_pg.rs`:

- `spawn_admission_short_circuits_quota_and_preserves_capacity`: quota rejection skips spend checks and registry mutation; a created worker occupies the last slot; stopping it permits replacement.
- `permission_waits_keep_agent_blocked_until_last_scoped_resolution`: two waits share one worker; a foreign owner cannot answer; the first answer leaves the worker blocked; scoped expiry releases only the intended user's remaining wait.
- `permission_cancel_timeout_invalid_ids_and_expiry_fail_closed`: pre-cancelled creation, cancellation while waiting, explicit timeout, malformed/unknown ids, expired deadlines and owner denial.
- `permission_admin_respects_shared_workspace_and_expiry_scope`: personal admin approval, rejection of both admin answers for shared-workspace requests (explicit stamp and inherited session workspace), tenant-scoped expiry and repeated expiry.
- `permission_batch_benchmark_and_competing_answers_settle_once`: 16 isolated request/competing-answer/wait flows, exactly one winning answer and audit row per request. Both scheduler outcomes are accepted; no wall-clock threshold.
- `permission_cancel_during_creation_expires_row_without_notifying_clients`: stop deterministically when the wait-state listener runs, before creation finishes; require an expired row and no client request notification.

### Bug found and fixed

Medium severity: cancellation after waiter installation and during the creation audit returned `StoppedWhileCreating` but left the durable approval row pending. Node installs an abort-aware prepared Promise; Rust's prepared receiver does not poll the token. The regression above failed before the fix with `left: ["pending"]`, `right: ["expired"]`. The post-audit cancellation branch now expires the row before settling/discarding the waiter. All 15 persistence tests subsequently passed.

The new shared-workspace test initially used an invalid fixture (shared workspaces require `user_id IS NULL`); corrected the fixture, without changing production schema or admin policy.

### Scope and limits

Dark ownership remains unchanged; no native-route registry, Node source, baseline, web or TUI change. Existing message-count normalization and the named follow-up owners above remain in force. Route-body and Hub tests verify the dark component; this stage does not claim that HTTP routes or gateway boot have been mounted. Rust line/branch coverage was not collected.

Conformance coverage is contract coverage: HTTP 635/797 (79.7%), client WS 26/26, server WS 24/24, MCP 88/88. `npm run coverage` passed the native-group ratchet. The measured permission batch took 1.056506397 s for 16 flows (database startup excluded, observational only).

### Test environment recovery

Installed lockfile dependencies under `mcp-server/` and `conformance/`; no manifest or lockfile edits. MCP build first exited 2 with missing `@modelcontextprotocol/sdk` imports, then exited 0 after `npm ci --prefix mcp-server --ignore-scripts`. Conformance typecheck first exited 1 for the same missing local SDK, then exited 0 after `npm ci --ignore-scripts` in `conformance/`.

Detached gate launches inherit the shell tool's private temporary directory, which disappears when the launch command exits. Initial workspace runs failed with `PathError ... /tmp/octipus-owned-temp-1000/... No such file or directory`. Passing TMPDIR in the tool's `env` did not override its private directory. Passing non-secret TMPDIR/TEMP/TMP assignments through `env` inside the gate command did: the formerly failing `octipus::process::cli_shell_guard_allows_public_reads_and_fails_open_on_invalid_input` passed (1 passed, 11 skipped, exit 0; run `20261208T120516Z-585589-14779`).

The first persistent directory, `rust/target/qa-bc9cb17d-tmp`, was too long for Chromium's Unix socket and Node's tsx pipe (`Socket path too long`, `listen EINVAL`), and its ignored location changed the plain-directory symbol-index fixture. Short `<worktree>/.q` fixed those probes (7 passed, exit 0, cleanup ok; `20261208T121103Z-837986-25656`), but being inside a Git checkout also changes discovery of a project for filesystem writes and the answer for a deliberately non-repository Git fixture. These were setup failures, not permission regressions. `.q` was removed after its runs stopped.

Correct launch: call the registered `shell__run_background` with `scripts/gate-run.sh run -- cargo nextest run --workspace --no-fail-fast --test-threads 16`, cwd this worktree's `rust/`. The parent waits for the detached gate, keeping the tool-managed short temporary directory alive for the entire test lifetime; no temporary-directory override is needed. A foreground `gate-run.sh run` probe of `binary(filesystem_parity) | binary(git_parity)` passed all 14 tests, 2 skipped, exit 0, cleanup ok (`20261208T121730Z-1151166-32381`). No shared checkout or hardcoded host `/tmp` is used.

The first default-parallelism workspace supervisor was lost; `stop` recorded exit 137 and cleanup `ok` (`20261208T114305Z-921170-17215`). Its log contained a missing MCP bridge build and a resource-exhaustion fork error, not a completed test summary. Later obsolete final-tree launches were explicitly interrupted and cleaned (`20261208T120202Z-416750-8484`, `20261208T120418Z-539643-11393`, `20261208T120648Z-599717-25359`, `20261208T121144Z-868738-20192`: exit 143, cleanup `ok`). Their partial test output is retained, not counted as successful workspace verification.

## Gate record

Tested base HEAD: `7b8650c1ea69efcc15fec32b7481008006b5827a`, plus this stage's changes. Final workspace run `20261208T121752Z-1168998-31337` exited 0 with cleanup `ok`: **1813 passed, 0 failed, 43 skipped** in 614.123 s. The committed HEAD is reported in the pipeline handoff and recorded after commit in that run's `verified-head` file; the tracked note cannot contain its own commit hash.

| Directory / command | Exit | Evidence |
|---|---:|---|
| rust/: `cargo fmt --all --check` | 0 | No output; checked again after the fix |
| rust/: `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Final run `20261208T120026Z-334354-32333`, cleanup ok |
| rust/: `cargo deny check` | 0 | advisories, bans, licenses, sources ok; repeated after the fix |
| rust/: `cargo nextest run -p octipus-agent --test agent_persist_pg --no-fail-fast --test-threads 2 --success-output immediate` | 100, then 0 | Initial 13: 12 passed, 1 invalid fixture; final 15: 15 passed, 0 skipped, cleanup ok (`20261208T120026Z-334583-32152`) |
| rust/: `cargo nextest run -p octipus-agent --test agent_persist_pg permission_cancel_during_creation --no-fail-fast` | 100 | Before fix: 0 passed, 1 failed, 14 skipped; cleanup ok (`20261208T115944Z-299370-11760`) |
| rust/: `cargo nextest run -p octipus-agent -p octipus-db --no-fail-fast --test-threads 4 --success-output immediate` | 0 | Intermediate tree, before the cancellation regression/fix: 373 passed, 10 skipped, cleanup ok (`20261208T115903Z-259482-29137`) |
| rust/: `cargo nextest run --workspace --no-fail-fast --test-threads 8` | 100 | Baseline: 1807 run, 1786 passed, 21 failed, 43 skipped, cleanup ok (`20261208T115528Z-36109-30922`). Missing temporary paths, plus task-topic assertions `extra notifications appeared` (5 vs 1) and `only 0 of 5 notifications`; retained failed evidence |
| rust/: `cargo nextest run --workspace --no-fail-fast` | 137 (lost supervisor) | Initial default-parallelism run; no final test count; cleanup ok after stop |
| rust/: `cargo nextest run --workspace --no-fail-fast --test-threads 16` | 143 for each interrupted setup run | Four launch attempts listed above; partial output retained; cleanup ok for each |
| rust/: `cargo nextest run --workspace --no-fail-fast --test-threads 16` | 0 | Final tree via managed background `gate-run.sh run`: 1813 passed (2 slow), 0 failed, 43 skipped; cleanup ok (`20261208T121752Z-1168998-31337`) |
| rust/: `cargo nextest run -p octipus --test process cli_shell_guard_allows_public_reads_and_fails_open_on_invalid_input` | 0 | Long persistent scratch probe: 1 passed, 11 skipped; cleanup ok |
| rust/: `cargo nextest run --workspace -E "test(indexes_a_plain_directory) \| binary(cli_agent_parity) \| (binary(browser_parity) & test(rust_matches_the_recorded_fixture))" --no-fail-fast --test-threads 4` | 0 | Short `.q` scratch probe: 7 passed, 1849 skipped; cleanup ok |
| rust/: `cargo nextest run --workspace -E "binary(filesystem_parity) \| binary(git_parity)" --no-fail-fast --test-threads 4` | 0 | Managed scratch probe: 14 passed, 2 skipped; cleanup ok |
| conformance/: `npm test` | 0 | 394 passed, 0 failed |
| conformance/: `npm run lint` | 0 | 93 files checked, no fixes |
| conformance/: `npm run typecheck` | 1, then 0 | Missing SDK before dependency installation; no errors after |
| conformance/: `npm run coverage` | 0 | Contract counts above; native-group ratchet passed |

No full conformance compare was run in this dark item; Node fixture/peer parity was exercised by the persistence suite.

Final resource verification: all 16 stage gate runs have `cleanup=ok`; `docker ps -a --filter label=octipus-gate-run=<id> --format '{{.Names}}'` exited 0 with empty output for each id. A `/proc` check of process cwd/command-line references to this worktree returned `[]` (excluding the inspection process and its ancestors). Stage-created `.q` and `rust/target/qa-bc9cb17d-tmp` scratch directories were removed. Durable gate logs remain under ignored `rust/target/gate-runs/` for review. No push or GitHub action occurred.

### Parked testing follow-ups

- Conformance lockfile installation reported one critical audit finding. No dependency upgrade was attempted in this bounded persistence item; this is not a Rust `cargo deny` finding.

## Address review (code review of df9a6f91)

Two blocking findings fixed.

1. `AgentManager::stop_all` waited on the status flip, which `AgentHandle::stop` performs at once, so it returned before the worker futures had settled; the persistence flush that followed had no bound. `AgentHandle::worker()` now returns a `WorkerGuard` that the driving future holds (`RootTurnRunner::run` takes one next to `StopOnDrop`). The manager counts live guards in a `tokio::sync::watch` channel, and `stop_all` waits until that count reaches zero or the deadline passes. This matches Node's `isSettling` over `agents` and `retiring`, so removed agents whose worker is still running are counted too. `still_running` reports live workers. The flush is bounded by `max(deadline, now + 500 ms)` and logs a warning when it times out.
2. `PermissionManager::settle` re-read `skill_id, action` with a `?`-propagated SELECT after the UPDATE had committed. If that SELECT failed, the waiter was never settled and the audit row was never written, although the `resolved` event had already gone out. Both columns now come back in the UPDATE's `RETURNING` clause, so no fallible step follows the commit.

Regressions in `tests/agent_persist_pg.rs`:
- `stop_all_waits_for_worker_futures_not_the_status_flip`: a worker that cleans up for 150 ms after cancellation must have settled before `stop_all` returns; a worker that never settles is reported as `still_running = 1` within the bound. It fails on the previous code, which returned at once.
- `stop_all_bounds_the_persistence_flush`: the pool points at a TCP server that never answers, so every row write hangs; `stop_all(100 ms)` must return in under 3 s. The previous code waited out the 60 s acquire timeout.
- `permission_answer_reaches_the_waiter_when_post_commit_work_fails`: with `audit_log` renamed, the approval still reaches its waiter and the row is `approved`. This guards the post-commit path. The removed SELECT cannot be made to fail on its own, so this test passes on the old code as well.

| Command (from rust/) | Exit | Evidence |
| --- | ---: | --- |
| `cargo nextest run -p octipus-agent --test agent_persist_pg --no-fail-fast` | 0 | 18 run, 18 passed |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-agent -p octipus-db --no-fail-fast` | 0 | 377 run, 377 passed, 10 skipped |

HEAD has moved past the last `## Gate record` (df9a6f91), so a full workspace gate must be rerun under D11.
