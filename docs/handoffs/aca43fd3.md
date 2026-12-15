# aca43fd3 — dark room socket replay timeout

## Finding

`octipus-api::pipeline_pg::dark_room_frames_replay_the_node_recorded_socket`
failed in managed full gate `20261208T221605Z-2848835-18297` (at `c77ff4bb`)
after 57.281 s with `frame within 5 s: Elapsed(())` in its step helper. The
logs of that run no longer exist, so the failing step is not known.

No missing or out-of-order frame was observed in the reproductions. The original
failing step is unavailable, so a database stall is a demonstrated failure mechanism,
not proof of the historical cause. The replay waited 5 s of wall time for each
awaited frame. The test's single-threaded runtime and its
Postgres container share a machine that, during the full workspace suite,
stalls for seconds (that test took 57 s against a normal 10–17 s). A stall
longer than 5 s made the harness give up on a frame that was still on its way.

Evidence, from `rust/` in this worktree:

| Probe | Result |
| --- | --- |
| Replay alone, `cargo nextest run -p octipus-api --test pipeline_pg dark_room_frames` | exit 0, 2 passed |
| `--stress-count 12` while `cargo nextest run -p octipus-api` ran (460 tests) | 12/12 passed |
| `--stress-count 15` while the full workspace gate ran, per-step latency printed | 15/15 passed; slowest step `room.post` 0.308 s; every other step ≤ 0.091 s |
| Same, number of pings the old presence loop needed | 1 in every run |
| Replay with its Postgres container `docker pause`d for 6 s before `room.post` (temporary diagnostic) | Deterministic failure in the step helper at `pipeline_pg.rs:926`: `no awaited frame within 5 s of {"type":"room.post",...}; frames since: []` — the same failure as the gate's |
| Committed stall regression with the bound set back to 5 s | Fails at the `wait` panic (`pipeline_pg.rs:944`); with the new bound it passes |

Code reading found no lost-frame path: room frames run in one worker per
connection in arrival order (`routes/rooms.rs` `RoomFrames`/`drain_frames`),
presence and room events reach the connection's own resource set
synchronously (`publish_to_resource`), and the settings snapshot stays `Ready`
during reloads.

A second hazard found on the way: the replay's final loop sent one `ping` per
round trip until both `room.presence` frames were in. The gateway allows 60
pings a minute (`gateway/rate_limiter.rs`), so presence trailing by more than
60 round trips would have answered `RATE_LIMITED` instead of `pong` and timed
out the same way. It needed one ping in every measured run, so it was not the
observed cause; it is removed anyway.

## Change

`rust/crates/octipus-api/tests/pipeline_pg.rs` only; no product code, no
baseline re-recorded, frame parity assertions unchanged.

- `FRAME_WAIT` (1 min, nextest's slow-timeout period) replaces the 5 s
  per-frame bound in the replay's step, its close-echo wait and the shared
  `next_frame` helper of the other dark socket tests. It is a liveness bound:
  a frame that never comes still fails, well before nextest terminates the
  test at 10 min.
- The step helper is split into `step` (send, then wait) and `wait`. A timeout
  now panics naming the sent frame and listing every frame read since and in
  total, so a future failure shows the step and whether a frame was missing.
- The two `room.presence` frames are read, not pinged for.
- Regression: the `Second post` step runs with the test's Postgres paused for
  6 s, longer than the old bound. The socket must still answer a `ping` while
  the database is held. The reply must come after the stall, and the full
  frame comparison against `conformance/baseline/40-gateway-native.json` still
  holds. The pause is released from a separate thread, so the wait covers the
  whole stall. The 6 s is the condition under test; synchronization waits on
  frames only.

Cleanup: a paused container is removed by the test's `Pg` drop / `Reaper`
(`docker rm -f -v` removes paused containers). After the failing negative
check, `docker ps -a --filter label=octipus-rust-test=1` was empty.

## Implementation verification

From `rust/`:

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-api --test pipeline_pg dark_room` | 0 | 3 passed (replay 18.565 s) |

## Gate record

Run on the working tree of this item's commit (parent `5c1105f9` plus the
`pipeline_pg.rs` change above, the content committed with this record), from
`rust/`, after `npm ci && npm run build` in `mcp-server/`:

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `scripts/gate-run.sh start` (`cargo nextest run --workspace --no-fail-fast`), run `20261209T012334Z-1934881-9016` | 0 | 1939 run, 1939 passed (3 slow), 43 skipped; cleanup ok; replay PASS 20.934 s |

After the run, `docker ps -a --filter label=octipus-rust-test=1` was empty.

## Parked follow-ups

- `rust/crates/octipus-api/tests/pipeline_pg.rs`: other waits in this file still
  use short wall-clock bounds (the `audit` helper at 5 s, the LISTEN waits at
  5 s at ~3768/4070/4088/5684). The same stall could hit them; none has
  failed in a gate yet.
- Worktree prerequisite: the `octipus-tools` CLI-agent parity tests need
  `mcp-server/dist` (`npm ci && npm run build` in `mcp-server/`). A fresh lane
  worktree lacks it, and four tests fail with
  `CLI tool bridge is not built. Run npm run build --prefix mcp-server.`
  (run `20261209T011039Z-1644662-17060`, before the build).


## QA regression and evidence

QA started at HEAD `af183e5a43703601d2d70c7aa5a40bf808df3edf`
with a clean worktree. The existing focused baseline exited 0:
`cargo nextest run -p octipus-api --test pipeline_pg dark_room`,
3 passed, 69 skipped (managed run `20261209T013534Z-2176333-14327`).

Added `dark_room_paused_database_cleanup_on_success_and_panic` in
`rust/crates/octipus-api/tests/pipeline_pg.rs`. Each of its two cases
starts its own migrated test database, closes its pool, pauses its container,
then exercises either normal scope exit or a caught intentional assertion
panic. An exact-name Docker query must find no remaining container in either
case. The exact-name filter was separately checked against a live container
owned by this stage's gate run. No timing sleeps, shared test data, new
dependencies, production changes, or baseline changes were added.

The focused suite then exited 0 with 4 passed, 69 skipped
(run `20261209T013632Z-2182255-31653`). It covers the existing room handlers,
live socket events and the Node-recorded replay, plus the new cleanup
regression. Existing replay cases include missing room, typing before
subscription, rejected cancellation of a nonqueued message, resubscription/catchup, a database stall
longer than the old frame deadline, and normal close echo. The frame
comparison and its baseline are unchanged.

The original failing gate's exact step is still unknown. A deliberately
paused database proves that the old 5 s bound can fail without a lost frame;
it does not establish that this was the original historical cause. The
opening finding above has been qualified accordingly.

## QA runner findings and recovery

Two unsuccessful full-suite attempts are retained, not counted as green:

- Run `20261209T013719Z-2189482-22899` inherited the shell tool's private
  `TMPDIR`. The tool removes that directory when its launch command exits,
  while the detached gate is still running. Tests failed with
  `No such file or directory` under
  `/tmp/octipus-owned-temp-1000/run-97vQUh/files/`.
  `scripts/gate-run.sh stop 20261209T013719Z-2189482-22899` exited 0;
  command exit 143 (interrupted), cleanup ok. A Docker query for that run's
  label returned no containers.
- Run `20261209T013918Z-2279802-16961` used persistent scratch at
  `rust/target/qa-aca43fd3-temp`. It completed with exit 100:
  `1940 tests run: 1918 passed (1 slow), 22 failed, 43 skipped`;
  cleanup ok. Chromium reported `Socket path too long`; the Node CLI peer
  reported `listen EINVAL: invalid argument` for its Unix socket path.
  Symbol/file/Git fixtures also fail when their temporary roots are under
  the repository's ignored `target/` directory. All four dark-room tests
  passed in this run.

Recovery used Python's temporary-directory API with the inherited temporary
environment unset:
`env -u TMPDIR -u TEMP -u TMP python3 -c 'import tempfile; print(tempfile.mkdtemp(prefix="octi-qa-"))'`.
It created `/tmp/octi-qa-mq6mozme`. Subsequent detached gates explicitly set
`TMPDIR`, `TEMP`, and `TMP` to that short directory for their full lifetime.
Do not place full-suite scratch under the ignored repository tree, and do
not leave a detached gate using a command-private temporary directory.

Targeted environment verification, run `20261209T014440Z-2486690-7605`:

`env TMPDIR=/tmp/octi-qa-mq6mozme TEMP=/tmp/octi-qa-mq6mozme TMP=/tmp/octi-qa-mq6mozme scripts/gate-run.sh start -- cargo nextest run -p octipus-tools -E 'test(indexes_a_plain_directory) | test(an_exited_browser_is_dead_before_the_handler_notices) | (binary(cli_agent_parity) & test(rust_matches_node))'`

Actual test exit 0, cleanup ok:
`3 tests run: 3 passed, 602 skipped`.
This checks plain-directory indexing, Chromium startup, and Node IPC parity
with the corrected environment.

Coverage percentages were not measured. This item changes test infrastructure
only; no native route groups or conformance scenarios changed.


## Gate record — QA

HEAD before the QA changes:
`af183e5a43703601d2d70c7aa5a40bf808df3edf`.
This record and the added regression are committed together; the tested
`pipeline_pg.rs` Git blob is
`b958c2681e4954bfdcbb967df0f4107c0f53f4f7`.
No production source changed.

All commands below ran from `rust/`:

| Command | Actual exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output, checked after the new regression |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | managed run `20261209T013718Z-2189378-10640`, cleanup ok |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-api --test pipeline_pg dark_room` | 0 | run `20261209T013632Z-2182255-31653`: 4 passed, 69 skipped |
| `cargo nextest run --workspace --no-fail-fast` | 0 | run `20261209T014642Z-2505924-31941`: 1940 passed (3 slow), 43 skipped, cleanup ok |

The full gate was launched with:
`env TMPDIR=/tmp/octi-qa-mq6mozme TEMP=/tmp/octi-qa-mq6mozme TMP=/tmp/octi-qa-mq6mozme scripts/gate-run.sh start`.
`scripts/gate-run.sh wait 20261209T014642Z-2505924-31941 40`
ultimately exited 0 and returned `state=success exit=0 cleanup=ok`.
Earlier wait exits 124 meant the detached run was still running, not a test
result.

Final stdout excerpt:
`Summary [625.843s] 1940 tests run: 1940 passed (3 slow), 43 skipped`.
The dark-room replay passed in 22.474 s; the new cleanup regression passed in
24.296 s during that full workspace run. Existing benchmarks, including
`voice_parity::make_call_benchmark`, also ran in the full suite; no new
product performance claim or machine-dependent timing assertion is made.

Final cleanup check exited 0. Docker queries for all eight managed run labels
returned no containers, and a process scan found no remaining process whose
cwd or command line referenced this worktree or the short scratch directory
(excluding the scan and its tool ancestors). Output:
`{"containers": {}, "processes": []}`.
The normal and panic branches of the new regression separately verify
removal of a paused database. The replay verifies close echo, aborts and
awaits its in-process server, and closes its pool on success. Failed/interrupted
managed runs also reported cleanup ok. The stage's two temporary scratch
directories were removed after the final resource check.

No route registry, Node source, baseline, or conformance coverage changes.
No GitHub actions or pushes. Historical failing step remains unavailable;
reviewers must not treat the reproduced stall as proof of that exact cause.

## Retry: ordering race identified (criterion 1)

QA failed criterion 1: the database pause showed only that a long stall can
time out, not a missing frame or a readiness/ordering race. This retry
identifies the race. It reproduces the historical message from a stall
shorter than the old 5 s bound.

### The race

- `ping` is answered inline by the gateway (`gateway/routing.rs:92`,
  `route_message`), after the per-connection rate limit
  (`gateway/connections.rs:157`, 60 pings a minute,
  `gateway/rate_limiter.rs`).
- `room.subscribe` is queued to the connection's room worker
  (`routes/rooms.rs` `RoomFrames` / `drain_frames`). Its `room.presence`
  event goes out only after more database work (`set_presence_where` →
  `publish_space_presence`, then `publish_room_presence`, `rooms.rs:2041`).
- So pongs overtake `room.presence`. The c77ff4bb replay polled for the two
  presence frames with one `ping` per round trip, each waited by
  `step(.., kind("pong"))`. When presence trailed by more than 60 round
  trips, the 61st ping was answered with `RATE_LIMITED` and no `pong`. The
  step then waited until `frame within 5 s: Elapsed(())` at
  `pipeline_pg.rs:926`, the gate's exact panic. A local ping round trip
  takes milliseconds, so a database delay of a fraction of a second is
  enough. A 5 s stall is not needed.

No frame is lost and no product ordering contract is broken. Node also
answers `ping` out of band of its per-connection room promise chain. The
defect was in the fixture's synchronization.

### Diagnostic evidence (temporary, reverted)

The c77ff4bb presence poll was restored verbatim in effect (one ping per
round trip, each waited with the old 5 s bound). Postgres was paused across
the `room.subscribe` with `afterMessageId` and released after **1 s**. The
command, from `rust/`, was
`cargo nextest run -p octipus-api --test pipeline_pg dark_room_frames_replay --no-fail-fast`.
It exited 100, with
`FAIL [21.343s] octipus-api::pipeline_pg dark_room_frames_replay_the_node_recorded_socket`
and

```
DIAG frame within 5 s: Elapsed; frames since: [{"type":"error","code":"RATE_LIMITED","message":"Rate limited. Retry after 54s"}, {"type":"subscribed",...}, {"type":"room.catchup",...}, ... room.presence ...]
```

Every room frame, `room.presence` included, arrived after the limit. Nothing
was missing, but the poll waited for a `pong` that the limiter had refused.
The diagnostic edit was removed with `git checkout`. It is not committed.

This matches the gate's 57 s duration better than a single 5 s stall. The
replay normally takes 10–17 s. Up to 60 ping round trips at the suite's load,
plus the final 5 s wait, account for the rest. The original log is gone, so
the frame list of that run cannot be shown. The mechanism above produces the
same panic at the same line with a sub-5 s delay.

### Repair and deterministic regression

- Repair (already in `af183e5a`): the replay reads the two `room.presence`
  frames instead of pinging for them. No sleep, no discarded frame, and
  frame parity against `conformance/baseline/40-gateway-native.json` is
  unchanged.
- New regression
  `dark_room_presence_trails_out_of_band_pings_into_the_ping_limit`
  (`rust/crates/octipus-api/tests/pipeline_pg.rs`): with Postgres held, it
  sends `room.subscribe`, then runs the old poll. It asserts exactly 60 pongs
  overtake the pending subscribe, then `RATE_LIMITED`. After the unpause,
  `subscribed` and then `room.presence` for the room still arrive. The held
  database makes the ordering deterministic. No assertion depends on time.

## Gate record — retry

Tested commit `914b691f` (regression and handoff above). This record follows
it in a documentation-only commit. All commands ran from `rust/`:

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-api --test pipeline_pg dark_room` | 0 | 5 passed, 69 skipped |
| `scripts/gate-run.sh start` (`cargo nextest run --workspace --no-fail-fast`), run `20261209T021242Z-2991587-2843` | 0 | `1941 tests run: 1941 passed (3 slow), 43 skipped`; cleanup ok |

The full gate ran with `TMPDIR`, `TEMP` and `TMP` set to a short scratch
directory made by Python's `tempfile.mkdtemp`. The directory was removed
afterwards. In that run the replay passed in 19.860 s and the new race
regression in 14.395 s.

After the run, `docker ps -a --filter label=octipus-rust-test=1` and the
run's `octipus-gate-run` label each returned no containers. No process
referencing the worktree remained apart from the agent session itself.
