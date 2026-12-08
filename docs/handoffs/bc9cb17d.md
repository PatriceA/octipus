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

## Gate record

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
