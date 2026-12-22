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
| `scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP OCTIPUS_LANE_ID=c3cfbba2-7d7c4656 cargo nextest run --workspace --no-fail-fast --test-threads 8` | 0 | Final run `20261208T134333Z-3578531-13976`: 1,827 run, 1,827 passed (2 slow), 43 skipped, 688.709 seconds; cleanup ok. No retries or exclusions. |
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

## Testing stage — 2026-12-08

Tests added (no runtime behaviour changed):

- `rust/crates/octipus-api/src/routes/tasks/write.rs`: three unit tests for
  inclusive UTF-16 string limits, malformed/missing/optional body fields,
  strict booleans and JavaScript whitespace trimming.
- `rust/crates/octipus-api/tests/pipeline_pg.rs`: an isolated PostgreSQL/API/Hub
  test for 100/101 UTF-16-unit list names, 10,000/10,002-unit comments,
  200/201-unit actors, 1,000/1,001-element move arrays, invalid types, missing
  auth and duplicate query names. Rejected requests leave rows and event count
  unchanged. Accepted boundary writes publish once; 100 authenticated no-op
  moves publish nothing. Benchmark is observational, without a timing gate.
- Strengthened the existing dark-write integration test: execute Node's real
  `publishPersonalTaskChanged` and `GatewayHub`, then compare every captured
  Rust event with that frame, normalizing generated id/time and fixture ids.
  Existing assertions separately verify the actual owner/task ids. The Node
  child uses test-only configuration, performs no DB operation, and exits on
  event delivery (30-second failure guard).

The focused integration run with the actual Node publisher passed both tests.
Its 100 no-op moves took 3.768960315 seconds under concurrent verification;
the earlier boundary-only run measured 8.305087532 seconds. These measurements
are not a latency guarantee.

### Scope and acceptance

This verifies the eight-write slice described above, not the original entire
MOVE-WITH-3j scope. Remaining operations retain owners `63c346fe`, `772f08d8`
and `39d40ef0`. Coordinator still needs to reconcile the partial close and
cutover dependencies. No native-route or baseline changes were made.

Dark conformance compare returned exit 1: 52/53 recordings equal, including
`35-tasks-native.json`. `32-settings-native.json` has 9,508 differences within
`$.http[91].response.discovered` only. A separate read-only assertion removed
that field from in-memory copies and proved all other settings fields equal;
it also proved the task recording equal. Discovery contains 3,360 baseline
entries and 3,431 current entries. This does not turn the full compare green.
The already parked host-discovery issue remains with its existing owner.

## Gate record — Testing

Base HEAD: `a80168fcdbf62c8d10f5fb3bf0b439e307c744bd`, plus the QA test
additions described above. No runtime source change. All cargo commands run
from this lane's `rust/`; npm commands from `conformance/` except the explicit
MCP build, which runs at the repository root. Detached run artifacts are under
`rust/target/gate-runs/<id>/` (command, log, exit, cleanup).

Tested source SHA-256 (the QA commit also contains documentation):

- `rust/crates/octipus-api/src/routes/tasks/write.rs`:
  `bffcfe93425b7053798df44f1eccf9f3c18bc612de4c15ff3b9b1b495a38073c`
- `rust/crates/octipus-api/tests/pipeline_pg.rs`:
  `20ff3ed34394f77776c8916ea8e73f39aa98fe213ea1b39c058e13996d220aa2`

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | Initial baseline and both QA checks clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Initial baseline and both QA checks finished dev profile |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo nextest run -p octipus-api --lib routes::tasks::write::tests --no-fail-fast` | 0 | 3 run, 3 passed, 266 filtered/skipped |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-api --test pipeline_pg dark_task_write --no-fail-fast --success-output immediate` | 0 | Runs `20261208T130333Z-2200345-5722` and `20261208T130613Z-2291091-29302`: each 2 run, 2 passed, 63 filtered/skipped; cleanup ok. Second includes Node frame comparison. |
| `scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP OCTIPUS_LANE_ID=c3cfbba2-7d7c4656 cargo nextest run -p octipus-tools --test filesystem_parity --no-fail-fast` | 0 | Run `20261208T132919Z-2973485-14743`: 7 run, 7 passed, 0 skipped; cleanup ok |
| `scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP OCTIPUS_LANE_ID=c3cfbba2-7d7c4656 cargo nextest run -p octipus-agent --test pipeline_lanes failed_rollback_stops_queued_merges --no-fail-fast` | 0 | Run `20261208T133718Z-3399844-25975`: 1 run, 1 passed, 35 filtered/skipped, 15.874 seconds; cleanup ok |
| `npm test` | 0 | 394 tests, 394 passed, 0 failed |
| `npm run lint` | 0 | 93 files checked, no fixes |
| `npm run typecheck` | 0 | tsc completed |
| `npm run coverage` | 0 | HTTP 635/797 (79.7%); WS 26/26 + 24/24; MCP 88/88; native group ratchet passed |
| `npm run build --prefix mcp-server` | 0 | tsc completed |
| `../rust/scripts/gate-run.sh start -- npm run compare` with `CONFORMANCE_TARGET=rust`, `CONFORMANCE_START_CMD='OCTIPUS_RUST_DARK_GROUPS=tasks /home/patrice/.octipus/worktrees/lane-c3cfbba2-7d7c4656/conformance/scripts/start-rust-front.sh'`, `TMPDIR=/home/patrice/.octipus/qa-c3cfbba2-7d7c4656xx` | 1 | Run `20261208T130240Z-2153654-7090`: 52/53 recordings equal; only settings discovery differs; cleanup ok |
| `git diff --check` | 0 | clean |

Additional diagnostic, run as `python3 -c` with the following source from
`conformance/`, exit 0. Only in-memory objects are changed; recordings remain
untouched:

```python
import json
from pathlib import Path
read = lambda p: json.loads(Path(p).read_text())
b = read("baseline/32-settings-native.json")
r = read("runs/rust/32-settings-native.json")
bd = b["http"][91]["response"].pop("discovered")
rd = r["http"][91]["response"].pop("discovered")
assert b == r, "settings differ outside discovery"
assert read("baseline/35-tasks-native.json") == read("runs/rust/35-tasks-native.json"), "tasks differ"
print(json.dumps({"settingsOutsideDiscovery": 0, "baselineDiscovered": len(bd),
                  "runDiscovered": len(rd), "tasksDifferences": 0}))
```

No instrumented Rust line/branch coverage was collected. Contract coverage
above is scenario inventory coverage, not code coverage.

### Retained failed/incomplete gate attempts

- `scripts/gate-run.sh start` (default `cargo nextest run --workspace --no-fail-fast`),
  run `20261208T125934Z-2046270-24703`, exit 100, cleanup ok:
  1,823 run, 1,809 passed, 14 failed, 43 skipped. Detached children inherited
  command-private scratch subsequently removed by the command runner. Failures
  report `No such file or directory` under
  `/tmp/octipus-owned-temp-1000/run-7ozhD7/files/`.
- Same default command, run `20261208T130640Z-2298307-3038`: explicitly stopped
  after the same missing-scratch failures recurred despite tool-level temp env
  overrides; command exit 143, cleanup ok. Stop command exited 0.
- `scripts/gate-run.sh start -- env TMPDIR=<lane>/rust/target/qa-tmp TEMP=<same> TMP=<same> cargo nextest run --workspace --no-fail-fast`,
  run `20261208T130727Z-2342134-24566`, exit 100, cleanup ok:
  1,827 run, 1,805 passed, 22 failed, 43 skipped. Chromium reports
  `Socket path too long`; tsx reports `listen EINVAL: invalid argument` on its
  long Unix socket. Repository scan tests also fail when scratch lives below
  ignored `target/`. Use short persistent scratch outside ignored build trees.
- `scripts/gate-run.sh start -- env TMPDIR=/home/patrice/.octipus/qa-c3cfbba2-7d7c4656xx TEMP=/home/patrice/.octipus/qa-c3cfbba2-7d7c4656xx TMP=/home/patrice/.octipus/qa-c3cfbba2-7d7c4656xx OCTIPUS_LANE_ID=c3cfbba2-7d7c4656 cargo nextest run --workspace --no-fail-fast`,
  run `20261208T131703Z-2579973-27617`, exit 100, cleanup ok:
  1,827 run, 1,825 passed (2 slow), 2 failed, 43 skipped. Only
  `octipus-tools::filesystem_parity::{rust_matches_node,rust_matches_the_recorded_fixture}`
  failed. At operation 61, an absolute write under a `/.octipus/` ancestor is
  deliberately exempt from session-directory redirection, so the fixture
  differs. The short scratch root fixed socket limits but changed path
  semantics. Final verification must clear TMPDIR/TEMP/TMP and let the runtime
  use the OS default, outside `target/` and `/.octipus/`.
- `scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP OCTIPUS_LANE_ID=c3cfbba2-7d7c4656 cargo nextest run --workspace --no-fail-fast`,
  run `20261208T133050Z-3054416-2148`, exit 100, cleanup ok:
  1,827 run, 1,826 passed (5 slow), 1 failed, 43 skipped. Sole failure:
  `octipus-agent::pipeline_lanes::failed_rollback_stops_queued_merges`,
  `B never queued for the merge`, at `pipeline_lanes.rs:651`, whose poll has a
  20-second deadline. Its isolated rerun passed in 15.874 seconds. No timeout
  or runtime code was changed. Full verification is repeated with eight
  parallel nextest processes to bound load; no tests are excluded or retried.

Octipus command/file calls stopped returning during result collection. The
pending read-only probes were terminated at the caller; no refusal was
received. Native local workspace tools collected the retained logs and
continued verification. Direct run-context lookup remained responsive.

## Testing verdict and cleanup

The delivered eight-write slice passes the Rust gates and its task conformance
recording, including comparison with the actual Node task-event publisher.
The full conformance compare remains red solely on settings host discovery;
the entire original MOVE-WITH-3j item remains a partial close with the three
named remainder owners above. No broader acceptance is claimed.

Final full Rust run uses eight parallel test processes. The default-parallel
run's lane timeout remains recorded, despite both an isolated pass and a pass
in the bounded full run (6.831 seconds for that test). Do not describe the
default-parallel attempt as green.

`docker ps -a --filter label=octipus.lane=c3cfbba2-7d7c4656 --format '{{.Names}}'`
exited 0 with empty output. All completed gate supervisors report cleanup ok;
the interrupted supervisor also cleaned up. Stage-created scratch directories
`rust/target/qa-tmp`, `conformance/.qa-tmp` and the short external scratch root
were removed. Retained gate logs remain under ignored `rust/target/gate-runs/`.
An independent `/proc/*/cmdline` scan for this worktree path returned `[]`,
exit 0, excluding the scan itself and its parent command.

Parked verification follow-ups (no new runtime work in this item):

- `rust/scripts/gate-run.sh`: detached invocations need neutral, durable temp
  settings; command-private scratch vanishes, `target/` affects scans, long
  paths break Unix sockets, and `/.octipus/` affects filesystem redirection.
- `rust/crates/octipus-agent/tests/pipeline_lanes.rs:651`: the 20-second queued
  merge poll failed under default-parallel load. Preserve this failure and
  investigate timing in its owner scope; bounded full verification passed.

## Replacement item 194bd4ae (3j-3b-8r) — Implementation stage, 2026-12-08

Item `194bd4ae` replaces `c3cfbba2`, whose lane hit Octipus known issue #49
(`resumeLanes` no-op). The slice was not re-implemented: lane
`octipus/lane-194bd4ae-864218c2` merged `backup/lane-c3cfbba2` in
`ff427a37`, so it contains `a80168fc` and `1239747b` unchanged. A
fast-forward was impossible because `rust-port` had moved on (3j-3b-4).

The only conflict was `router()` in `rust/crates/octipus-api/src/lib.rs`:
`rust-port` gained `dark_api_routes()` (spaces, rooms; mounted on the dark
router) while the slice added `dark_routes()` (the eight task writes; merged
into the native route fold when `tasks` is dark). The path sets are disjoint,
so the resolution keeps both mechanisms unchanged. `native-routes.json` and
`conformance/baseline/` are unchanged (`git diff --stat b430853c ff427a37`
lists only the slice's seven files).

### Gate record (HEAD `ff427a37`)

| Command (from `rust/` unless noted) | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `scripts/gate-run.sh start -- cargo nextest run --workspace --no-fail-fast -j 8`, run `20261208T190631Z-3839756-11608` | 100 | 1900 run, 1899 passed, 1 failed, 43 skipped; cleanup ok. Failure: `octipus-api::cron_interop node_with_workers_on_consumes_the_same_topic` ("Node did not claim the due hook", 68 s) while a release build ran beside it. Not task code. |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-api --test cron_interop --no-fail-fast`, run `20261208T192159Z-4129923-8345` | 0 | 6 run, 6 passed |
| `scripts/gate-run.sh start -- cargo nextest run --workspace --no-fail-fast -j 8`, run `20261208T194139Z-35745-10972` (unloaded) | 0 | 1900 run, 1900 passed, 43 skipped, 694.7 s; cleanup ok |
| `cargo build --release --bin octipus` | 0 | Finished release profile |
| from `conformance/`: `npm ci --ignore-scripts`; from `mcp-server/`: `npm ci --ignore-scripts`, `npm run build` | 0 | setup for the compare |
| from `conformance/`: `CONFORMANCE_TARGET=rust CONFORMANCE_START_CMD='OCTIPUS_RUST_DARK_GROUPS=tasks <lane>/conformance/scripts/start-rust-front.sh' TMPDIR=/tmp/octi-qa-194bd4ae-864218c2-xxxxxxxxxxxxxx ../rust/scripts/gate-run.sh start -- npm run compare`, run `20261208T193616Z-7926-27803` | 1 | 52 of 53 equal; `35-tasks-native.json` zero diff. Only `32-settings-native.json` differs (known red, host binary discovery, owned by its parked item). |
| the `python3 -c` diagnostic from the Testing stage above, from `conformance/` | 0 | `{"settingsOutsideDiscovery": 0, "baselineDiscovered": 3360, "runDiscovered": 3431, "tasksDifferences": 0}` |

Compare setup notes (environment, not this item): two earlier dark compares
exited 1 with `35-tasks-native.json` already zero diff, but
`46-documents-native.json` differing. With `TMPDIR` under
`/home/patrice/.octipus/` (run `20261208T192356Z-4143122-15560`) the scan
folder fixtures sit inside a hidden directory, which the scan-folder rule
rejects (1514 differences). With `/home/patrice/octi-scratch/…` (run
`20261208T193034Z-4172523-17427`) the two scan folders listed in swapped
order (10 differences): Node orders scan folders by `label`
(`src/db/repositories/scan-folders.ts:34`) and one label is the scratch
path itself, so its place relative to "Scanner" depends on how `TMPDIR` is
spelled. A 45-character `TMPDIR` under `/tmp` reproduces the baseline.

## Parked follow-ups

- `conformance/` scenario 46-documents-native: its list order depends on the `TMPDIR` spelling (label = scratch path vs "Scanner"); the compare needs a 45-character, non-hidden `TMPDIR` that sorts after "Scanner", e.g. under `/tmp`.
- `rust/crates/octipus-api/tests/cron_interop.rs:267` `node_with_workers_on_consumes_the_same_topic`: timed out under concurrent build load ("Node did not claim the due hook"); passes isolated and in the unloaded full run.

Review and QA verdicts for the eight-write slice follow in their stages.
Remaining MOVE-WITH-3j scope stays with `63c346fe`, `772f08d8`, `39d40ef0`.
No containers of this stage remain.

## Replacement item 194bd4ae — scoped review and QA, 2026-12-08

Scope: the eight personal task writes and `ff427a37`'s router merge only.
No additional runtime code was ported. This is not acceptance of the remaining
MOVE-WITH-3j operations or the overall Rust port.

### Scoped review

Reviewed the merged task handlers, shared scope/claim changes, asynchronous
hand-over and both dark-route registration mechanisms. No blocking finding
in this slice. Both `git merge-base --is-ancestor a80168fc HEAD` and the same
command for `1239747b` exited 0 at base HEAD `5bdcbb0c`. The merge retains both
disjoint route sets; the added integration test exercises them together.
The agent tool retains `admin: false`; admin by-id access does not relax the
workspace filter or list ownership. Active recurring deletes remain proxied.

### Test addition

`rust/crates/octipus-api/tests/pipeline_pg.rs` adds
`dark_task_writes_coexist_with_space_and_room_routes`. On its own migrated,
throwaway PostgreSQL database it enables `tasks`, `spaces`, `rooms`, and
`gateway` together, creates a space and personal list, reads the default room,
and checks authentication and invalid-name rejection. Separate routers over
that test's database prove that spaces/rooms cannot enable task writes and
tasks cannot enable spaces/rooms. Refused/proxied list requests leave the
single accepted list intact. No shared mutable fixture or timing threshold.

Existing imported tests already cover the three schema unit tests, UTF-16
boundaries, malformed inputs, ownership/admin scope, all eight writes, audit
rows, Node event-frame parity, no-op event suppression, recurring-delete
hand-over and an observational 100-request no-op move benchmark. These are
retained rather than duplicated. No runtime fix was needed.

### Gate record — QA

Base HEAD `5bdcbb0c`, plus the test addition above. Cargo commands run from
this lane's `rust/`; npm commands run from `conformance/`.
The new test changes the tested tree, so the workspace gate is repeated once.
Tested `pipeline_pg.rs` SHA-256:
`fc0deb3408a5f47c2e077edba380e726b56f1a05af71aac41b12c3584db55016`.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP OCTIPUS_LANE_ID=194bd4ae-864218c2 cargo nextest run -p octipus-api --no-fail-fast -j 8` | 0 | Baseline run `20261208T195504Z-279203-17926`: 458 run, 458 passed, 2 skipped, 262.374 s; cleanup ok |
| `scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP OCTIPUS_LANE_ID=194bd4ae-864218c2 cargo nextest run -p octipus-api --test pipeline_pg dark_task_writes_coexist --no-fail-fast --success-output immediate` | 0 | Run `20261208T195806Z-369906-27911`: 1 run, 1 passed, 70 filtered/skipped, 16.000 s; cleanup ok |
| `cargo fmt --all --check` | 0 | Final check clean; initial check exited 1 on formatting of the new test, corrected with `cargo fmt --all` (exit 0) |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile, 15.15 s |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `npm test` | 0 | 394 tests, 394 passed, 0 failed |
| `npm run lint` | 0 | 93 files checked, no fixes |
| `npm run typecheck` | 0 | tsc completed |
| `npm run coverage` | 0 | HTTP 635/797 (79.7%); WS 26/26 + 24/24; MCP 88/88; native-group ratchet passed |
| `git diff --check` | 0 | Clean |

Full final-tree workspace gate:
`scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP OCTIPUS_LANE_ID=194bd4ae-864218c2 cargo nextest run --workspace --no-fail-fast -j 8`,
run `20261208T200030Z-482491-30737`, actual runner exit **0**:
**1,901 run, 1,901 passed (2 slow), 43 skipped, 890.023 seconds; cleanup ok**.
`scripts/gate-run.sh wait <id> 30` returned 124 while it was running; the
completed `wait <id> 1` returned 0. No failed test, retry or exclusion.

Retained dark compare evidence is reused from the Implementation gate above:
run `20261208T193616Z-7926-27803`, actual compare exit 1, 52/53 equal and
`35-tasks-native.json` zero diff. Runtime code and baselines did not change
in QA. The documented read-only `python3 -c` recording assertion was rerun
here, exit 0: `tasksDifferences: 0`, `settingsOutsideDiscovery: 0`, discovery
counts 3360 baseline / 3431 run. This checks retained files, not a fresh
backend compare, and does not make the full compare green.

`git diff b430853c -- rust/crates/octipus-api/native-routes.json` exited 0
with empty output; conformance baselines are also unchanged. Proxy ownership
remains unchanged. The settings discovery difference and the previously
recorded load-sensitive cron/lane failures remain with their parked owners.
No new scope was added, no push or GitHub action occurred.

Contract coverage above measures scenario inventory, not instrumented Rust
line/branch coverage; no Rust line/branch coverage was collected. npm emitted
the existing `Unknown env config "store-dir"` warning and Node's localStorage
experimental warning; negative-case harness tests printed expected failures
while their assertions passed.

Octipus command/file result delivery was delayed during baseline collection
(one batched call returned after 241 seconds). No policy refusal occurred.
Native local tools collected logs and continued verification; pending calls
eventually returned successfully and registered Octipus tools were resumed.

### QA verdict and cleanup

**PASS for the eight-write slice and router merge.** Both required commits are
ancestors, the bounded Rust gate is green, the retained task recording has zero
diff, review and QA verdicts are recorded here, and `native-routes.json` is
unchanged. The full conformance compare remains red on the explicitly parked
settings-discovery issue; this verdict does not claim that broader gate passed.

`docker ps -a --filter label=octipus.lane=194bd4ae-864218c2 --format '{{.Names}}'`
exited 0 with empty output. A read-only `/proc/*/cmdline` scan for this
worktree, excluding the scanner and its parent, exited 0 with
`{"worktreeProcessPids": []}`. All three stage gate runs report cleanup ok.
No stage-created container or process remains; arena containers were untouched.
Retained logs remain under ignored `rust/target/gate-runs/`.

## Address Review (item 194bd4ae): admin checkout dependency scope

Code Review at `e7f994a0` returned fix-first: an admin's `POST /api/tasks/{id}/checkout` on another user's task ignored that user's active blockers and open children, because `not_waiting()` and `waiting_on_for()` kept the owner rule `user_id = $1` while Node reads both through `this.scope(t)` (`rows(t, { byId: true })`), which drops the owner rule for an admin but keeps the workspace rule.

Fix in `rust/crates/octipus-api/src/routes/tasks/tool.rs`: `not_waiting` became a `Scope` method using `by_id_owner()` on the blocker and child aliases, and `waiting_on_for` uses `by_id_owner()` too. Non-admin scopes (the agent tool and non-admin HTTP callers) keep `user_id = $1`; the workspace predicate is unchanged.

Regression `dark_admin_checkout_waits_on_other_owners_blockers_and_children` (`tests/pipeline_pg.rs`): an admin claims Alice's task blocked by Alice's open task, and Alice's parent with an open child; each answers 409 `reason: blocked` with the expected `waiting` body, the task stays `open` with no holder, and no gateway event is published. Without the fix the test fails (admin got 200 and the task went `in_progress`).

| Command (from `rust/`) | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-api --no-fail-fast -j 8` | 0 | 460 passed, 2 skipped; cleanup ok; includes `tasks_parity rust_matches_node` |

Full workspace gate not rerun here (D11: HEAD moved, so Testing/QA reruns it once). `native-routes.json` and conformance baselines unchanged.
