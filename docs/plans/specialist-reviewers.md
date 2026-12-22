# Specialist reviewers: a review panel inside Code Review

Status: **dropped by the owner on 2026-12-22**. Code Review keeps its single
reviewer. Step 0, a bug fix the plan depended on, merged in #649, and step 1
measured the panel with two models. With the stronger one it found no more than
one reviewer; with the weaker one it found 9.5 points more, just under the 10
the rule asks for. Steps 2 to 4 are not built and are kept as a record of the
design.

Apart from step 0, the findings about `main` below come from reading the code.

## Why

The *Code Review* stage of the Full Development Cycle
(`contract/seeds.json`, `presets[0].steps[4]`) is one reviewer with one
checklist: correctness, security, performance, error handling, quality,
tests, dependencies, build results. Two results suggest a few focused
reviews find more than one general one:

- Human inspection: reviewers who each looked for one kind of defect found
  about 35% more defects than teams sharing one general checklist (Porter,
  Votta and Basili, IEEE TSE 1995, doi 10.1109/32.391380).
- LLM judges: a panel with distinct roles matched human judgment better than
  one judge, and did worse when every member had the same role (ChatEval,
  arXiv 2308.07201).

Both are quoted as reported in Google Cloud's
[5 agent orchestration patterns backed by research](https://dev.to/googlecloud/5-agent-orchestration-patterns-backed-by-research-2l43),
the write-up behind the CS Dojo video "7 agent orchestration patterns backed
by research". We have not reproduced either. Step 1 measures it on our own
prompts before anything becomes a default.

The project already works this way by hand: #645 was read by five reviewers,
split by area of the diff, and its description lists the defects they found.
That split was by area, not by kind of defect, and had no single-reviewer
run to compare with, so it is a precedent and not evidence.

## What main has today

| Piece | Where (`rust/crates/`) |
|---|---|
| Stage visit, shared by the serial walker and parallel lanes | `visit_step` / `visit_step_inner`, `octipus-agent/src/pipeline_walk.rs` |
| One worker per stage | `PipelineEffects::run_stage` → `run_worker`, `octipus-api/src/pipeline_effects.rs` |
| Read-only enforcement | write tools removed (`stage_tools`), git snapshot before and after; a violation pauses the run and keeps the report (`pipeline_walk/retained.rs`) |
| Findings acted on | *Address Review* reads `{{previousOutput}}`, then QA, then `qa_fail` back to Implementation |
| Focused roles | `review` and `security` in `contract/seeds.json` |
| Waiting for an agent slot | `StageResult::AtCapacity`: the walker waits 500 ms and visits the stage again |
| Fenced-JSON parsing and one correction turn | `verdict_fence_bodies`, `qa_verdict_correction_input`, `octipus-agent/src/qa_gate.rs` |

Three things on `main` get in the way:

1. **`security` is on the builder's lane.** `canonical_topic` maps `security`
   to `build` and `review` to `verify`. A security reviewer that used its
   role's topic would share the model that wrote the code.
2. **The same-model notice is gone.** `docs/plans/gauntlet-loop.md` describes
   a `qa_same_model` notice. The Rust code had none; it was restored on
   2026-12-22, and covers Code Review as well as QA.
3. **Custom recipes cannot declare review stages.** `step_config`
   (`octipus-api/src/routes/pipelines.rs`) refuses unknown fields, and its
   list has no `readOnly`, `runsCommands` or `verifyCommand`.

## Design

### D1. The panel runs behind `run_stage`, not in the graph

`octipus-agent/src/pipeline.rs` compiles three shapes on purpose: chain, plan
loop and human step. A parallel branch with a join would bring partial
failure and half-finished resumes into the graph for one use case.

Instead `run_stage` branches: with a panel, it runs one worker per reviewer,
waits for all of them and returns **one** `StageResult`. The graph, edges and
retries do not change. `AGENTS.md` requires the serial and lane paths to stay
equal; both reach the panel through `visit_step`, so there is one
implementation, tested on both.

### D2. Template field

On `StageSpec`, parsed in `template_specs`:

```rust
pub struct ReviewPanel {
    /// Prompt template. Empty after expansion = run the stage as today.
    pub enabled: String,
    pub reviewers: Vec<Reviewer>,
}
pub struct Reviewer {
    pub key: String,           // "correctness", "security", ...
    pub focus: String,         // one sentence: what this reviewer looks for
    pub role: Option<String>,  // default: the stage's role
    pub topic: Option<String>, // model lane; default "verify", NOT the role's topic
    pub lead: bool,            // exactly one per panel
}
```

- `enabled` works like `verifyCommand: '{{param.verifyCommand}}'`: a recipe
  parameter fills it, and empty means off.
- `topic` defaults to `verify` because of point 1 above. `run_worker` and
  `stage_model` resolve the model from the role's topic only, so both need
  this override.
- Validation (`stage_errors`): 2–5 reviewers, unique keys, exactly one
  `lead`, stage is `readOnly`, and not a `qa_validation`, `producesArtifacts`
  or `producesPlan` stage. QA stays the one auditor of record.

### D3. The lead reviewer

One reviewer is the lead. It does three things the others do not:

- **Runs the checks** (tests, lint, types), so they run once and not once per
  reviewer.
- **Owns the handoff block.** The walker reads the stage's raw reply for
  environment blocks, pending decisions, deferrals and dependencies
  (`after_reply`). Only the lead gets `HANDOFF_EMIT_INSTRUCTION`; control
  blocks from the others are stripped.
- **Is required.** Without its report the stage has no result (D6).

Default panel:

| key | role | lane | focus | lead |
|---|---|---|---|---|
| `correctness` | `review` | verify | Logic errors, edge cases, error handling, performance, tests that miss the change | yes |
| `security` | `security` | verify | Injection, access control, secrets, unsafe input, dependency risk | |
| `simplicity` | `review` | verify | Needless complexity, duplication, naming, conventions, dead code | |

### D4. What each reviewer is told

The stage input as built today, plus:

- `YOUR FOCUS: <focus>`
- `OTHER REVIEWERS COVER: <their focus lines>. Report a defect outside your
  focus only if it is critical.` Without this the panel drifts into several
  copies of the same review.
- The item's base commit and `git diff <base>`, with the diff inline when it
  is small. Reviewers have `shell`; the `security` role has no `git` tool.
- A fenced `json` report:

```json
{
  "findings": [
    { "severity": "critical|major|minor", "file": "src/x.rs", "line": 42,
      "issue": "...", "evidence": "...", "fix": "..." }
  ],
  "checked": ["..."],
  "notChecked": ["..."]
}
```

A missing or malformed block gets one correction turn, then counts as a
failed review.

The base commit is known for a lane (`plan_items.lane.worktree.baseSha`). A
serial run records none, so the walker must store the full HEAD in
`WalkState` when an item starts. With no base, the prompt says so and the
reviewer works from the previous output, as today.

### D5. Merging is code, not another model turn

A synthesizer model would cost a turn and could drop a finding silently.

1. Collect findings from every reviewer that finished.
2. Join two findings only when they name the same file, lines within 3, and
   come from different reviewers. Keep the higher severity, both keys and
   **both texts**: two distinct defects can sit on neighbouring lines.
3. Sort by severity, then file and line.
4. Render one markdown report: reviewers that did not run, the findings,
   `checked` / `notChecked` per reviewer, then the lead's command results.

The report plus the lead's handoff block is the stage's raw reply, so
Address Review needs no prompt change. Counters are combined: commands, model
calls and usage are summed, uncertain-action ids are joined.

Per-reviewer status, model, agent id, tokens and findings go to
`pipelines.metadata.reviewPanels.<node>.<item>`, written with `jsonb_set` in
SQL like `stageProviders`, so lanes do not overwrite each other. Node rows
are reused by every item, so a column there would keep only the last one.
No migration is needed.

### D6. Failures stay visible

- **Lead fails:** return its `StageResult`. The walker's handling of refusals,
  quota, login, network and contract failures applies unchanged.
- **Another reviewer fails:** the stage continues, and the report opens with
  `Security review did not run: <reason>`. A network failure is the
  exception: it is returned like the lead's, so the stage waits and retries.
- **Nothing checked:** zero findings with an empty `checked` list is a failed
  review, not a clean one.
- **A file changed:** reviewers share a worktree, so per-worker snapshots
  would blame all of them. The panel takes one snapshot around all reviewers
  and returns `FailureKind::ReadOnly` with the merged report. The run pauses
  and the coordinator can accept the report, as for any read-only stage. The
  message cannot say which reviewer wrote the file.

### D7. Slots and budget

- `run_worker` returns `AtCapacity` when no slot is free. Passed up, that
  would rerun the whole stage, so the panel retries only the refused reviewer
  until the run is cancelled.
- `agent.maxConcurrentAgents` defaults to 10. Three lanes in review would ask
  for nine. The panel always spawns with `keep_free_slots: 1`, on serial runs
  too, to leave a slot for chat.
- A stage token cap is split evenly between reviewers. Tokens are summed into
  the one `StageResult`, so node, item and pool totals stay right.

### D8. Resume

`save_partial` keeps one text per attempt, so concurrent reviewers would
overwrite each other. A panel saves each finished report by reviewer key,
next to `partial` in both places it is stored: the checkpoint state and
`plan_items.lane.walk`. `WalkState` gains the field so it survives a reload.
A resumed attempt runs only the reviewers with no saved report; a new attempt
starts all of them. Text from an unfinished reviewer is not kept.

### D9. Same-model warning

`metadata.stageProviders` records the model of each stage. When a reviewer
resolves to the Implementation stage's model, the merged report and the
pipeline view say so. This covers panels only; bringing back the general
`qa_same_model` notice is separate work.

### D10. No "review until everyone approves" loop

Octipus already has a bounded loop: Address Review fixes, QA judges, and
`qa_fail` returns to Implementation until retries run out and a person
decides. The panel feeds that loop and adds none.

## Steps

### Step 0. Give preset stages their role back (done, #649)

Every preset stage ran as `general`, because `template_specs` read a `role`
field that recipes do not have. It now resolves the role from `topic`, so Code
Review runs as `review` on the `verify` lane. File changes are now judged only
by the stage's own `readOnly`; a read-only role just loses its file-writing
tools. The panel's snapshot (D6) follows the stage flag too.

### Step 1. Measure, with no product change

The cases and the script are in [`eval/review-panel/`](../../eval/review-panel/README.md).
24 small diffs, 20 with 35 planted defects and 4
clean, compare (a) today's Code Review prompt with (b) the three focused prompts
merged by D5, on the same model, and (c) the panel with `security` on a second
model. A fourth arm merges three runs of (a), to tell the effect of focus from
the effect of asking three times.

`octipus eval` cannot run this: unit mode makes one completion per test, and
`--integration` goes through chat routing. The script gives every arm the same
diff and file context without tools. That measures the prompt split, not tool
use, so step 3 checks it on real runs.

Decide from the numbers, by the rule in that README. The token cost is unknown;
three times the review stage is the working ceiling. If the split does not find
clearly more defects, stop here and record the result.

#### Result, 2026-12-22

DeepSeek V4.1 Flash 1214 (OpenRouter, Cloudflare) for every reviewer, three
repeats, 288 calls, $0.37. No second model, so arm (c) was not run.

| | single | panel | single x3 |
|---|---|---|---|
| Reviews scored | 72 | 72 | 24 |
| Planted defects found | 100% | 100% | 100% |
| Critical or major false alarms per diff | 0.28 | 0.17 | 0.29 |
| Other real problems reported per diff | 1.5 | 2.0 | 2.6 |
| Cost against `single` | 1x | 3.1x | 3.0x |

- **The rule says stop.** The panel had no gain over one reviewer or over three
  plain reviews, and cost slightly more than the 3x ceiling.
- **The test could not have shown a gain.** One reviewer already found
  everything, so this says nothing about harder defects. It does show that small
  diffs with textbook defects need no panel, even on a cheap model.
- "Other real problems" are true findings that were not planted, such as missing
  tests. They hint that asking three times helps more than focus lines do, but
  they were not the measure chosen beforehand.
- One session wrote the cases and judged all 1,330 findings, without seeing the
  arm. The word matching alone gives 99%, 99% and 100% found. Case 24 was meant
  to be clean but has a real flaw: it drops non-ASCII dashes and joins the words.

#### Second model, 2026-12-22

Mistral 5 Nano (OpenRouter, Mistral) on the same cases, to leave room for a
gain: 288 calls, $0.30, one reply unusable. The same session judged all 474
findings to the same standard, without seeing the arm.

| | single | panel | single x3 |
|---|---|---|---|
| Planted defects found | 90.5% | 100% | 94.3% |
| - correctness | 100% | 100% | 100% |
| - security | 97% | 100% | 100% |
| - simplicity | 57% | 100% | 71% |
| Critical or major false alarms per diff | 0.04 | 0.06 | 0.08 |
| Cost against `single` | 1x | 2.3x | 3.0x |

- **The rule still says stop, narrowly.** Parts 2 to 4 hold. Part 1 does not: the
  gain is 9.5 points (95% interval 2 to 18), and 10 were needed. Counting a
  defect only when the finding itself describes it, not just its fix, gives 12.4
  points (3 to 22), which would pass. That count was added after the fact.
- **Nearly all of the gain is simplicity**: 9 of the 10 misses are dead code,
  repeated code or a misleading name. The tenth is a security defect in the one
  review with no usable reply.
- **One extra reviewer does the same.** `single` plus the simplicity reviewer also
  finds 100%, for about 1.5x the cost. This was seen afterwards on the same
  data, so it is an idea to test, not a result.

If this is reopened, test that pair first, not the panel, and on harder cases:
larger diffs, and defects that really got past review, taken from this
repository's fix commits.

### Step 2. Engine

- `ReviewPanel` on `StageSpec`, parsing, validation, topic override (D2).
- Panel branch in `run_stage`: inputs, concurrent workers, correction turn,
  merge, failures, snapshot (D3–D7).
- Base commit for serial items (D4), saved reports (D8), warning (D9).
- `reviewer_started` / `reviewer_finished` events through `pipeline_event`.

Tests, serial and in `tests/pipeline_lanes.rs`:

- Merge: joined findings keep both texts; severity conflict; malformed block
  corrected once, then failed.
- Lead failure keeps its failure kind; another reviewer's failure is named in
  the report; an empty review is a failure.
- A restart with one report saved runs only the other two.
- One free slot: reviewers run one after another and all finish.
- A changed file pauses the run with the merged report retained.
- `security` resolves to the `verify` lane.
- A control block from a non-lead reviewer has no effect.

Gates: the Rust commands in `AGENTS.md`.

### Step 3. Preset, API and UI

- **Preset:** add the panel and a `reviewPanel` parameter, empty by default,
  to Full Development Cycle in `contract/seeds.json`. Unedited installs pick
  it up at boot (`reconcile_preset`); edited copies keep their version. The
  seed comparison against Node and the baselines that contain the preset will
  differ, so record that as a deliberate deviation.
- **Real runs:** compare a few runs with and without the panel before turning
  it on by default.
- **Bug Fix** is unchanged. It has no Code Review stage, and the article
  reports no gain from parallel subagents on small fixes (arXiv 2610.10263).
- **Pipeline view:** one row per reviewer (status, model, tokens, findings).
- **Custom recipes:** accept `reviewPanel` and `readOnly` in `step_config`,
  `contract/openapi.json` and the editor in `web/app/pipelines/page.tsx`.
  Can ship later than the preset.

### Step 4. Chat-side reviews

For "review this PR" in chat, the root can already spawn parallel `review`
children. Add to `octipus-agent/prompts/delegation-prompt.md`: for a
non-trivial review, spawn 2–3 reviewers with distinct focus lines and the
"others cover" clause, let one run the checks, and merge into one list. No
new tool. Skip this if step 1 shows no gain.

## Later

- One focused re-review after Address Review, by the reviewers that raised
  critical or major findings.
- A separate `performance` reviewer for changes to hot paths or queries.
- Sending `security` only the files that handle input, access or secrets.

## Open questions

- Should `security` also be required when the diff touches access control,
  cryptography or input handling?
- Does the `review` role prompt need a shorter variant for panel members, so
  its general checklist does not undo the focus line?
