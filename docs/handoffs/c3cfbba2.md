# c3cfbba2 — 3j-3b-8 Dark MOVE-WITH-3j writes, slice 1: personal task writes + `tasks.changed` — 2026-12-08

Part of the joint cutover `c9764a53`. Dark port: the code is in Rust and
tested, `native-routes.json` is unchanged, `src/` is untouched, and Node keeps
answering every write below unless `OCTIPUS_RUST_DARK_GROUPS` names `tasks`.

**Partial close.** The item's scope (tasks, notes, skills, notifications,
admin/scim, monitors, federation, plugin contributions, learning nudges,
hwfit) is far larger than one stage. This stage delivers the personal task
writes that stand on the existing tasks repository layer, and the hub
publication they owe. The rest is split into follow-up items (see
"Remaining scope").

## What was built

| File | Content |
|---|---|
| `rust/crates/octipus-api/src/routes/tasks/write.rs` (new) | Dark handlers for `POST`/`PATCH`/`DELETE /api/tasks/lists`, `POST /api/tasks/lists/move`, `DELETE /api/tasks/{id}`, `POST /api/tasks/{id}/checkout`, `POST /api/tasks/{id}/release`, `POST /api/tasks/{id}/comments` (src/api/routes/tasks.ts, `TaskRepo` in src/db/repositories/scoped.ts). `publish_changed` / `changed_event` = `publishPersonalTaskChanged` (core/tasks/live.ts) on the Rust hub. `auditUserTaskMutation` and `auditListMove` rows. |
| `rust/crates/octipus-api/src/routes/tasks/tool.rs` | `Scope` gains `admin` (TaskRepo's `scope()` = `rows(t, { byId: true })`: an admin reaches a task by id; the agent tool passes `false`, so its behaviour is unchanged). `release` takes `force`; a release of an unheld task is `Claim::Unheld` (Node writes and tells nothing then). `WaitingOn` blockers carry `(id, title)` as Node's do. `wake_after` takes the wakeup cause (`deleted` for a delete). A few items become `pub(super)` for `write.rs`. |
| `rust/crates/octipus-api/src/routes/tasks.rs` | `to_node` is async: of the dark writes, an escaped path and the delete of an active repeating occurrence go to Node (its series continues there with the deleted row's note links, `nextOfSeries(gone, false, carry)`; Rust's `reminders::spawn_next` needs the row). The read rules are unchanged (`read_to_node`). |
| `rust/crates/octipus-api/src/routes/mod.rs` | One call site: `tasks::to_node(&native.db, …).await`. |
| `rust/crates/octipus-api/src/lib.rs` | `dark_routes()`: the eight routes above, added to the router only when their group (`tasks`) is dark. `native_routes()` and therefore `native-routes.json` are unchanged. |
| `rust/crates/octipus-api/tests/pipeline_pg.rs` | `dark_task_writes_publish_tasks_changed_and_stay_with_node_without_the_switch` (see evidence). |

`lib.rs` and `routes/mod.rs` are outside the item's declared `touches`; both
edits are the minimum wiring (route registration, the async hand-over call).

## Evidence

1. **Zero diff vs the Node baseline with the switch on.** The full conformance
   compare with `CONFORMANCE_TARGET=rust` and the front started with
   `OCTIPUS_RUST_DARK_GROUPS=tasks` (see the gate record). Scenario
   `tasks-native` (baseline `35-tasks-native.json`) drives every one of the
   eight ops, including the 401/404/409/422 paths, the admin's by-id reach,
   list moves that name another user's task, and the audit and DB rows.
2. **Hub publication equals Node's frame.** The pipeline test subscribes to
   the dark gateway's hub (`*`) and checks every write's event: keys exactly
   `{id, payload, source, timestamp, type, userId}`, `type` `tasks.changed`,
   `source` `tasks`, `userId` the task's owner (also when an admin acts),
   payload `{ taskId }` only — the object `publishPersonalTaskChanged` passes
   to `publishEvent`, which stamps `id` and `timestamp` (hub.ts:171; the Rust
   `Hub` stamp and the socket frame around it are already parity-tested in
   `gateway_bus_parity.rs` and `gateway_socket_parity.rs`). Also checked:
   one event per moved row, none for a refused or no-op write (unheld
   release, 404, 422).
3. **Switch off = Node.** The same test calls all eight writes on a front
   without the switch: each is proxied (502 from the absent upstream).
4. **Hand-over.** Deleting an active repeating occurrence with the switch on
   is proxied and deletes nothing in Rust.

## Deviations from Node

- A delete does not run Node's in-process close listeners
  (`notifyTaskClosed`); the wakeups (`task_wakeups::dispatch`) run, awaited
  rather than detached. The listeners belong to the agent runtime.
- A POST without a body and without `content-length` is handed to Node by
  the existing tasks hand-over (`settings::bufferable`), as before.
- The agent tool's task writes still do not publish `tasks.changed`: the
  `Tasks` tool group is not wired into a runtime yet and holds no hub
  (remaining scope, 8b).

## Remaining scope (split, see plan items added by this stage)

- **8b tasks:** `POST /api/tasks` (quick add, note link, personal layer),
  `PATCH /api/tasks/{id}`, `POST /api/tasks/{id}/notes`,
  `DELETE /api/tasks/{id}/notes/{noteId}`, `PUT /api/tasks/role-agents`, the
  active-series delete, space-scope task writes (`task.changed` to
  `space:<id>` subscribers, `notifyAssigned`), `tasks.changed` from the
  tasks tool, and `markRoleHeartbeatDue` / wakeups NOTIFY parity for these.
- **8c notes, skills, notifications:** notes merge, revision restore,
  proposals (`doc.proposals` via the 4e yrs hub), `POST /api/notes/{id}/todos`;
  skills `reload-mounted`; notification live push.
- **8d admin and the rest:** admin writes + SCIM with the user lifecycle
  (close sockets, stop agents), monitors, federation host/visitor ops, plugin
  contribution events, learning nudges, hwfit progress publishing.

## Known-issue candidates

None found.

## Parked follow-ups

- `conformance/baseline/32-settings-native.json`: `discovered` lists the
  host's `/usr/bin`, so any host package change makes the compare differ
  (here `automake-1.20`, avahi tools); normalize or pin the discovery dir.
- `conformance/src/run.ts`: the "Workspace folders" prompt section counts the
  scratch path, so a compare passes only with a `TMPDIR` as long as the
  baseline's (45 chars); normalize the section's `chars`/`tokens`.

- `rust/crates/octipus-api/src/routes/mod.rs`: a body-less tasks POST goes to
  Node only because `content-length` is missing; harmless for parity, but the
  dark checkout/release could read an absent body natively.

## Gate record

Run from `rust/` (cargo) and `conformance/` (npm) on base `HEAD` `78191d6b`
plus this item's working tree; the item commit contains exactly that tree.

| Command | Exit | Result |
|---|---:|---|
| `cargo fmt --all --check` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | clean |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-api --no-fail-fast` (run `20261208T124018Z-1623354-13173`) | 0 | 433 run, 433 passed, 2 skipped; cleanup ok (includes `tasks_parity`, the tool's Node parity, unchanged) |
| `cargo nextest run -p octipus-api --test pipeline_pg dark_task_writes` | 0 | 1 passed |
| `CONFORMANCE_TARGET=rust CONFORMANCE_START_CMD='OCTIPUS_RUST_DARK_GROUPS=tasks conformance/scripts/start-rust-front.sh' npm run compare`, `TMPDIR` of 45 chars (run 3) | 1 | `35-tasks-native.json` zero diff; 52 of 53 recordings equal. The one difference: `32-settings-native.json` `$.http[91].response.discovered` only (the host's `/usr/bin` binary discovery: `automake-1.20`/`aclocal-1.20` and avahi tools installed on the host after the baseline); its DB snapshot and every other field equal. Host drift, not this item. |
| same, run 4 | 1 | Same as run 3: `35-tasks-native.json` zero diff, 52 of 53 equal, the only difference again `32-settings-native.json` `$.http[91].response.discovered` (host `/usr/bin` listing) |

Setup notes (not gate failures of this item): runs 1 and 2 of the compare
differed for environment reasons only. Run 1: `mcp-server/dist` missing in
the fresh worktree (capabilities rows); fixed with `npm ci --ignore-scripts`
and `npm run build --prefix mcp-server`. Run 2: `TMPDIR` unset (`/tmp`), so
the "Workspace folders" prompt section was 82 characters shorter than in the
baseline, recorded with a 45-character scratch path, and every DB snapshot
after `18-chat` differed; fixed with a 45-character `TMPDIR`. A
`CONFORMANCE_ONLY=tasks-native` run cannot stand alone (its seed needs the
users the earlier scenarios create).

Proxy table: unchanged. `native-routes.json` unchanged. No baseline was
re-recorded. No containers of this stage remain.
