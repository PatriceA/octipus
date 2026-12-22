# Requirements: parallel work on pipeline plan items

Status: requirements, written 2026-11-30 for the Rust pipeline manager (`octipus-agent` pipeline walker, item 3c-5 and follow-ups). Implemented in both pipeline managers. Node.js: `src/core/agent/pipeline-lanes.ts` and the lane mode of the walker in `pipeline-manager.ts`, merged upstream at `8d5b391c`. Rust: `rust/crates/octipus-agent/src/pipeline_lanes.rs` with `run_lanes` / `walk_lane` / `merge_lane` in `pipeline_walk.rs`; what is covered is in the "Parallel plan-item lanes (R1–R8)" handoff in `rust-port-plan.md`. Both store `dependsOn`, `touches`, `parallel` and lane state in the `plan_items` columns added by migration `0213_parallel_plan_items`. In Node, loop-body stages never carry `requiresApproval` (only the plan sign-off at the loop head, asked before any lane starts), project-wide verify commands run as post-merge gates only when the final remaining item merges (the serial loop's rule), and evidence hooks are not run inside lanes; the end-of-run check runs them on the merged tree. Known-issue numbers (#3, #6, #19, #20) refer to `docs/plans/octipus-known-issues.md` on the `rust-port` branch of the port clone.

## 1. Goal

A pipeline plan often contains items that do not depend on each other (for example two unrelated tool groups). Today the plan loop works on one item at a time, so a 170-item plan takes days of wall-clock time even when most items could run side by side. Parallel item work should shorten wall-clock time without losing the guarantees the serial loop gives today: every item is implemented, tested, reviewed and QA-checked on its own changes, the branch stays green, and the user stays in control of cost.

Parallel work does not reduce total token use. It increases the rate at which a budget is spent, and it adds some overhead (worktrees, merges, re-running gates after a merge). The design must make that trade-off visible to the user.

## 2. How the Node implementation works today

These facts were read from the Node source on `main` at `922463d6` and are the baseline the Rust version replaces.

- **The loop is a group of stages, not a single stage.** In `src/core/agent/pipeline-graph.ts`, a maximal run of consecutive stages that declare `loopOverPlan` becomes the body of one synthesized `foreach` node. For each plan item the body runs as a chain (in the Rust-port template: Implementation → Testing → Code Review → Address Review → QA Validation). A failing QA verdict sends the item back to an earlier body stage (`retryTargetStage`, defaulting to the first body stage), up to the retry limit. The loop head then takes the next pending item.
- **Plan items are strictly ordered.** Items carry an `ordinal`. Dependencies are expressed only by order: `update_pipeline_items` can insert a prerequisite with `beforeItemId`, and the manager runs an earlier pending item before the active one (`pipeline-manager.ts` around line 1525). There is no explicit dependency field and no notion of which files or resources an item touches.
- **Stage workers already go through the global agent cap.** Each stage is started with `rootAgent.spawnWorker(...)` (`pipeline-manager.ts` around line 3464). That path ends in `agent-manager.ts` `spawnInEnvironment`, which refuses a new agent when `config.agent.maxConcurrentAgents` running agents exist (default 10, setting `agent.maxConcurrentAgents`, also `MAX_CONCURRENT_AGENTS`) and checks the per-user quota `concurrentAgents` (`db/schema/user-quotas.ts`).
- **Swarm limits are separate.** `spawn_child` trees use `config.swarm.levelDefaults` per depth (`fanOut`, `maxPendingDetached`: root 6/6, agent 4/3, subagent 0/0) and `swarm.perUserSpawnsPerMinute` (30). These bound how many children one agent may spawn; they do not apply to pipeline stages.
- **Git worktree isolation already exists for swarm children.** `src/core/swarm/worktree.ts` gives coding CLI children their own git worktree when `swarm.worktreeIsolation` is on (default off, with `worktreeLinkNodeModules`), and `src/core/swarm/orphan-reaper.ts` cleans up stale worktrees.
- **Budget is one pool per run.** `pipeline-budget.ts` forecasts the remaining cost as average spend per finished item × remaining items, and pauses the run at a gate when the forecast exceeds the pool.
- **One pending decision pauses the whole run** (known issue #3). With parallel items that would stall every lane, so it must change together with this feature.

## 3. Answers to the open questions

### 3.1 What runs in parallel: the whole loop body per item

The unit of parallelism is a **plan item running its whole loop body**, not a single stage.

Reasons:

- The body is a feedback chain. Testing, review and QA judge the changes one Implementation stage made, and a QA failure sends the item back to Implementation. If only Implementation ran in parallel, Testing would see a tree that mixes several items' unreviewed changes, and a QA failure could not be attributed to one item.
- Every stage after Implementation needs a stable tree that contains exactly that item's changes. That is only possible if each item works in its own git worktree for its whole body.
- The user then has nothing to mark at stage level. A template declares the loop once; the run decides how many items may be in their loop body at the same time.

Consequences:

- Each parallel item runs in its own git worktree on its own branch, created from the current tip of the run branch when the item starts. This reuses the swarm worktree module (`worktree.ts`) and the orphan reaper rather than adding a second implementation.
- When an item passes QA, its branch is merged into the run branch through a single **merge lane** that handles one merge at a time. After each merge the required gates run once on the merged tree. If the merge conflicts or a gate fails after the merge, the item goes back into its loop for a fix on top of the new tip. It is not reported as done until its merge is green.
- Stages outside the loop (requirements, final summary) stay serial.

### 3.2 Who decides which items are independent

Independence is decided from declared data, checked by the scheduler, and overridable by the user. It is not left to a model's judgement while the run is going.

1. **The planner declares it.** The planning stage (the stage with `producesPlan`) must give each item:
   - `dependsOn`: item ids that must be merged before this item may start;
   - `touches`: what the item changes, as repository paths or globs and named shared resources (for example `db-schema`, `conformance-baseline`, `CHANGELOG`, `native-routes.json`, a crate name).

   Items added later (`plan__add_items`, `update_pipeline_items`) carry the same fields. A missing `touches` means "touches everything", so such an item never runs next to another one.
2. **The scheduler checks it deterministically.** Two items may run at the same time only if neither depends on the other, directly or transitively, and their `touches` do not overlap. Some resources are always serial: schema migrations, recorded baselines and the plan document itself.
3. **The user can override it.** In the pipeline view the user can pin an item as serial, force two items apart, or mark an item independent. Overrides are stored on the item, shown in the plan and recorded in the run history.
4. **The merge lane is the safety net.** If a merge conflicts or a gate fails after a merge despite the declaration, the item is requeued to run serially, and the run history records that its `touches` declaration was wrong.

### 3.3 How many parallel workers

Reuse the existing limits; do not add a separate pool.

- New per-run setting `maxParallelItems`, default **1**. With 1 the run behaves exactly as today.
- Every stage worker of a parallel item counts against the existing global cap `agent.maxConcurrentAgents` and the per-user quota `concurrentAgents`, through the same spawn path that stages use today. The effective number of lanes is `min(maxParallelItems, free agent slots, provider lane limits)`. The scheduler must leave at least one agent slot free for interactive chat, and should leave one free for the root coordinator.
- When the cap is reached, the scheduler waits for a free slot instead of failing the item. Today a refused spawn surfaces as `ConcurrencyLimitError`; a pipeline lane must treat it as "wait" and keep its place in the queue.
- Swarm `levelDefaults` (`fanOut`, `maxPendingDetached`) keep bounding `spawn_child` trees inside a stage. They are not the pipeline's lane count and must not be reused for it. The only parts shared with the swarm are the global agent cap, the per-user quota and the worktree module.
- **Heavy gates need their own limit.** A full workspace test run is CPU- and memory-heavy (about 11 minutes even in parallel on this machine). The run therefore has a **heavy-gate semaphore**, default 1, so that N lanes do not start N full suites at once. Lighter gates (fmt, clippy, focused tests) are not limited by it.
- Provider rate limits per model lane apply on top. If a provider reports a rate limit, the lane backs off; other lanes continue.

### 3.4 Who decides when to work in parallel

The user decides. Parallel work is opt-in for each run.

- `maxParallelItems` is set when the pipeline is created and can be changed while it is running. Unlike the token budget today (known issue #6), changing it must not require a pause. Lowering it lets running items finish and starts no new ones until the count is below the new limit.
- When the user raises the value, the view shows what it means: expected wall-clock time, spend per hour, and the forecast of the pool, so the faster burn is visible before it happens.
- A template may set a default (for example 2 for a porting template); the user's value always wins.
- The planner never turns parallelism on by itself. It only supplies `dependsOn` and `touches`.

## 4. Requirements

### R1 Plan items carry dependency and footprint data
- Plan item schema gains `dependsOn: ItemId[]`, `touches: string[]` and `parallel: auto | serial` (user override).
- The planning stage prompt and the `plan__add_items` / `update_pipeline_items` tools accept and validate these fields; an unknown `dependsOn` id is an error.
- **Test:** a plan with A, B (depends on A) and C (touches a path A touches) never runs B before A is merged, and never runs C alongside A.

### R2 Scheduler for item lanes
- The foreach head starts up to `maxParallelItems` items whose dependencies are merged and whose `touches` do not overlap with any running item, in ordinal order among those eligible.
- An item waiting for a free agent slot or a free heavy gate is shown as `queued (waiting for …)`, not failed.
- **Test:** with `maxParallelItems=3` and five independent items, at most three run at once. When one finishes, the next starts, and the order of starts follows ordinal order.

### R3 Worktree per item
- Each running item gets a git worktree and branch from the current run-branch tip, reusing the swarm worktree code. All its stages use that worktree as their working directory.
- Worktrees are removed after a successful merge or when the item is skipped, and the orphan reaper cleans up worktrees whose item is no longer active.
- Nothing a lane starts for testing outlives it. Every process a lane stage spawns (the CLI agent, its shell commands, stage verify commands and test containers) gets `OCTIPUS_LANE_ID` (the plan item id) and `OCTIPUS_LANE_WORKTREE` (the worktree path). Tests label the containers and networks they start with `octipus.lane=$OCTIPUS_LANE_ID` when that variable is set. At every stage boundary and whenever the lane stops running (merged, skipped, failed, requeued, blocked or halted), the lane teardown (`src/core/agent/lane-teardown.ts`) sends SIGTERM, then SIGKILL after a short grace period, to every process whose working directory or arguments reference the worktree or whose environment carries the lane id. The Octipus server and its ancestors are never signalled. The teardown then removes the containers and networks labelled with the lane id and records what it removed in the run history as a `lane_teardown` event. Without Docker, the container step is skipped. The orphan reaper applies the same cleanup to lanes whose worktree is gone or whose plan item is no longer pending or running. Label values that are not plan-item ids are never touched.
- **Test:** two items that edit different files in parallel each see only their own changes during Testing.

### R4 Merge lane and post-merge gates
- A QA-passed item is merged into the run branch through a single merge lane. After the merge, the required gates run on the merged tree under the heavy-gate semaphore.
- A conflict or a red post-merge gate sends the item back into its loop on top of the new tip, with the conflict or failure as evidence. The item stays not-done until the merge is green.
- **Test:** two items that both append to the same file (one declared wrongly as independent) produce a conflict. The second item is requeued serially and finishes green.

### R5 Decisions, approvals and failures affect only their own item
- A pending decision, an uncertain-action record, a provider refusal or a failed item blocks only that item's lane; other lanes continue. This replaces the whole-run pause from known issue #3.
- The run pauses as a whole only when the user pauses it, the budget gate fires, or no lane can make progress.
- **Test:** item A waits on a user decision while B and C finish and merge; answering A resumes only A.

### R6 Budget with parallel lanes
- The forecast reserves the projected cost of every running item before starting another one. A new lane starts only if spent + reserved running cost + forecast for the new item fits the pool.
- The budget view shows spend per hour and per lane, in addition to the existing totals (known issue #19).
- Raising the pool or changing `maxParallelItems` must not require a pause (known issue #6).
- **Test:** a pool that fits two more items with three lanes free starts exactly two.

### R7 Visibility
- The pipeline view and the plan checklist show one lane per running item: stage, worktree, queue reason, and merge state. Lane state comes from the pipeline itself, not from manual refreshes (known issue #20).
- The run history records every scheduling decision (started, queued and why, requeued serially and why).

### R8 Defaults and compatibility
- `maxParallelItems` defaults to 1. With 1, scheduling order, outputs and history must be identical to the serial walker, proven by the existing pipeline-walker parity scenarios.
- Templates without `touches` data never run items in parallel.

## 5. Out of scope
- Running separate stages of one item in parallel, for example Code Review alongside Testing.
- Parallel stages outside the plan loop.
- Spreading lanes across machines.
