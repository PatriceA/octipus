# Harness adapters for local models (2026-12)

Date: 2026-12-01, checked against the Rust backend on 2026-12-22 (`56f5425`)

**Status:** in progress. The Rust port is on `main`, so Phase 1 and the tooling
for Phase 0 can be built now. The Phase 0 measurement itself needs a GPU host
and has not run. Phases 2 and 3 stay blocked until it has run and passed its
gate.

**References:**
- Primary source: Hugging Face, "Introducing harness adapters: adapt your
  favorite model to your harness to improve performance and cost"
  (<https://huggingface.co/blog/harness-adapters-at-scale>, 2026-11-20).
- Secondary: Gao Dalie, "Forget Agent Harnesses: Adapter Harness 10x Better"
  (video <https://www.youtube.com/watch?v=4HxZQwxABYo> and post
  <https://gaodalie.substack.com/p/forget-agent-harnesses-adapter-harness>).
- Released artifacts: <https://huggingface.co/collections/harness-hub/qwen38-27b-harness-adapters>
  (super-adapter, OpenCode GGUF), RL environments
  `harness-hub/harness-adapters`, `huggingface/Repo2RLEnv`,
  `huggingface/safeagents`.
- File paths point to the Rust backend at `56f5425`.

The figures below are the article's own. Octipus has not reproduced them.

## What the research says

One model scores differently in different harnesses (system prompt, tool set,
execution loop). A general model does not know a harness's conventions: how a
command is called, how long output is cut, how an error looks. It repeats
checks, misuses tools and loses its way. The fix in the article is to adapt the
model to the harness rather than the harness to the model.

- **Method.** Qwen3.8-27B, frozen. One rank-32 `all-linear` LoRA per harness
  (pi 1.5.2, OpenCode 2.2.7, Hermes Agent v0.22.6), trained with GRPO (TRL
  `AsyncGRPOTrainer`, learning rate 2e-5, thinking off). The harness runs
  unmodified in Docker; a proxy between the harness and vLLM records the
  traces.
- **Reward.** The task verifier's pass or fail, plus a 0.1 bonus for fewer
  tool calls.
- **Tasks.** About 59,000 candidate tasks filtered to 858 that validate. The
  base model ran each one 4 times; only the 171 it solved *sometimes* were
  kept, because tasks it always or never solves teach nothing. Final mix:
  750 RL environments plus 300 Termgrade tasks.
- **Guard.** `safeagents` checked 1.3M tool calls during training and blocked
  647 attempts to cheat (editing tests, reading answers).
- **Cost.** 2× B200 per adapter (one for vLLM, one for training).
- **Results, specialist adapter in its own harness:**

  | Benchmark | pi | Hermes | OpenCode |
  |---|---|---|---|
  | SWE-bench Pro, hardest 51 | 39.2 → 64.7% | 29.4 → 43.1% | 35.3 → 51.0% |
  | Terminal-Bench 2.1 (89) | +16.3 pts | +14.1 pts | +6.0 pts |

  Tool calls fell 53–72% and tokens per task about half on tasks both solved.
- **Super-adapter.** The three LoRAs concatenated at weight ½ (rank 96):
  mean over six harness/benchmark pairs 39.5% → 49.0% with thinking off, and
  55.5% → 63.5% with thinking on, although it was never trained with
  thinking. The weight was picked on Terminal-Bench, so those numbers lean
  optimistic.
- **Transfer.** The pi adapter alone, run under OpenCode and Hermes, kept most
  of each specialist's gain and cut tool calls about 45%. Tested in one
  direction only.
- **Limits.** One base model. Specific harness versions. No gain outside
  coding (AutomationBench within noise). Short reasoning-like text leaks before
  tool calls in non-thinking mode.

## Why it matters for Octipus

**Where it does not apply.** Hosted closed models (Anthropic, OpenAI, Gemini
and others) and the CLI agents (Claude Code, Codex, Antigravity, Vibe) cannot
take a LoRA. Most Octipus use runs there. Nothing in this plan changes them.

**Where it fits.** The self-hosted path with open-weight models through
Ollama, llama-server, vLLM or LiteLLM:
- [SMALL-MODELS.md](../SMALL-MODELS.md) already names unreliable tool calls,
  not prompt length, as the main problem on small models. That is exactly what
  the adapters fixed.
- The Node backend fought the same wasted, repeated tool calls from the harness
  side with a drift detector. It was not ported; the Rust loop only has the
  failure streak (`rust/crates/octipus-agent/src/guards.rs`).
- Octipus is itself a harness, with its own prompts, tools, `spawn_child` and
  pipelines. A model adapted to Octipus would be the one place the project can
  improve local-model quality beyond prompts.

**What exists already:**
- Providers that can serve a base model plus adapter (Ollama `ADAPTER` in a
  Modelfile, llama-server `--lora`, vLLM LoRA modules through the custom
  OpenAI-compatible provider).
- Provider conformance (`POST /api/evaluations/conformance/run`) and the YAML
  eval suites (`eval/*.yaml`, `octipus eval`),
  [EVALUATIONS.md](../EVALUATIONS.md).
- Verification evidence and `agent.evidenceHooks`: project test, build and
  lint commands recorded as `pre_verify` evidence. Hooks run in pipelines only,
  not in a plain chat turn.
- The trajectory recorder (`rust/crates/octipus-agent/src/trajectories/`): one
  JSONL line and one `trajectory_runs` row per root turn.

**Gaps found in the Rust backend (2026-12-22):**

| Gap | Effect | Closed by |
|---|---|---|
| `POST /api/chat` ignores `model`, and `octipus eval --integration --model` sends it there | A base/adapter comparison would run the default model twice and report no difference | Work item A |
| `/model` stores a session override that no root turn reads | The switch is confirmed but has no effect | Work item A |
| `POST /api/chat` accepts `toolsUsed` and `routedRoles` but never returns them | `uses_tool` and `routes_to_role` cannot be graded in integration mode | Work item A |
| The reply carries no token or tool-call counts | The efficiency half of the gate cannot be measured | Work item A |
| No assertion runs a command, and no task set starts from a clean repository | Passing is the model's claim, not evidence | Work item B |
| Nothing compares two runs pair by pair | The gate below has to be worked out by hand | Work item B |
| The recorder writes `steps: []`, `modelsUsed: []` and `totalTokens: 0` | Trajectories say nothing about how a turn ran | Work item C |
| `scripts/trajectories/export.ts` went with the Node backend | Recorded runs cannot be exported at all | Work item D |
| Octipus cannot run as a harness in the Harbor / OpenEnv setup | No RL training | Phase 2 |

## Phase 0: measure fit with released adapters

Question: does a released adapter, trained on other harnesses, help inside
Octipus? The pi adapter carried most of its gain to OpenCode and Hermes, so
this is cheap to test and could be a free win for local users.

How to run it: [harness-adapters-phase0-run-2026-12.md](harness-adapters-phase0-run-2026-12.md).

1. **Serve two models** on one machine (Qwen3.8-27B at 4-bit with the adapter
   and 64K tokens of context needs about 21 GB of VRAM):
   - `qwen3.8-27b-base`: the base model.
   - `qwen3.8-27b-super`: the same base with the super-adapter. Try the
     OpenCode-adapted GGUF as a third model if loading the super-adapter in
     Ollama fails.
   Register both as models and confirm each with
   `POST /api/models/:name/check-capabilities`.
2. **Conformance.** `POST /api/evaluations/conformance/run` with both models.
   Record tool-calling and tool-result-handling.
3. **Eval suites in integration mode** for both
   (`octipus eval --integration --model <name>`), temperature fixed:
   `capability-tools`, `capability-orchestration`, `small-mode`, `routing`.
4. **Real tasks.** The `harness-fit` suite: 20 coding tasks on small fixture
   repositories, each decided by a test command, 3 attempts per model.
5. **Measure** for each model: tasks passed (evidence, not the model's
   claim), tool calls per task, tokens per task, failed tool calls, wall time.
6. **Compare** the two result files with `octipus eval compare`, and report in
   `docs/reports/harness-adapters-phase0-<date>.md` with the raw run list.

Tooling this needs:

- **Work item A: an honest `/api/chat`.** `model` picks the root model of that
  turn and an unknown or unavailable one is an error, never a silent fallback.
  `/model` takes effect. `toolsUsed` and `routedRoles` are answered as Node
  answered them, and `usage: true` adds token and tool-call counts for the
  turn, child agents included.
- **Work item B: evidence in the eval harness.** A test can name a fixture
  repository; each attempt gets a clean copy. The `command_passes` assertion
  restores the protected files (the tests) before it runs the command, so
  editing the tests cannot pass a task. `octipus eval compare` pairs two result
  files and prints the gate.

**Gate.** Go on to Phase 2 only if at least one holds:
- The adapted model passes clearly more tasks (at least +10 points, or more
  newly solved than lost by a margin a sign test accepts), or
- It passes as many tasks with at least 30% fewer tool calls.

Twenty tasks can show a large effect only. A sign test needs about six newly
solved tasks with none lost to reach p < 0.05, so a pass on the +10 point rule
alone is a reason to run more tasks before paying for training.

Whatever the result, Phase 1 proceeds, because better traces help the
learning loop and debugging regardless.

**Ship if positive.** If the super-adapter helps, add it to
[SMALL-MODELS.md](../SMALL-MODELS.md) as a recommended local setup with the
measured numbers, the hardware it needs, and the caveat that it was not
trained on Octipus.

## Phase 1: full-trace trajectories (Rust backend)

Make real Octipus runs usable as training and evaluation data.

**Work item C: recording.**

- **The compact record tells the truth.** Every root turn's line gets its
  steps (model calls and tool calls with duration, tokens and outcome),
  `modelsUsed`, `totalTokens` and the verification evidence recorded during the
  turn. No message content is added, so this stays on by default like today.
- **Full traces need two yeses.** An admin allows them for the install
  (`trajectories.fullTrace`, default off) and the workspace's owner turns them
  on for that workspace. One admin switch must not start recording other
  people's chats.
- **What a trace holds.** One JSONL file per agent run (root turns and swarm
  children) under `<workspace root>/trajectories/traces/<UTC day>/`: the system
  prompt and tool schemas once per version, each request as the messages added
  since the previous one, each reply with its tool call arguments, and the
  outcome. A compaction writes the whole message list again, so the export can
  rebuild exactly what the model saw.
- **Model and adapter.** The header names the model and, from the model's
  `metadata.adapter`, the adapter id and weight.
- **Privacy.** Vault values are masked and the PII filter runs before anything
  is written. If the vault values cannot be read, no trace is written. Sessions
  whose content must stay in their own rows are never traced.
- **Size.** Gzip after the day ends, `trajectories.traceRetentionDays`
  (default 30) and `trajectories.traceMaxMbPerWorkspace` (default 512). At the
  cap, tracing stops with a notification; steps are never dropped silently.
- **Not covered:** pipeline stage agents and the CLI agents, which run their
  own loop.

**Work item D: `octipus trajectories export`.** An operator command on the
host, never an API route. It runs the PII filter again and reports what it
scanned, exported, filtered and could not read.

- `chat`: the user message and the final answer, as the Node script wrote it.
- `tools`: multi-turn messages with `tool_calls`, tool results and the `tools`
  column, for TRL's SFT trainer. One example per stretch between compactions.
- `rollout`: prompt, completion and the verifier's result with the tool-call
  count, to build a reward from.

## Phase 2: Octipus as a training harness (Rust, only if the gate passed)

- **Headless image.** A Docker image that starts Octipus with a fixed
  configuration, takes one task, runs it one-shot, runs the task's verifier
  and exits with the result. The model endpoint is an OpenAI-compatible URL,
  so a recording proxy in front of vLLM works as in the article.
- **Harbor / OpenEnv adapter.** Register that image as a harness so the
  public task sets and `openenv validate` work unchanged.
- **Task set.** Octipus-shaped tasks, not only code: repair, build, extend,
  question answering over a repository, and multi-step work that needs
  `spawn_child` and a pipeline handover. Filter by base-model difficulty as the
  article did: keep only tasks solved sometimes.
- **Reward.** Evidence pass or fail plus a tool-efficiency bonus starting at
  0.1. A run that trips a DENY permission scores zero.
- **Anti-cheating.** The Octipus permission system and egress policy already
  block much of what `safeagents` blocks. Add read and write blocks on the
  task's verifier files and test the guard against the red-team suite before
  training.
- **Training.** TRL `AsyncGRPOTrainer`, rank 32 `all-linear`, learning rate
  2e-5 to start, thinking off, on 2× B200 or equivalent. Budget and hardware
  are an owner decision before this starts.
- **Evaluate** against Phase 0's set plus a held-out part of the new task set,
  and check that general chat, routing and non-coding tasks do not regress.

## Phase 3: distribution (Rust, after Phase 2)

- Publish the Octipus adapter (LoRA and a GGUF) with a model card stating base
  model, Octipus version, task mix, evaluation numbers and limits.
- An adapter is tied to a harness version. Re-run the Phase 0 set at each
  release that changes system prompts or tool schemas, and mark the adapter
  stale in the model list when it falls behind the base model.
- Setup offers the adapted model when the hardware check finds enough VRAM
  and the user picks a local model.
- Support for stacking adapters (for example, Octipus plus a user's own) is
  out of scope until there is a request for it.

## Risks

- **Transfer may not hold.** Octipus prompts and tools differ more from pi,
  OpenCode and Hermes than those differ from each other. Phase 0 exists to
  find out cheaply.
- **One base model.** The released work covers Qwen3.8-27B. Users on smaller
  models would need their own adapter.
- **Moving target.** Every change to system prompts or tool schemas can erode
  an adapter's gain. Phase 3's re-check is the counter.
- **Reward hacking.** RL finds the cheapest way to a pass. Guarding the
  verifier is a precondition for Phase 2, not a follow-up.
- **Privacy.** Full traces contain user work. Opt-in, local and redacted, as
  in Phase 1.

## Out of scope

- Fine-tuning hosted closed models.
- Changing the CLI agent integrations.
- Training on users' data by default. Any training set is built from fixture
  tasks or from traces an admin chose to export.
