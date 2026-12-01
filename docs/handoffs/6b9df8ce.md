# Item 3b-3: work plans library (plan/task-state store and revision semantics)

Scope: the rest of `src/shared/work-plan.ts` after the projection part of item
#55 (43ddd441). Code: `rust/crates/octipus-agent/src/work_plan.rs`.

## Completed scope

- `PlanUpdate::parse` (`planUpdateSchema`) and `PlanPatch::parse`
  (`planPatchSchema`, strict: unknown keys, `newPlan: true`, duplicate step ids
  refused).
- `expand_work_plan_patch` (`expandWorkPlanPatch`), including the re-parse of
  the merged plan through the update schema and `explicitEvidenceUpdates`.
- `parse_work_plan_input`: how the `update_work_plan` tool reads its arguments
  (patch unless `steps` or `newPlan: true`), so the later tool item reuses it.
- `revise_work_plan` (`reviseWorkPlan`): revision check, pending-feedback guard
  on `newPlan`, pipeline fields carried over, completed-step guard (title and
  evidence kept, explicit evidence appended or deduplicated, 2000-character
  limit), feedback replies, ownership taken from the pipeline
  (`sourcePipelineId` dropped), archive of 20 previous plans, 100 history
  entries. Time and new plan id are parameters.
- `add_plan_feedback` (`addPlanFeedback`) and `format_work_plan`
  (`formatWorkPlan`, compact and full, control characters replaced).
- Stored-plan validation in `WorkPlanState::from_stored`: the
  `storedPlanSchema` limits (details 50 000, 20 steps, 50 feedback, 100
  history, 20 previous plans, step id 1–80, evidence 2000), stored step titles
  trimmed, `null` for an optional key refused, `2.0` accepted as an integer
  revision.

## Parity evidence

`rust/crates/octipus-agent/tests/work_plan_parity.rs` runs 47 scripted ops
(full updates, patches, refusals, evidence merges, feedback, new plan with
archive, stored pipeline-projected state patched by a coordinator, invalid
stored states, terminal views) on one evolving state through Node
(`tests/work-plan-peer.ts`, fixed clock and ids) and through Rust. Every
resulting state and every answer is equal. Node's answer is recorded in
`tests/fixtures/work-plan.json` (`RECORD_WORK_PLAN_FIXTURE=1`), checked by
`rust_matches_the_recorded_fixture` and `fixture_is_not_degenerate` so the
check survives phase 6.

## Deviations

- Schema errors are strings starting `Invalid `; Node throws a `ZodError`
  whose text differs. The parity test compares only that a schema error
  occurred. The tool item decides how the error is shown to the model.

## Not done here

- Known issue 24 (value-based no-change guard in the pipeline projection)
  stays open: the plan-tool parity test still compares `sessions.metadata`
  with Node, so `project_pipeline_plan` keeps Node's always-revise behaviour.
  Fix it when that parity ends (Phase 6).
- The `update_work_plan` / `get_work_plan` tools, `submitWorkPlan`, the
  `/plan` commands and `POST /sessions/:id/plan-feedback` are not wired to
  these functions; they belong to their tool, command and route items.

## Gates (run in rust/ of this lane worktree)

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test -p octipus-agent --test work_plan_parity` | 0 | 3 passed |
| `cargo test --workspace --no-fail-fast` | 101 | 1021 passed, 7 failed, 29 ignored; all 7 outside this item (below) |
| `cargo test -p octipus-api --test cron_fire_interop` | 0 | 7 passed, 2 ignored |
| `cargo test -p octipus-tools --test cli_agent_parity --test cli_agent_worker_parity` | 0 | 5 + 4 passed |
| `cargo test -p octipus-tools --test browser_parity` | 0 | 9 passed |

The 7 workspace failures were environmental and pass on rerun:
`cron_fire_interop` (3) failed creating its docker network ("Pool overlaps
with other one on this address space", a subnet held by a parallel lane's
run); `browser_parity` (2: the test and its re-executed child) saw Chromium
processes from a concurrent run; the
two CLI-agent peers failed with "CLI tool bridge is not built" because this
fresh worktree had no `mcp-server/dist`. The rerun followed
`npm ci --prefix mcp-server` and `npm run build --prefix mcp-server` (exit 0,
untracked build output only).

## Known-issue candidates

- Test infrastructure: `octipus-api/tests/common` picks docker subnets
  `11.222.<n>.0/24` that collide between parallel lanes, and the CLI-agent
  parity peers need a built `mcp-server/dist` that a new lane worktree does
  not have. Both make a lane's first full workspace run fail for reasons
  unrelated to its item.

## QA: boundary regressions

Added eight tests in `rust/crates/octipus-agent/tests/work_plan_parity.rs`:

- Schema string boundaries use astral Unicode characters: exact limit and
  one extra for title, goal, summary, step id, step title and evidence, with
  live Node comparisons of both response and complete stored-state shape.
- Feedback cap (50), exact 2000-UTF-16-unit feedback, and atomic rejection of
  a valid reply followed by an invalid reply; retry at the same revision.
- History retention (100) and archived-plan retention (20), including which
  oldest entries are discarded, compared with Node.
- Completed evidence rejects over-2000-UTF-16-unit additions both when
  concatenated and when the addition already contains the old evidence.
- Stored collection limits at their exact boundary and one past it, with
  live Node comparisons; formatting after rejection checks preserved state.
- Missing required nullable `current` and empty stored details, including
  full and compact terminal output, compared with Node.
- Details limit (50,000 Unicode code points), one extra, and the difference
  between update trimming and untrimmed stored details. This large-input
  test runs locally to avoid the Node peer's argv size limit.
- Informational benchmark: 1000 patch/revise/compact-format iterations on
  a 20-step plan, revision and bounded history asserted; no timing threshold.

Found and fixed four parity defects in `work_plan.rs`:

1. Medium: schema limits counted UTF-16 units, rejecting emoji strings that
   installed Zod accepts. Schema limits now count Unicode code points;
   explicit JavaScript length guards still count UTF-16 units.
2. Medium: the completed-evidence guard ran only after concatenation,
   missing replacement/contained additions. It now checks every explicit
   nonblank evidence update after merging, as Node does.
3. Medium: absent `current` was accepted as null. A present nullable field
   is now required, matching `workPlanStateSchema`.
4. Low: empty stored details produced an extra terminal section. Empty
   details are now omitted, matching Node's truthiness check.

Reproduce with `cargo test -p octipus-agent --test work_plan_parity` from
`rust/`. First boundary run exited 101 (5 passed, 1 failed, Unicode title
accepted by Node and rejected by Rust); the missing-current regression run
exited 101 (9 passed, 1 failed, Node rejected while Rust accepted). Final
targeted command `cargo test -p octipus-agent --test work_plan_parity --
--nocapture` exited 0: 11 passed, 0 failed. Its observational debug-build
benchmark took 64.413709 ms for 1000 iterations. Baseline before QA was
3 passed, 0 failed (exit 0).

No Node reference or recorded fixture changed. Known issue 24 remains
deferred. No routes, tools, database integration or proxy ownership changed.
New live-Node boundary comparisons need retained expectations or conversion
when the Node reference is deleted in Phase 6. No instrumented Rust line or
branch coverage measured.

Conformance commands from `conformance/`:

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` | 0 | 259 passed, 0 failed (also passed after dependency installation) |
| `npm run lint` | 0 | 62 files checked; existing Biome schema/CLI version advisory |
| `npm run typecheck` (initial) | 1 | TS2307: missing `@modelcontextprotocol/sdk/client/index.js` and `client/stdio.js` |
| `npm ci` | 0 | installed missing local dependencies; 0 vulnerabilities |
| `npm run typecheck` (after installation) | 0 | no TypeScript errors |
| `npm run coverage` | 0 | HTTP 218/797 (27.4%); client WS 26/26; server WS 24/24; MCP 88/88 |

MCP workspace preparation: `npm ci --prefix mcp-server` and
`npm run build --prefix mcp-server` both exited 0. npm reported an existing
unknown `store-dir` config; conformance installation also reported an
unapproved esbuild install script, but required commands above ran successfully.

Final Rust gates, from this lane's `rust/`:

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | no formatting differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | no warnings |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` | 0 | 1035 passed, 0 failed, 29 ignored, summed across 95 target/doc-test result lines |

Full-run stdout/stderr is retained locally in
`rust/target/work-plan-qa-workspace.log`; the runner's captured exit code is
`rust/target/work-plan-qa-workspace.exit` (0). These are ignored build output.
The run started after the two initially active workspace runs exited. All
previously failing cron, browser and CLI-agent targets passed in this run.
Container inspection used the authorized host Docker CLI because this worker
exposes no dedicated Docker tool. Remaining new test containers were mapped
through their process IDs to another lane (`lane-15bff528-7898639b`); no
containers from this QA run remained. Pre-existing and other-lane containers
were left untouched, including all `octipus-arena-*` containers.

## Review fix: malformed shapes

serde's derives read a struct from a JSON array and a unit enum from a
one-key object (`{"done": null}`); Node's zod schemas accept only objects and
strings. `work_plan.rs` now reads every record field through `record` /
`records` / `nullable_record` / `present_record` (JSON object required) and
every enum field through `name` / `present_name` (JSON string required); the
top-level `from_stored`, `PlanUpdate::parse` and `PlanPatch::parse` require an
object too. New test `malformed_shapes_are_rejected_like_node` runs 18
malformed loads, full updates and patches against live Node: before the fix
12 were accepted by Rust (exit 101), after it all are rejected and equal Node.

| Command (from `rust/`) | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-agent --test work_plan_parity` | 0 | 12 passed, 0 failed |
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast` | 0 | 1036 passed, 0 failed, 29 ignored |
