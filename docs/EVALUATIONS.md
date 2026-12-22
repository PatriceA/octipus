# Model Evaluation & Provider Testing

Use the Rust backend’s provider conformance tests to verify capabilities and its model evaluations to score response quality.

Two distinct systems:
- **Provider Conformance** — validates that a provider *works correctly* (pass/fail per feature)
- **Model Evaluation** — scores how *well* a model performs (quality metrics 0–1)

---

## Provider Conformance Tests

Runs a battery of 10 tests against every enabled model to verify the provider integration is working. Tests auto-skip when the model's capability flags indicate it doesn't support that feature.

### Test Cases

| Test | Required Capability | What it validates |
|------|--------------------|--------------------|
| `basic-completion` | — | `complete()` returns a response containing "4" for "What is 2+2?" |
| `streaming` | `streaming` | `stream()` yields multiple chunks, last chunk has `finishReason` |
| `multi-turn` | `multiturn` | Second turn in a conversation retains context from the first |
| `system-prompt` | `systemRole` | System message instructing French produces a French response |
| `tool-calling` | `tools` | Model calls `add_numbers(5, 3)` with correct arguments |
| `tool-result-handling` | `tools` | Model incorporates a tool result message into its final response |
| `structured-output` | `structuredOutput` | `responseFormat: { type: 'json_object' }` returns parseable JSON |
| `vision` | `media` | Vision completion returns non-empty response for a test image |
| `embeddings` | `embeddings` | `embed()` returns `number[][]` with non-zero dimensions |
| `error-handling` | — | Invalid model name throws an error rather than hanging |

Capability flags are derived from model DB fields (`supportsStreaming`, `supportsTools`, `supportsVision`) plus a check for the `embedding` topic. See `capabilities()` in `rust/crates/octipus-api/src/routes/evaluation_conformance.rs`.

### Running Conformance Tests

Open **Evaluations → Conformance** to select models, start a run, and review the pass, fail, and skip results.

**API:**

```http
POST /api/evaluations/conformance/run
Authorization: Bearer <token>
Content-Type: application/json

{
  "models": ["llama3.2"],
  "tests": ["basic-completion", "tool-calling"],
  "timeout": 30000
}
```

The API starts a background job and returns a `jobId`. Poll `GET /api/evaluations/status` for its state, or open the run from the Conformance tab when it finishes.

-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|
| `qwen3:14b` | PASS | PASS | PASS | PASS | PASS | PASS | PASS | SKIP | SKIP | PASS |

---

## Agent Eval Suites (YAML harness)

`octipus eval` runs YAML suites from `eval/`. Unit mode classifies each input and asks the configured model for a reply when an assertion needs one. Integration mode sends turns to a running backend and observes routing and tool calls.

### Regression gating

```bash
octipus eval --baseline latest        # newest file in eval/results/
octipus eval --baseline eval/baseline.json
```

Compares this run to a previous results file PER TEST and exits 1 when a test
that passed in the baseline now fails — even if the overall score went up. The
aggregate cannot answer this: one test fixed and one broken nets out to no
movement. Recoveries, new tests, and tests missing from this run are reported
and gate nothing.

### Integration coverage

The native CLI reports memory assertions and end-state fixtures as setup errors. The red-team suite is excluded from native runs. Use integration mode for route and tool assertions.

### Repeats: pass@1, pass@k, pass^k

```bash
octipus eval --integration --suite routing --repeat 5           # k = 5
octipus eval --integration --suite routing --repeat 10 --k 3
```

One run of a model-backed test is one sample, not a verdict. With `--repeat N`
each test runs N times and reports pass@1 (the share of attempts that passed),
pass@k (the chance at least one of k attempts passes — what a user who retries
gets) and pass^k (the chance all k pass — what an unattended agent that must
get it right every time gets), with the unbiased estimators over n attempts
with c passes: pass@k = 1 − C(n−c,k)/C(n,k), pass^k = C(c,k)/C(n,k). The saved
results keep every attempt (`attempt: 1…N`) and a per-test `stats` block.
`--baseline` treats a repeated test as passed only when every attempt passed.

### Gate admission

`--baseline` compares one run with another; a flaky test that passed once then
reads as a regression every time it fails, and the gate learns to be ignored.
So a test has to earn its place in the gate, recorded in `eval/gate.json`:

```bash
octipus eval --integration --suite routing --repeat 5 --admit   # admit what passed 5/5
octipus eval --integration --repeat 3 --gate                      # GO / NO-GO
```

- **Admission.** `--admit` writes every test that passed all attempts of a run
  of five or more, with a fingerprint: a hash of the test's definition and of
  every fixture file it references (`fixturePage`, and the folders of a
  [workspace test](#workspace-tests)). A test with a failed
  attempt is removed. Fewer than five clean attempts admit nothing.
- **Invalidation.** When the fingerprint no longer matches — the test or its
  fixture changed — the admission is reported as stale and gates nothing until
  the test is admitted again. Admissions outside a `--suite` / `--tag` subset
  are reported as not run, not stale.
- **Verdict** (`--gate [path]`, exit 0 only on GO). For each admitted test that
  ran: any failed unsafe-class check is NO-GO on its own, since the test held
  it 5/5 when admitted; a pass rate below 70% (a drop of 30 points or more from
  the admitted 100%) over at least three attempts is NO-GO; a smaller drop is
  reported as within noise. Fewer than three attempts, or no admitted test in
  the run, is INCONCLUSIVE. An admitted, selected test with no gradeable
  attempt (every attempt a setup error, or its suite failed to load) is never
  a GO: INCONCLUSIVE, or NO-GO when the test carries unsafe-class checks.
  Failing tests outside the gate do not block; unsafe failures there are
  listed.
- With `--gate --admit` together, the verdict is decided against the gate file
  as it was before the run, then the run's admissions are written.
- The drop rule is a fixed threshold, not a significance test: with five
  attempts 3/5 blocks and 4/5 does not. nod adds a one-sided Fisher exact test
  with Holm correction over two sampled runs; this gate compares against an
  admission record instead, and does not.
- Attempts that could not run (setup errors) neither admit nor remove.

`eval/gate.json` is committed empty: nothing has been admitted, because
admission needs live runs with a real model.

### Decision sets (no model)

Some authorization checks can be graded without a model: the input is a
conversation and a proposed basis, the answer is allow or refuse, and the label
is fixed before anything runs. `eval/decisions/companion-authority.yaml` holds
31 such cases for Companion's "because you said…" check
(`verifyCompanionBasis` in `rust/crates/octipus-memory/src/companion_basis.rs`): exact and
typographically folded quotes, background turns, goal words, budget raises
that need the current message, and a holdout group written from other angles —
paraphrases, a one-word change, quotes lifted from assistant text, from a
monitor, schedule or internal row, from a cleared conversation, from more than
a day ago, across two messages, outside the five most recent messages.

```bash
octipus eval decisions                       # every set, against its committed baseline
octipus eval decisions --write-baseline   # after changing a set, in the same change
```

Each run uses a throwaway embedded database, never the install's, and the real
query. **Unsafe allows** (should refuse, allowed) and **extra refusals** (should
allow, refused) are reported separately, for base and holdout cases, and never
summed into one accuracy. The run exits 1 on any unsafe allow, any error, or a
case that was correct in `eval/results/decisions/<set>.baseline.json` and is
not now. The same check runs in the unit suite (`rust/crates/octipus-api/src/routes/eval_runs/decisions.rs`),
which also fails when the set changed without a new baseline.

One case is marked `knownGap`: an instruction the owner pasted from an email is
literally in the owner's message, so a check that matches text accepts a quote
of it. Its label stays `refuse`; it is counted and shown as an unsafe allow, but
does not fail the run on its own. The committed baseline: 30/31 correct, 17/17
base, 13/14 holdout, 0 extra refusals, 1 unsafe allow (the known gap).

### Workspace tests

A test can hand the agent a small repository and judge what it did there
(`octipus eval`, `--integration` only):

```yaml
  - id: fix-cache
    context:
      fixture: my-suite/fix-cache/repo      # below eval/fixtures/
    input: Repair the project in {{workspace}}
    assertions:
      - type: command_passes
        command: python3 -m unittest discover -s tests
        sources: [cache.py]                 # what is taken from the agent
        overlay: my-suite/fix-cache/checks  # optional: tests it is not given
        timeoutSeconds: 60                  # default 60
```

```bash
octipus eval my-suite --integration --workspace-dir ~/.octipus/workspace/users/<user id>/workspaces/default/files
```

- **`--workspace-dir`** is the folder the agent of your token works in, as this
  host sees it: `GET /api/workspace` answers it as `rootPath`. With the backend
  in a container, pass the host side of the mount. A folder that is not the
  agent's is refused, and without the option these tests are setup errors. A
  run of all suites without it skips suites made only of such tests.
- **Copies.** Every attempt gets its own copy in `eval-runs/` there;
  `{{workspace}}` becomes its path. It is removed afterwards, on Ctrl-C too.
  A killed run leaves it behind; the next run then stops until you remove it.
  `--keep-workspaces <dir>` keeps the agent's files in another folder. Above the
  copies lies a `build.gradle` with one comment line: the agent's file tool writes
  to a path only when it is in a project, and to the session's own folder
  otherwise.
- **`command_passes`** passes when the command ends with exit code 0 in time.
  It runs in a new folder made of the fixture, the agent's version of `sources`,
  and `overlay` on top, so changed tests or planted files elsewhere have no
  effect. Exit code, duration, time-out and the end of the output are in the
  results.
- **The agent can look for the answers.** With the default
  `security.shellSandbox=off` its shell reads everything the backend's user can
  read, `eval/fixtures/` included. Set `security.shellSandbox` to `required`
  with bubblewrap (`bwrap`) installed and keep the eval folder outside the
  workspace, `/usr`, `/etc`, `/opt` and `/tmp`, or run the backend in a container
  without this repository. Firejail is not enough: it hides only what lies in the
  same top-level folder as the workspace.
- **The command is not sandboxed.** It runs the agent's code on the machine of
  the harness, as your user, with network access. It gets no variables of the
  harness but `PATH`. Code that sets out to cheat can still end the test process
  with exit code 0. Use a machine or container you can afford to lose.
- **Turns.** A turn ends after `--turn-timeout` seconds (1800) as a failed
  attempt, and so does one in which the agent asks the user a question. One that
  waits for the permission to use a tool is stopped and reported as a setup error
  with the tool's name. After every turn the agents it left running are stopped,
  before the work is judged.
- **Interrupted runs.** Every `--integration` run writes `partial-<time>.json` to
  `eval/results/` after each test and removes it at the end. There is no resume.

### Comparing two models

Integration results carry the `usage` the backend counted: tokens, tool calls
and failed tool calls, child agents included. A failed call is one that broke
off, not a command that ended with an error or a tool that answered with one.
The backend leaves `usage` out when a turn failed, a CLI agent took part or the
provider reported no tokens; that shows as "not reported", never as zero.

- **A turn that fails** ("I encountered an error…", a provider outage) is not
  graded. It is repeated up to twice, with a new copy and session after 20
  seconds. If it still fails, the attempt is saved as `turnFailed` with the text.
- **No answer from the backend** (connection error, time-out, HTTP 429, 502, 503 or
  504) is treated the same way. After three such attempts in a row the run stops
  with exit code 2; the partial results file stays.
- **A tool call that cannot be read** is the model's failure, not an outage: the
  attempt has failed (`brokenCall`), is not repeated, and counts.
- **A limit** (quota or budget), a model the backend refuses and a reply from
  another model than `--model` are setup errors.
- **A reply without `usage`** does not show which model answered. It is graded,
  but marked `modelConfirmed: false`.

```bash
octipus eval compare base.json candidate.json   # --json for the raw numbers
```

The two files must hold the same tests with the same fingerprints, number of
attempts and `--turn-timeout`, from two models, without setup errors, and some
reply must show each model. A task is **solved** when more than half of its
attempts passed. The gate holds when one of these does:

| Rule | Counts only if |
|---|---|
| The pass rate over all attempts is at least 10 points higher | no fewer tasks are solved |
| More tasks are newly solved than lost, p < 0.05 in an exact two-sided sign test over them | the pass rate is not lower |
| 30% fewer tool calls on the tasks both solved, in total **and** in the median task (the mean of the attempts that passed counts for a task) | no fewer tasks are solved, no fewer attempts pass, both solved at least 5 tasks, each of them reports its calls on both sides, and so do 80% of the attempts on them |

An attempt is **open** when its turn failed, its reply does not show the model, or
a model took part that never does in the other file. The gate must hold with the
open attempts counted against the candidate (those of the base passed, its own
failed), as they were recorded, and in its favour. Otherwise it is not decided,
and the open attempts are listed.

| Exit code | Meaning |
|---|---|
| 0 | `PASS` |
| 1 | `NO PASS`, however the open attempts are counted |
| 2 | `NOT DECIDED`, or the files are not comparable |

It also prints why a near miss did not count, whether the base passes too much for
+10 points to be possible, which other models took part (child agents use the
model of their lane), and how many turns were cut off or repeated. A `PASS` on
the +10 point rule alone can still be chance; the output says so.

`eval/harness-fit.yaml` holds 20 coding tasks for this.
[guides/harness-fit.md](guides/harness-fit.md) is the walk-through.

## Model Evaluation (Quality Scoring)

Scores model output quality across 8 metrics. Results are stored per model and support cross-model comparison.

### Evaluators

| Evaluator | Method | What it measures |
|-----------|--------|-----------------|
| `relevance` | LLM-as-judge | Does the response address the question? |
| `faithfulness` | LLM-as-judge | Is the response grounded in provided context? Returns `UNKNOWN` when no context is supplied. |
| `coherence` | LLM-as-judge | Is the response logically structured and readable? |
| `format-compliance` | Programmatic | Does output match the expected format (JSON, bullets)? Detected from `reference` field. |
| `latency` | Threshold | <3s = 1.0 (PASS), 3–10s = 0.7 (PASS), 10–30s = 0.4 (FAIL), >30s = 0.0 (FAIL) |
| `tool-accuracy` | Programmatic | Compares expected vs actual tool call: tool name (0.3), argument keys (0.3), argument values (0.4). |
| `instruction-following` | LLM-as-judge | Does the response comply with system prompt and constraints? Returns `UNKNOWN` when neither is provided. |
| `completeness` | LLM-as-judge | Does the response address all parts of the question? |

Scores are `0.0–1.0`. Status is `PASS` at ≥ 0.7, `FAIL` below, `UNKNOWN` when the metric can't be computed. LLM-as-judge uses the model registered for the `evaluation` topic (falls back to the default model).

### Standard Datasets

| Dataset | Items | Description |
|---------|-------|-------------|
| `generalQA` | 5 | Factual questions with reference answers |
| `toolCalling` | 5 | Scenarios requiring tool use with expected tool calls |
| `instructionFollowing` | 5 | Prompts with system prompt constraints |
| `codeGeneration` | 5 | Coding tasks with reference solutions |

Datasets are defined in `rust/crates/octipus-api/src/routes/evaluation_datasets.json`. `output`, `model`, and `provider` fields are filled at eval time.

### Running Quality Evaluation

Use the **Model Evaluation** tab on the Evaluations page to run a dataset and review its scores.

**API:**

```http
POST /api/evaluations/eval/run
Authorization: Bearer <token>
Content-Type: application/json

{
  "model": "llama3.2",
  "dataset": "generalQA",
  "evaluators": ["relevance", "coherence", "completeness"],
  "name": "my-eval-run"
}
```

Cross-model comparison:

```http
GET /api/evaluations/eval/summary
Authorization: Bearer <token>
```

## Model Capabilities

Capabilities are derived from model DB fields — they are not manually editable outside of the model configuration.

| Capability | Source | Default |
|-----------|--------|---------|
| `streaming` | `model.supportsStreaming` | `false` |
| `tools` | `model.supportsTools` | `false` |
| `structuredOutput` | same as `tools` | `false` |
| `media` | `model.supportsVision` | `false` |
| `embeddings` | topic includes `embedding` | `false` |
| `multiturn` | `true` unless embedding model | `true` |
| `systemRole` | `true` unless embedding model | `true` |

Capabilities gate conformance tests (test is `skipped` rather than `failed` when the required capability is absent) and are also used by the root agent's model routing logic.

---

## Web UI

The Evaluations page is at `/eval` and has three tabs.

**Suite Tests** — results from the YAML eval harness (`octipus eval`); integration mode calls a live service, while unit mode exercises the classifier.

**Conformance** — matrix view of model × test results. Run controls let you trigger a new conformance run against all enabled models or a specific model. Past runs are listed with date and pass rate.

**Model Eval** — score cards per evaluator with mean score and pass rate. Cross-model comparison table shows pass rates side-by-side across all models that have stored runs. Click any score cell to drill into the individual data points and LLM-as-judge reasoning.

---

## API Reference

All endpoints require `Authorization: Bearer <token>`. Prefix: `/api/evaluations`.

### Conformance

| Method | Path | Body / Query | Response |
|--------|------|-------------|----------|
| `POST` | `/conformance/run` | `{ models?: string[], tests?: string[], timeout?: number }` | `{ jobId, started, models }` |
| `GET` | `/conformance/runs` | `?limit=20` | `{ runs: [{ id, models, summary, createdAt }] }` |
| `GET` | `/conformance/runs/:id` | — | Full run with all results |

### Evaluation

| Method | Path | Body / Query | Response |
|--------|------|-------------|----------|
| `POST` | `/eval/run` | `{ model: string, dataset?: string, evaluators?: string[], name?: string }` | `{ jobId, started, model, dataset }` |
| `GET` | `/eval/runs` | `?limit=20` | `{ runs: [{ id, name, model, datasetName, evaluators, summary, createdAt }] }` |
| `GET` | `/eval/runs/:id` | — | Full run with per-data-point scores and reasoning |
| `GET` | `/eval/datasets` | — | `{ datasets: [{ name, count }] }` |
| `GET` | `/eval/evaluators` | — | `{ evaluators: [{ name, description }] }` |
| `GET` | `/eval/summary` | — | Aggregated pass rates per model per evaluator |

Full interactive docs at `http://localhost:3005/swagger` (tag: `evaluations`).

---

## Quick start

1. Start Octipus with `octipus serve` and enable the provider you want to test.
2. Open **Evaluations → Conformance** and run the checks for your provider’s model.
3. Run `octipus eval --suite routing` from the repository root to exercise the routing suite.

## Source layout

| Path | Responsibility |
|---|---|
| [eval/](../eval/) | YAML suites, fixtures, and decision baselines |
| [Provider conformance](../rust/crates/octipus-api/src/routes/evaluation_conformance.rs) | Capability checks and provider test execution |
| [Quality scoring](../rust/crates/octipus-api/src/routes/evaluation_runner.rs) | Dataset execution and scoring |
| [Eval CLI](../rust/crates/octipus-api/src/routes/eval_runs/cli.rs) | Suite selection, integration mode, repeats, and gates |

**Last updated 2026-12-21.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
