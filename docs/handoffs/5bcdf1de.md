# Item 5bcdf1de — task countdown fixtures stable across UTC days (re-verification, 2026-12-01)

The fix landed in `20fd2bbd` (see `docs/plans/rust-port-plan.md`, "Items 9469b78f + 5bcdf1de"):
task fixture due dates are relative to the run's UTC day (`dueIn(days, hour)`), and the tasks
scenario waits past UTC midnight when it would start within five minutes of it (`midnightWait`).
This stage re-verified the acceptance criteria on the lane worktree at `3067dc3a`
(rust-port with upstream merges through #615). No conformance code or baseline changed.

## Acceptance criteria

- Deterministic countdown on several simulated UTC dates, including midnight:
  `conformance/test/date-stability.test.ts` checks `dueIn(6|7)` on five clocks (both sides of
  midnight, month and year end, Feb 28) and `midnightWait` on both sides of the guard window.
- Negative regression: the same file asserts that a changed due date (6 → 5 days) still
  changes the normalised recording and that a one-day backend clock move shows `due in 5 days`.
- Conformance gates (from `conformance/`): `npm test` exit 0 (269/269 + 14/14),
  `npm run lint` exit 0, `npm run typecheck` exit 0, `npm run coverage` exit 0.
- Fresh compares on 2026-12-01 (UTC 21:22–21:36), 42 recordings each:
  - `npm run compare`: exit 0 twice ("No differences from the baseline").
  - `CONFORMANCE_TARGET=rust npm run compare`: exit 0 twice.

## What went wrong first (environment, not the item)

- `npm run typecheck` exited 1 (`TS2307: Cannot find module '@modelcontextprotocol/sdk/client/index.js'`)
  because the new lane worktree had no `conformance/node_modules`. `npm ci` in `conformance/` fixed it.
- The first four compares all exited 1 with "42 recording(s) differ from the baseline".
  The root diff was `$.db.capabilities`: the `mcp` capability probed as unavailable
  ("mcp-server not built") because the worktree had no `mcp-server/dist/index.js`
  (`src/capabilities/service.ts:72` checks that file). The changed row moved the uuid labels,
  which then cascaded into every recording. `npm ci && npm run build` in `mcp-server/` fixed it.
- One Node compare after that died with `container … is not running` on its own Postgres
  container mid-run (other lanes were running Docker-heavy tests at the same time). A rerun passed.
  It was not a diff.

## Known-issue candidates

- Fresh lane worktrees lack `conformance/node_modules` and `mcp-server/dist`. A compare there
  shows a 42-recording diff that looks like a regression. The conformance harness could refuse
  to record when `mcp-server/dist/index.js` is missing, or the lane setup could build it.
- A conformance Postgres container stopped mid-run while other lanes were running. The cause is
  unknown (container cleanup by another lane, or memory pressure).

## Independent QA — 2026-12-01, based on c7b497a1

Added six deterministic tests in `conformance/test/task-countdown-qa.test.ts`:
exact five-minute guard boundary and the next millisecond; leap-day/year rollover
through the real Node task ranker; midnight/last-hour/past-day offsets; invalid
clock/day/hour rejection; countdown-only negative normalization regression; and
an isolated observational fixture/ranking/normalization benchmark. Clocks are
explicit inputs; no global clock changes or shared mutable fixtures.

### Commands run in this QA stage

Conformance commands ran from `conformance/`; Cargo commands from `rust/`.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `npm test` before additions | 0 | 269 outer tests + 14 nested security tests; 0 failed |
| `npm test` after additions | 0 | 275 outer tests + 14 nested security tests; 0 failed |
| `npm run lint` | 0 | Checked 64 files; no fixes applied |
| `npm run typecheck` | 0 | No TypeScript errors |
| `npm run coverage` | 0 | HTTP 218/797 (27.4%); WS 26/26 + 24/24; MCP 88/88 |
| `cargo fmt --all --check` | 0 | No differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` | 0 | 1187 passed, 0 failed, 30 ignored; 109 result summaries |

Cargo used default parallelism and this worktree's `rust/target`. Full Cargo output
and actual process exit status are saved as ignored local evidence in
`conformance/runs/task-countdown-qa-cargo.log` and
`conformance/runs/task-countdown-qa-cargo.exit` (0).

The new benchmark reported `1000 isolated task countdown operations: 473.18 ms
(observational)`; correctness assertions passed. No machine-dependent timing
threshold or backend latency claim. Coverage above measures contract operations,
not instrumented source lines: tasks 21/21, recurring-tasks 6/6.

### Acceptance and evidence reuse

The two successful fresh Node compares and two successful fresh Rust compares
recorded above belong to the implementation stage at `c7b497a1`; this QA stage
reuses that evidence as instructed, rather than rerunning completed service-heavy
checks. They are not new QA executions. This stage changes tests only, plus this
handoff. Scenarios, normalization rules, baselines, native-route registry and
proxy table are unchanged. Existing and added simulated-clock tests cover the
midnight/date criteria and retain detection of changed task countdowns.

No new product defect found. Lint emitted informational schema-version mismatch
(root schema 2.6.9 versus CLI 2.6.8), and npm emitted its existing
`Unknown env config "store-dir"` warning; both commands still exited 0.

### Cleanup

Post-run Rust-test-labelled container inventory contains only pre-existing
containers plus `octipus-rust-db-test-2720493-9` and `-10`. Process 2720493
was verified as the running artifacts parity target in sibling lane
`lane-0987b669-8e9fb33c`; it is not this stage's process. No containers created
by this stage remain. No container was manually removed; arena containers were
untouched. No push or external GitHub action was performed.
