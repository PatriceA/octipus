# Specialist reviewers: a review panel inside Code Review

Status: proposed, 2026-12-01. Nothing here is built. New feature work is
queued for after the Rust port (see `ROADMAP.md`), so file paths below point
to the Node.js code and move with the port.

## Why

The *Code Review* stage of the Full Development Cycle
(`src/db/seed-presets.ts`, stage "Code Review") is one reviewer with one
checklist: correctness, security, performance, error handling, quality,
tests, dependencies, build results. Two results say a single generalist
review misses more than a few focused ones:

- Human inspection: reviewers who each looked for one kind of defect found
  about 35% more defects than teams sharing one general checklist (Porter,
  Votta and Basili, IEEE TSE 1995, doi 10.1109/32.391380).
- LLM judges: a panel with distinct roles matched human judgment better than
  one judge, and lost that edge when every member had the same role
  (ChatEval, arXiv 2308.07201).

Source: the "team of reviewers" pattern in Google Cloud's
[5 agent orchestration patterns backed by research](https://dev.to/googlecloud/5-agent-orchestration-patterns-backed-by-research-2l43)
and the CS Dojo video "7 agent orchestration patterns backed by research".
We have not reproduced either result. Step 0 measures it on our own stack
before anything becomes a default.

A long checklist also has a cost of its own. A model working through eight
headings gives each one a pass. A reviewer told "you look for security
defects, others cover the rest" spends its whole turn on one thing.

## What Octipus already has

| Piece | Where |
|---|---|
| Read-only review stage, enforced | `readOnly: true` on Code Review, checked by `snapshotStage` |
| Review on a different model | `review` topic → `verify` lane (`src/models/topics.ts`), `qa_same_model` notice |
| Focused roles | `review` and `security` roles (`src/core/agent/roles/`) with their own prompts and lanes |
| Acting on findings | *Address Review* stage, then QA, then `qa_fail` back to Implementation |
| Parallel children with a shared wait | `spawn_child` with `parallelGroup`, `collect_children` |
| Waiting for a free agent slot | `spawnWaitingForSlot` in `pipeline-manager.ts` |

What is missing: a pipeline stage can run only one worker. No stage can run
several reviewers on the same tree and hand one merged list to the next
stage.

## Design

### D1. The panel lives inside one stage, not in the graph

`pipeline-graph.ts` compiles three shapes on purpose: chain, plan loop and
human step. A parallel fan-out with a join would bring partial-failure
rules, resuming half a fan-out, and lanes inside lanes into the graph, for
one use case. DESIGN.md says not to build a general engine for that.

Instead, a step declares a panel. `runStepNode` runs one worker per reviewer
through the same `spawnWorker` call it uses today, waits for all of them,
and merges their reports into the stage output. Still one node, one visit,
one checkpoint, one row in the pipeline view. The graph, edges, retries and
lanes do not change.

### D2. Template field

```ts
// src/db/schema/pipeline-templates.ts, on PipelineStepConfig
reviewPanel?: {
  reviewers: Array<{
    key: string;            // 'correctness' | 'security' | 'simplicity' | custom
    focus: string;          // one sentence: what this reviewer looks for
    role?: string;          // defaults to the stage role ('review')
    topic?: string;         // defaults to the role's topic; lets the operator bind a different model
    toolIds?: string[];     // defaults to the stage's toolIds
    required?: boolean;     // the stage fails if a required reviewer fails (default false)
    runsCommands?: boolean; // only the reviewer that runs the checks; default false
  }>;
};
```

With `reviewPanel` set, the stage's `promptTemplate` becomes the shared
part: task, diff, previous output. The framework appends each reviewer's
focus block (D3). Stage-level `readOnly` applies to every reviewer.
`runsCommands` moves to the reviewer level, so the test suite runs once
rather than three times.

Validation (`pipeline-validation.ts`): 2–5 reviewers, unique keys, at least
one `required`, no `producesArtifacts`, no `producesPlan`, and not on a
`qa_validation` stage. QA stays the one auditor of record.

### D3. What each reviewer is told

Every reviewer gets the same input as today's single reviewer, plus:

- `YOUR FOCUS: <focus>`.
- `OTHER REVIEWERS COVER: <the other reviewers' focus lines>. Report a
  defect outside your focus only if it is critical.` This keeps the panel
  from writing three copies of the same general review, which is how
  ChatEval's same-role panel lost its advantage.
- The diff for the item at the top, rather than "the implementation
  above". The base is the lane worktree's `baseSha` under parallel lanes,
  or the workspace HEAD recorded when the item started on a serial run
  (`workspaceHead`). Nothing computes this diff today: step 1 adds it, and
  a run with no recorded base falls back to the uncommitted changes plus
  the last commit, and says so.
- An output contract: a fenced `json` block parsed with the existing
  `verdictFenceBodies` helper.

```json
{
  "findings": [
    { "severity": "critical|major|minor", "file": "src/x.ts", "line": 42,
      "issue": "...", "evidence": "command output or code quote", "fix": "..." }
  ],
  "checked": ["..."],
  "notChecked": ["..."]
}
```

A reviewer whose block is missing or malformed gets one correction turn, as
the QA verdict does (`qaVerdictCorrectionInput`). After that its report
counts as a failure (D5).

Default panel for the Full Development Cycle:

| key | role / lane | focus | runs checks | required |
|---|---|---|---|---|
| `correctness` | `review` / verify | Logic errors, edge cases, error handling, tests that miss the change | yes (tests, lint, types) | yes |
| `security` | `security` / security | Injection, authz, secrets, unsafe input, dependency risk | no | no |
| `simplicity` | `review` / verify | Needless complexity, duplication, naming, conventions, dead code | no | no |

Performance stays with `correctness` until step 0 shows it deserves its own
reviewer.

### D4. Merging is code, not another model turn

A synthesizer model would add a turn, cost, and a place where a finding can
be dropped without anyone noticing. The merge is deterministic:

1. Collect findings from every reviewer that completed.
2. Treat two findings as one when they name the same file, lines within 3,
   and the same severity or one level apart. Keep the higher severity, list
   both reviewer keys, and keep both `issue` texts when they differ.
3. Sort by severity, then file and line.
4. Render one markdown report: findings table, then per reviewer `checked`
   and `notChecked`, then any reviewer that did not run (D5), then the check
   commands with exit codes.

That report is the stage output, so *Address Review* reads one list through
`{{previousOutput}}` with no prompt change. The raw per-reviewer reports go
on the node (`output` keeps the merged report; a new
`pipeline_nodes.panel` jsonb column holds the parts) for the UI and for
audits.

### D5. Failures stay visible

- A required reviewer that errors, times out, or fails the output contract
  twice fails the stage, the same way a single reviewer failing does today.
- An optional reviewer that fails does not fail the stage. The merged
  report opens with `Security review did not run: <reason>`, and the
  Summary & Handoff stage carries the line into *Known limitations*. A
  missing review must never read as a clean one (DESIGN.md, "Report failure
  and uncertainty accurately").
- A reviewer that reports zero findings and an empty `checked` list is
  treated as a failure to review, not as a pass.

### D6. Models

Each reviewer resolves its model through `resolveStageModel` with its own
role and topic, so the operator can bind `security` and `verify` to
different models. That gives some of the "council of models" diversity
without a council. `noteReviewModel` runs per reviewer. The
`qa_same_model` notice fires once if any reviewer resolves to the builder's
model, and names that reviewer.

### D7. Slots, budget, and lanes

- Reviewers spawn concurrently through `spawnWaitingForSlot`. Under
  parallel lanes, a panel of 3 with `maxParallelItems: 3` asks for up to 9
  slots. When slots run out, the extra reviewers wait. They are never
  dropped.
- Budget: `node.maxTokens`, when set, is the panel's total. Each reviewer
  gets `cap / n` by default, and one that stops early does not lend its
  share to the others. Spending is charged to the node as today
  (`onTokens`), and the pipeline view shows it per reviewer.
- Each reviewer runs in the item's worktree with the same context the
  stage worker gets today. The read-only snapshot is taken once, before the
  first reviewer starts and after the last one ends.

### D8. Resume and restart

The checkpoint state gains `panel: { [key]: { status, report?, error? } }`,
saved as each reviewer finishes. A restart or resume re-runs only the
reviewers that had not finished. A new stage attempt (next item, a
`qa_fail` bounce) starts the whole panel again. Each reviewer gets its own
`resumeKey` (`…:${attemptId}:${key}`), so CLI conversations do not collide.

### D9. No "review until everyone approves" loop

The article's prompt loops with fresh reviewers until all approve, with no
cap. Octipus already has a bounded loop: Address Review fixes, QA judges,
and `qa_fail` sends the item back to Implementation (3 retries, then a
person decides). The panel feeds that loop and does not add one of its own.
A focused re-review (only the reviewers that raised critical or major
findings, at most once) is listed under Later. Step 0's numbers decide
whether it is worth it.

## Steps

### Step 0. Measure first (eval, no product change)

Build a seeded-defect suite, `eval/review-panel.yaml`, with fixtures under
`eval/fixtures/review-panel/`:

- About 20 small diffs on a fixture repo. Each has 1–3 planted defects
  tagged with a category (logic, edge case, security, maintainability) and
  a few clean diffs to measure false alarms.
- Run each diff through (a) today's single Code Review prompt and (b) the
  three-reviewer panel, both on the same `verify` model, with security on
  the same model too, so the only variable is the split.
- Record defects found per category, false positives, tokens and wall
  time.

Ship the panel as the preset default only if recall improves enough to
justify the token cost, which is expected to be about 2–2.5× the review
stage, not 3×, because each prompt and tool set is narrower. Otherwise it
ships opt-in and the numbers go in this plan. Also run (c), the panel with
`security` on a different model, to see whether model diversity adds
anything on top of role diversity.

### Step 1. Engine support

- `PipelineStepConfig.reviewPanel` plus validation (D2).
- `runStepNode`: a panel branch that builds per-reviewer inputs (D3),
  spawns them concurrently (D7), parses their output contracts with one
  correction turn each, and merges (D4).
- Migration: `pipeline_nodes.panel jsonb`.
- Checkpoint `panel` state and partial resume (D8).
- Failure rules (D5).
- Events: `reviewer_started` and `reviewer_finished` (key, model, tokens,
  finding count, error) on the existing `pipeline_event` stream.

Tests:
- The merge: duplicates across reviewers, a severity disagreement, empty
  reports, a malformed block then a corrected one.
- A required reviewer fails, so the stage fails.
- An optional reviewer fails, so the stage passes and the report and
  summary name the gap.
- A restart with one reviewer done re-runs only the other two.
- Under lanes, a slot limit of 1 makes the reviewers run one after another
  and they all finish.
- A reviewer that writes a file fails the read-only check.
- `qa_same_model` names the reviewer.

### Step 2. Preset and UI

- Full Development Cycle: Code Review gets the default panel from D3, as
  the default or opt-in depending on step 0. A recipe parameter
  `reviewPanel: single | panel` lets a run choose.
- Bug Fix keeps a single reviewer. Small fixes are where the article's
  sources found parallel agents did not help (arXiv 2610.10263), and that
  recipe has no Code Review stage today anyway.
- Pipeline view: the Code Review node shows one sub-row per reviewer with
  status, model, tokens and finding count, and the merged findings table
  with reviewer badges.
- Recipe editor: the panel is editable in both the visual and text views,
  as one stored definition (DESIGN.md, "Share mechanisms").

### Step 3. Chat-side reviews

For "review this PR / diff" in chat, the root can already spawn several
`review` children with one `parallelGroup`. Add to
`delegation-prompt.md`: for a non-trivial review, spawn 2–3 reviewers with
distinct focus lines and the "others cover" clause, run a reviewer with
commands only once, and merge into one list (the existing "synthesize one
unified reply" rule). No new tool. Add one case to
`eval/capability-orchestration.yaml` that checks the focus lines are
distinct.

## Costs

- Tokens: one review turn becomes n. Step 0 sets the real figure. The
  narrower prompts, tool sets, and running the test suite once are why it
  should be under n×.
- Wall time: about the slowest reviewer rather than the sum, when slots are
  free.
- Slots: n per item under parallel lanes (D7).

## Later

- Focused re-review after Address Review: only reviewers with critical or
  major findings, at most one round (D9).
- A `performance` reviewer, on by recipe parameter, for changes that touch
  hot paths or queries.
- Reviewer-level `scorers` (deterministic checks on a reviewer's report),
  reusing the `spawn_child` scorers.
- Per-file routing: give `security` only the files that handle input,
  auth or secrets, to cut its tokens.

## Open questions

- Is the line window of 3 in D4 right, or should duplicates match on the
  enclosing symbol (the repo registry's `find_symbol`)?
- Should `security` be required when the diff touches auth, crypto or
  input handling? That needs a cheap path classifier, possibly a decision
  model call.
- Does the `review` role prompt need a lighter variant for panel members,
  so its general checklist does not undo the focus line?
