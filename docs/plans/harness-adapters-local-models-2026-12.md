# Harness adapters for local models (2026-12)

Date: 2026-12-01

**Status:** planned. Phase 0 is a measurement that needs no product code and
can run on the Node.js line now. Phases 1 to 3 are queued after the backend
port to Rust ([roadmap](../../ROADMAP.md#big-break-the-backend-moves-to-rust)),
and Phases 2 and 3 only start if Phase 0 passes its gate. Nothing here is
started.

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
- File paths point to the Node.js code as of 0.7.x; they move with the port.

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
- The drift detector (`src/core/agent-worker/drift-detector.ts`) fights the
  same wasted, repeated tool calls from the harness side.
- Octipus is itself a harness, with its own prompts, tools, `spawn_child` and
  pipelines. A model adapted to Octipus would be the one place the project can
  improve local-model quality beyond prompts.

**What exists already:**
- Providers that can serve a base model plus adapter (Ollama `ADAPTER` in a
  Modelfile, llama-server `--lora`, vLLM LoRA modules through the custom
  OpenAI-compatible provider).
- Provider conformance (`src/models/testing/run.ts`) and the YAML eval suites
  (`eval/*.yaml`, `npm run eval`), [EVALUATIONS.md](../EVALUATIONS.md).
- Verification evidence and `agent.evidenceHooks`: project test, build and
  lint commands recorded as `pre_verify` evidence. These are a verifier, which
  is what an RL reward needs.
- The trajectory recorder (`src/core/trajectories/`) and
  `scripts/trajectories/export.ts`.

**Gaps:**
- A trajectory step keeps the tool name, outcome, tokens and a small `data`
  field (lines stay near 10 KB). The exporter writes the user message and the
  final answer only. That is not training data for a multi-turn agent.
- No task set where Octipus runs a coding task end to end and a command
  decides pass or fail, repeatably, from a clean start.
- Octipus cannot run as a harness in the Harbor / OpenEnv setup the article
  used.

## Phase 0: measure fit with released adapters (now, no product code)

Question: does a released adapter, trained on other harnesses, help inside
Octipus? The pi adapter carried most of its gain to OpenCode and Hermes, so
this is cheap to test and could be a free win for local users.

1. **Serve two models** on one machine (Qwen3.8-27B at 4-bit needs roughly
   16–20 GB of VRAM):
   - `qwen3.8-27b-base`: the base model.
   - `qwen3.8-27b-super`: the same base with the super-adapter. Try the
     OpenCode-adapted GGUF as a third model if loading the super-adapter in
     Ollama fails.
   Register both as models and confirm each with
   `POST /api/models/:name/check-capabilities`.
2. **Conformance.** `npx tsx src/models/testing/run.ts --model=<name>` for
   both. Record tool-calling and tool-result-handling.
3. **Eval suites in integration mode** for both, temperature fixed, same seed
   where the provider allows: `capability-tools`, `capability-orchestration`,
   `small-mode`, `routing`.
4. **Real tasks.** 20 coding tasks on fixture repositories, each with a test
   command declared in `agent.evidenceHooks`. Draw them from closed Octipus
   bugs that have a regression test, and from the public
   `harness-hub/harness-adapters` environments (excluding anything in a
   benchmark). Run each 3 times per model through `POST /api/chat` with
   `oneShot: true`.
5. **Measure** for each model: tasks passed (evidence, not the model's
   claim), tool calls per task, tokens per task, malformed tool calls, drift
   detector trips, wall time.
6. **Report** in `docs/reports/harness-adapters-phase0-<date>.md`, with the
   raw run list.

Where existing tooling falls short (for example, no eval assertion for a
command's exit code), note it in the report and do it by hand. Do not build it
on the Node.js line.

**Gate.** Go on to Phase 2 only if at least one holds:
- The adapted model passes clearly more tasks (at least +10 points, or more
  newly solved than lost by a margin a sign test accepts), or
- It passes as many tasks with at least 30% fewer tool calls.

Whatever the result, Phase 1 proceeds, because better traces help the
learning loop and debugging regardless.

**Ship if positive.** If the super-adapter helps, add it to
[SMALL-MODELS.md](../SMALL-MODELS.md) as a recommended local setup with the
measured numbers, the hardware it needs, and the caveat that it was not
trained on Octipus.

## Phase 1: full-trace trajectories (Rust backend)

Make real Octipus runs usable as training and evaluation data.

- **Opt-in full-trace mode**, per workspace, off by default
  (`trajectories.fullTrace`). Each step keeps the model request as sent
  (system prompt reference, messages, tool schema version), the tool call
  arguments, the tool result truncated to the length the model actually saw,
  and the model's reply.
- **Verifier outcome on the record.** Join the verification evidence for the
  run, so a trajectory says whether the work passed its project commands, not
  only whether the model said it did.
- **Model and adapter on every step.** Record base model, adapter id and
  adapter weight, so results can be split per adapter.
- **Privacy.** Vault secrets never enter a trace. The PII filter runs at write
  and again at export. Full traces stay on the machine; an export is a
  deliberate action by an admin.
- **Export formats.** Keep the current chat JSONL. Add a multi-turn format with
  tool calls and results that TRL accepts for SFT, and a rollout format for
  GRPO.
- **Size.** Full traces are large. Daily gzip as today, a retention setting,
  and a per-workspace size cap that stops recording with a visible notice
  rather than dropping steps silently.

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
  0.1. A run that trips a DENY permission or the drift detector scores zero.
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
