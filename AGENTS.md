# Agent instructions for Octipus

Read [AGENT.md](AGENT.md) for repository conventions and
[Testing](docs/TESTING.md) for current checks.

## Rust verification gates

From `rust/`, run `cargo fmt --all --check`,
`cargo clippy --all-targets --all-features -- -D warnings` and
`cargo deny check`. Run tests with `scripts/test.sh`, not with `-p`, which
compiles the dependencies again: a filter such as
`scripts/test.sh 'test(/^agent_tools::/)'` while working, `scripts/test.sh changed`
before a commit. CI runs every test on each push; run `scripts/test.sh all`
yourself only for the gate below or a change that reaches far. When a test
fails only in a full run, run that test again, not all of them.
The tests need no Node, and the script fails if one starts it, as CI does.


### Test isolation and gate records

nextest runs each test in its own process. Tests that rely on in-process
serial locks must be in a `serial-*` group in
[`rust/.config/nextest.toml`](rust/.config/nextest.toml).
For long gates, use [`rust/scripts/gate-run.sh`](rust/scripts/gate-run.sh)
from `rust/`. Its `start`, `wait` and `stop` commands track the exit
status and cleanup of the test processes and containers.

For pipeline work (D11), run changed-crate tests during implementation.
Run the full gate once during Testing and record the commit, commands,
exit codes and test counts. Later stages reuse a green gate for the same
commit and run focused checks. If the commit moves, record a new gate.

## Pipeline walker

Keep the serial walker and parallel lanes aligned when modifying gates,
checkpoints, approvals, decisions, budgets or skip rules.
See [pipeline_walk.rs](rust/crates/octipus-agent/src/pipeline_walk.rs) and
[pipeline_lanes.rs](rust/crates/octipus-agent/src/pipeline_lanes.rs).

## Parallel plan-item lanes

Respect each item's declared file scope. Put handoffs in
`docs/handoffs/<item-id-prefix>.md` and leave shared plan files to the
coordinator. Change saved Node answers (`tests/fixtures/node-answers`,
`node-recordings`) only when the item explicitly owns them. Keep build artifacts in the lane worktree.

Add a follow-up item only for a prerequisite that blocks an acceptance
criterion. Record other findings in the handoff and link existing items
before opening duplicates.

## Leave nothing behind (user standard, 3 Dec 2026)

Every test and every stage cleans up what it starts, also when it is cancelled or times out.

- Docker containers and networks created by tests carry the label `octipus-rust-test=1` and, when `OCTIPUS_LANE_ID` is set, also `octipus.lane=$OCTIPUS_LANE_ID`. Remove them in the test's teardown; do not rely on `Drop` alone.
- Processes a test starts (servers, Chromium, fake providers, `tail -F` log followers) are killed when the test ends, including on panic and timeout.
- Before a stage reports, check that it left nothing running: `docker ps -a --filter label=octipus.lane=$OCTIPUS_LANE_ID` must be empty and no process may still reference this worktree.

## No Node.js, ever (D14, user decision 15 Dec 2026)

The port exists for security. Nothing may stay in Node.js, and nothing may fall back to it.

- "Keep it in Node", "stay proxied", "hand over to Node per request" and "close on what is native and leave the rest in Node" are **not valid outcomes** for any item, question or partial close. Do not offer them as options.
- Every route, WS frame, tool, runner and background job must be served natively in Rust before 6b. A partial close may only move unfinished scope to a named Rust owner item; the scope must still end native.
- Per-request hand-overs (`to_node`, space-scope or bodyless-POST fallbacks, `not_ported` answers that proxy) count as unfinished scope, not as done. 6b removes the proxy and every hand-over path; after 6b no code path may reach a Node process.
- No Node.js runtime dependency in the Rust backend or its Docker image (no `node` binary, no npm package called at runtime). No test runs Node either: the old backend was removed on 24 Dec 2026, and its saved answers in `rust/` are what is left of it.

**Last updated 2026-12-24.** Checked CI, nextest configuration and the D14 rule.
