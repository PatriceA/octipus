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
