# Item 72: pipeline walker QA

Scope: `d41b21c1` on local `rust-port`. No route changes, upstream actions,
or edits to the Node reference, MCP server, web client, or main Octipus checkout.

## Regressions and fixes

1. **High: checkpoint counter overflow.** Resume a stopped run after setting
   its newest checkpoint's `steps` to `4294967295`. The debug walker panicked
   with `attempt to add with overflow` at the increment before the 500-visit
   guard. Saturating increment now reaches the existing failure path without
   executing a stage. The integration test checks both 500 and `u32::MAX`.
2. **Medium: missing approval actor.** Approve a plan or a step. Rust recorded
   `approved_at` but omitted `approved_by`; Node recorded the approving user.
   The expanded differential snapshot checks both fields for every node.
   Manual plan and step approvals now record the user. Automatic approvals and
   human-input answers retain Node's existing actor semantics.

Both defects failed the expanded tests before the fixes. The first regression
run returned exit 101, `0 passed; 2 failed`. A subsequent run caught an
overbroad actor change for human input (exit 101, `1 passed; 1 failed`); that
change was removed. Another run exposed the scripted Rust effect's abbreviated
contract error (exit 101, `1 passed; 1 failed`), which now uses Node's exact
error. The production contract gate remains a later item's responsibility.

## Tests

- `crates/octipus-agent/tests/pipeline_walk_parity.rs`: 23 Node/Rust scenarios,
  up from 17. Added empty plan, whitespace-only reply, contract retry exhaustion,
  successful audit repair, step approval timeout/resume, and repeated human
  waits. Happy paths, retries, cancellation, loops, caps, approvals and resume
  retain explicit expected outcomes in addition to differential equality.
- The same target's isolated Postgres crash/reconcile/rewind test now also
  rejects a missing checkpoint, malformed checkpoint and future deferral
  without changing its saved trace; checks the visit limit without worker
  effects; and retains its completed-stage non-repetition checks.
- `crates/octipus-agent/tests/pipeline_walk_state.rs`: five unit tests for
  counter bounds and invalid values, unreadable state and handoffs, verdict
  repair reasons, token-pool boundaries, and literal prompt substitution.
  Test data is local to each test; database tests own disposable databases.
- An explicitly invoked benchmark performs 10,000 checkpoint hydrate/serialize
  round trips with a 7 KB prior output. Timing is observational, with no flaky
  wall-clock assertion. This is not a production worker or route benchmark.

## Commands and evidence

Commands below run in `rust/` unless another cwd is stated.

| Check | Exit | Evidence |
|---|---:|---|
| Baseline `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored --test-threads 1` | 0 | `2 passed; 0 failed`, 51.38 s |
| Initial `cargo fmt --check` | 0 | No output |
| Initial `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| Initial `cargo test` | 0 | Recovered exit from durable execution event 586373 |
| `cargo test -p octipus-agent --test pipeline_walk_state` | 0 | `5 passed; 0 failed; 1 ignored` (manual benchmark) |
| Expanded `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored --test-threads 1` | 0 | `2 passed; 0 failed`, 46.48 s; all 23 traces equal |
| `cargo test -p octipus-agent --test pipeline_walk_state checkpoint_round_trip_benchmark -- --ignored --nocapture` | 0 | `1 passed; 0 failed`; 10,000 round trips in 249.792247 ms |

Formatting commands `cargo fmt` and `cargo fmt --all` exited 0. The original
multi-command tool batch timed out with `Execution timed out after 300000 ms`.
Its in-flight `cargo test` later exited 0, confirmed through execution history;
`cargo deny check` in that original batch did not run. Final gates use a detached
runner with per-command logs and exit codes to avoid losing long-suite results.

Final gates (`conformance/` cwd for npm commands):

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile in 6.58 s |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `npm test` | 0 | `tests 205`, `pass 205`, `fail 0` |
| `npm run lint` | 0 | Checked 53 files; no fixes applied |
| `npm run typecheck` | 0 | No compiler errors |
| `npm run coverage` | 0 | Contract/native-group coverage ratchet passed |
| `cargo test --workspace --no-fail-fast` | 0 | Aggregate `957 passed; 0 failed; 26 ignored`; 661.71 s |

The full workspace uses default parallelism, as required by D10. Only the
focused pipeline parity target uses `--test-threads 1`. npm emits its existing
`Unknown env config "store-dir"` warning; npm gates still exit 0.

## Coverage and limits

The local differential fixture covers 23 scripted walker scenarios. This is
behavioral coverage, not Rust line or branch coverage; no line percentage is
claimed. Existing source-driven conformance coverage is recorded by its gate.
Contract coverage is HTTP 212/796 (26.6%), WS client-to-server 4/26 (15.4%),
WS server-to-client 6/24 (25.0%), and MCP 88/88 (100%). No coverage baseline or
scenario recording changed in this item.

The fixture still substitutes stage workers, verdict gates, approvals and
handoffs. Real QA gates/handoffs/attempt ledger remain item `51998aea`; evidence,
queued edits, structured stops, profiles, rechecks, replay and budget
acknowledgements remain `16953043`. Work-plan projection and gateway/queue wiring
remain later integration work (`74afb27c` and 3d). These tests do not certify
those deferred paths, native pipeline endpoints, or full-stack web E2E.

Source review also found two approval-adapter coverage gaps: Node's human
fields supply form labels and single-choice options, whereas Rust's current
`StageSpec`/`Ask::Human` do not carry that metadata; Node accepts a caller's
stop event, whereas Rust currently stores `pipeline_stop`. These are source
observations, not newly reproduced runtime failures. Follow-up
`9927d5b6-1cdb-498e-95cb-8a5e312b4f36` adds differential scenarios and adapter
parity before native pipeline routes. No work on that item was implemented here.

Separate source-review gap `a74ffbe4-56e6-4dcd-9683-0d41a13f6d82` audits an
unanswered plan approval followed by resume: both implementations guard the
plan question with first-visit logic. No runtime failure is claimed here. That
item must reproduce the behavior and enforce sign-off before item effects;
any necessary Node fix requires a local upstream patch and formal decision.

The proxy table and `native-routes.json` are unchanged. Pipeline routes remain
proxied. D1-D5 stay fixed. No push or GitHub action is authorized by this QA.

## Repository and cleanup checks

`git diff --check` exits 0. `git diff --exit-code d41b21c1 -- src/ mcp-server/
web/ rust/crates/octipus-api/native-routes.json` exits 0 with no output.
Final Docker listings (both exit 0) show the same 19 labelled Rust-test
containers, all predating this stage, and no `octipus-conformance=1` containers.
No container created by this stage remains. Pre-existing containers were left
alone; no `octipus-arena-*` container was touched. No push or GitHub action ran.
