# Item efc2dccb (#25/#26): huge gate timeout task-topics interop regression

## Root cause

QA of item #50 ran the full workspace at `0e06365b` and saw
`huge_gate_timeout_neither_panics_nor_stops_the_worker`
(`rust/crates/octipus-api/tests/task_topics_interop.rs`) fail with
`ran=false requeued=0`. The same test passed when it ran alone.

`0e06365b` predates `8976970f` ("Settle the gated task before the plain one
in the wake-gate test"). In the older test the plain task had priority 1 and
the gated task had priority 0. `queue::score` is `now - 1000 * priority`, so
the single worker popped the plain task first. The test checked the queue as
soon as plain ran. By then the worker had already popped the gated task and
was evaluating its gate, so the task had neither run nor been re-queued. The
gate is `sh -c true` with a 1 ms timeout. Its evaluation window is only a few
milliseconds, which is why the failure appeared only under full-workspace
load.

`8976970f` (already on `rust-port`) swapped the priorities. The check still
depended on pop order and on the wall clock not stepping back between the two
pushes.

## Reproduction (temporary edit, reverted, not committed)

Both runs used the pre-`8976970f` priorities (gated 0, plain 1) and a gate of
`sleep 0.3` with `timeoutMs: 1000`, which widens the mid-gate window to 300 ms:

| Check | Command | Exit | Result |
|---|---|---|---|
| old assertion (`0e06365b`) | `cargo test -p octipus-api --test task_topics_interop huge_gate` | 101 | `ran=false requeued=0`, the QA symptom |
| new wait (`c3912744`) | same | 0 | 1 passed |

## Change (`c3912744`)

The test now waits until both conditions hold:

- the plain task ran;
- the gated task either ran or its deferred copy is queued. The deferred copy
  is the only row that carries `consecutiveDriftSkips`; the originally pushed
  row does not.

The handler log is read before the queue count, so a task that already ran
cannot also be counted as queued. A lost gated task still fails at the 20 s
deadline. If the gated task both ran and was queued, the test fails at once.
No product code changed.

## Verification (lane worktree, `c3912744`)

| Command | Exit |
|---|---|
| `cargo fmt --all --check` | 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 |
| `cargo deny check` | 0 (advisories, bans, licenses, sources ok) |
| `cargo test --workspace --no-fail-fast` (default parallelism, no retries) | 0: 109 test binaries, 1187 passed, 0 failed |
| `conformance/`: `npm test` | 0 (14 + 269 pass, 0 fail) |
| `conformance/`: `npm run lint` | 0 |
| `conformance/`: `npm run typecheck` | 0 |
| `conformance/`: `npm run coverage` | 0 |

Environment notes for this worktree:

- `conformance/node_modules` was missing, so the first `npm run typecheck`
  exited 1 with `TS2307 @modelcontextprotocol/sdk`. `npm ci` from the
  lockfile fixed it.
- `mcp-server/dist` was missing, so the first full cargo run failed
  `cli_agent_parity` and `cli_agent_worker_parity` with "CLI tool bridge is
  not built". `npm ci && npm run build` in `mcp-server/` fixed it.

## Seen, not fixed here

`capacity_waits_spend_nothing_and_keep_a_slot_free`
(`crates/octipus-agent/tests/pipeline_lanes.rs:1330`) failed once in the
first full run: `refusals` was 4, and the test requires at least 6. It passed
when run alone and in the second full run. This flake is already tracked as
plan item `a4fef346` (#196).
