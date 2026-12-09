# aca43fd3 — dark room socket replay timeout

## Finding

`octipus-api::pipeline_pg::dark_room_frames_replay_the_node_recorded_socket`
failed in managed full gate `20261208T221605Z-2848835-18297` (at `c77ff4bb`)
after 57.281 s with `frame within 5 s: Elapsed(())` in its step helper. The
logs of that run no longer exist, so the failing step is not known.

No frame is missing and nothing is out of order. The replay waited 5 s of wall
time for each awaited frame. The test's single-threaded runtime and its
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
