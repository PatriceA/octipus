# Item #71 swarm lifecycle QA

Scope: `92ebf2cf` on local `rust-port`, library code only. No native route
switch, reference-backend change, push, or GitHub action.

## Finding and fix

High severity: `DetachedChildren::collect_all` credited waiting time only
after returning. While it waited, `ActiveClock::expired` could expire the
parent; dropping the collection future lost the pause credit entirely.

Reproduction: start a 10-second parent clock, spend 3 seconds working, poll
`collect_all` on a pending child, advance Tokio time 20 seconds, then poll
the parent's expiry. Before the fix expiry was ready. Dropping a collection
after 20 seconds instead left active time at 22 seconds rather than 2.
The two deterministic regressions failed on the implementation, exit 101.

The collection now holds an active-clock pause guard during the entire wait.
Dropping the future releases the guard. Nested approval pauses count the
union of waiting intervals once.

## Tests added

`crates/octipus-agent/tests/swarm_collect_clock.rs` contains:

- A live parent expiry timer spanning a long collect and guidance interrupt,
  followed by expiry exactly at the remaining active-time boundary.
- Dropped collection preserving pause credit, resuming the parent's clock,
  and leaving the child pending.
- Zero timeout preserving pending state, and an empty collect leaving the
  clock running.
- Overlapping approval and collect pauses, with independent guard lifetimes.
- A fake worker through `spawn_child`: collect a 30-second background task
  under a 10-second cap, then perform 2 seconds of work and succeed.
- An explicit ignored observational benchmark: 1,000 detach/collect cycles,
  reusing a child handle after each successful collection, asserting result
  status and an empty pending set. No machine-dependent timing threshold.

Each test owns its clock, child manager, and runtime; time-sensitive assertions
use paused Tokio time. Pending tasks are disposed with each test runtime.

## Verification evidence

Commands run from `rust/` unless identified otherwise. Exit codes are process
codes, including development failures.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo test -p octipus-agent --test swarm_lifecycle --test swarm_lifecycle_pg` | 0 | Baseline: 9 fake-worker tests and 1 real Postgres integration test passed. |
| `cargo test -p octipus-agent --test swarm_collect_clock` before fix | 101 | Both initial regressions failed; parent expired and dropped wait charged 22 seconds rather than 2. |
| `cargo test -p octipus-agent --test swarm_collect_clock --test swarm_lifecycle --test swarm_lifecycle_pg` after fix | 0 | 12 passed at that point: 2 new regressions, 9 lifecycle, 1 Postgres. |
| `cargo test -p octipus-agent --test swarm_collect_clock -- --include-ignored --nocapture` | 0 | Final 6 passed, 0 failed, including benchmark; 1,000 cycles took 35.398686 ms under concurrent workspace-test load. Earlier 5-test run also exited 0 (13.881765 ms benchmark). |
| `cargo fmt --all --check` (initial) | 1 | New root constructor needed rustfmt line wrapping; corrected with `cargo fmt --all` (exit 0). |
| `cargo clippy --all-targets --all-features -- -D warnings` (development) | 101 | First rejected two `from_secs(60)` calls; changed to `from_mins(1)`. Next caught benchmark's incorrect `ChildStatus::Completed`; changed to existing `ChildStatus::Ok`. |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Passed after those corrections, before final fake-worker regression was added; final gate recorded below. |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `npm test` (`conformance/`) | 0 | `tests 205`, `pass 205`, `fail 0` |
| `npm run lint` (`conformance/`) | 0 | `Checked 53 files ... No fixes applied.` |
| `npm run typecheck` (`conformance/`) | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` (`conformance/`) | 0 | Native-group ratchet passed; coverage below. |

Conformance commands emitted the existing npm warning:
`Unknown env config "store-dir". This will stop working in the next major version of npm.`
Expected negative-case diagnostics inside the conformance suite did not fail
the runner: its final exit was 0 with 205 passing tests.

A preliminary background `cargo test --workspace --no-fail-fast` invocation
returned only its PID, without an exit code or stdout. Its outcome is not used
as gate evidence. A subsequent full run captures stdout and the actual exit
code under `.git/qa71-workspace.*` after the preliminary process ends.

Final gates on the complete test source:

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | No formatting differences. |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | No diagnostics. |
| `cargo deny check` | 0 | Advisories, bans, licenses and sources passed; dependencies unchanged. |
| `cargo test --workspace --no-fail-fast` | 0 | Summed harness results: 944 passed, 0 failed, 23 ignored. The new benchmark was run separately above. |

Literal focused-run stdout:

```text
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.12s
```

After the workspace gate, `docker ps -a --filter label=octipus-rust-test=1`
(exit 0) showed only the same 19 containers predating this stage, with creation
times no later than 2026-11-29 00:44:49 CET. No stage-created test container
remained. Those old containers and all `octipus-arena-*` containers were left
untouched. `git diff --check` also exited 0.

## Coverage and acceptance limits

Contract coverage: HTTP 212/796 (26.6%); WS client-to-server 4/26 (15.4%);
WS server-to-client 6/24 (25.0%); MCP 88/88 (100%). This is contract scenario
coverage, not instrumented Rust line/branch coverage; no Rust percentage is
claimed. Differential backend comparisons were not rerun for this library-only
item. The native route registry and proxy ownership remain unchanged.

The existing passing suites cover configured level defaults reaching a spawn,
approval/awaited-child clocks, cap and steering refusals, interrupted collect,
settle-once on failure/cancel/drop, unrecordable spawn refusal, live/blocked
worker reaper exclusions, restart reconciliation, and Postgres persistence.
The Postgres test isolates root sessions in distinct workspaces and checks
that reconciliation of one does not change the other's running rows.

Workspace isolation here means persisted-state separation, not filesystem or
git-worktree isolation. Worktree behavior remains item `09a2e3ac`. Gateway
tool registration, real worker adapters, boot/reaper ownership and event-hub
wiring remain item `74afb27c`; these tests do not prove deployed gateway
behavior or Node/Rust simultaneous reaper safety. Other previously recorded
deviations stay with their existing owners, including `6c2562ce`.
