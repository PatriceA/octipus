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
