# Running Octipus on one small local model

Octipus supports self-hosted deployments using local models through Ollama. This guide
covers the realistic setup for a small machine — a single chat model around or
below ~10B parameters — what works, what degrades, and how to configure it.

## The realistic minimum: 1 chat model + 1 embedding model

Text chat can use a single model. Retrieval needs an embedding-capable model;
image processing needs a vision-capable model or configured OCR path. Some chat
models also support vision, so separate model counts depend on capabilities:

| Role | Model class | Example (Ollama) | Required? |
|---|---|---|---|
| All text work (chat, routing, specialists, memory) | chat / instruct | `qwen2.5:7b`, `glm-4.x-flash`, `llama3.1:8b` | **Yes** |
| RAG + long-term memory | embedding | `nomic-embed-text` | Strongly recommended |
| Documents / images (OCR, vision) | vision | `llava`, a `-vl` model | Optional |

Without an embedding model, RAG and long-term memory recall degrade (the
knowledge-base readiness check returns 503). Without a vision model, document
OCR / image features are unavailable. These are *intended* fail-loud boundaries,
not bugs.

## Pick a model that can actually call tools

The real bottleneck on small models is **not** prompt length — it's reliable
tool-call JSON. A model that can't emit valid tool calls will fail at agent work
even though everything else is configured correctly.

- Tool-call reliability depends on the exact model, quantization, provider
  parser, prompt, and context size. Earlier QA runs found malformed JSON with
  some Qwen3/Ollama combinations; this is historical evidence, not a verdict
  on every release in that family. Treat the model names here as examples.
- Verify any model before relying on it:
  `POST /api/models/:name/check-capabilities` runs a tool-calling + JSON
  conformance probe and returns a `capable` / `incapable` verdict.

## Configuration

### 1. Bootstrap with a single model

Set the `BOOTSTRAP_*` env vars and Octipus seeds one model on first boot, bound
to **all text topics** (not just `general`) so routing to any specialist works:

```bash
BOOTSTRAP_PROVIDER=ollama
BOOTSTRAP_MODEL=qwen2.5:7b
BOOTSTRAP_BASE_URL=http://localhost:11434
```

### 2. Or adopt the single-model setup on an existing install

In the **Models** page, use the **"Use for all topics"** action on a model (the
layers icon), or call the API directly:

```bash
curl -X POST http://localhost:3005/api/topics/assign-all \
  -H "Authorization: Bearer $OCTIPUS_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"model":"<registered-model-name>"}'
```

This binds the model as primary for text topics and makes it the default.
Embedding, OCR, and vision bindings are not assigned by this action; configure
models with the required capabilities separately.

### 3. Add an embedding model

Register a second model (e.g. `nomic-embed-text`) and bind it to the
`embedding` topic via the Models page.

### Relevant settings

| Setting | Env var | Default | Purpose |
|---|---|---|---|
| `agent.promptTier` | `AGENT_PROMPT_TIER` | `auto` | `auto` derives the prompt tier from model size; pin to `lite` to force the small-model path. |
| `agent.liteModelMaxParams` | `AGENT_LITE_MAX_PARAMS` | `30e9` | Below this size `auto` picks the `lite` tier for the root agent. The size comes from the model's details or its name (`qwen3:8b`). Without one, cloud providers and well-known large families count as large, everything else as small. |
| `agent.smallModelMaxParams` | `AGENT_SMALL_MODEL_MAX_PARAMS` | `10e9` | The "small model" threshold: below it prompts and tool sets are trimmed everywhere. Named for the router mode it used to select, which no longer exists. |
| `agent.liteMaxIterations` | `AGENT_LITE_MAX_ITERATIONS` | `20` | Hard iteration cap for a lite-tier root agent. 8 cut a 26B model off mid-fix (read, test, edit, re-test needs ~10); plan-only turns do not count, up to 3. |
| `agent.smallModelMaxTools` | `AGENT_SMALL_MODEL_MAX_TOOLS` | `7` | Max tools handed to a small-tier worker — fewer tools, more reliable tool calls. |

## How Octipus adapts to a small model

**Root agent prompt tier** — chosen automatically from the default model's size.
Every tier runs the SAME single agent loop; what changes is how much prompt and
how many tools it carries. (Before Phase 9 of the rebuild plan there was a third
tier, `router`, which replaced the loop with a keyword table and dispatched one
specialist. It is gone: a small model now runs the loop like everything else.)

- `lite` (< 30B): trimmed prompt, tool list capped to `smallModelMaxTools`, and
  a hard iteration cap (`liteMaxIterations`). One delegation per request, no
  parallel swarms or pipelines.
- `full` (≥ 30B): the whole prompt and toolset, parallel swarms and pipelines.

**Workers** — when the bound model is small-tier, each worker automatically:

- caps its tool list to `smallModelMaxTools`,
- drops the heavy expert scaffold (deliverable template, success metrics) and
  uses compact response guidelines,
- injects the skill *index* instead of full skill bodies,
- skips the MCP meta-tool guidance.

**Finding tools**: the root agent sees the file and shell tools, the tools to write,
list and read notes, and the one to save a skill. It looks up the rest. Small models often stop before that lookup is done. The prompt therefore
spells out the everyday calls (write a note, add a to-do, save a skill) with
their exact name and arguments, and `list_tools` returns argument names, so most
calls need no `describe_tool` first. Write new prompt lines the same way: a short
name such as `write_note` cannot be called.

**Automated tasks** request JSON mode (Ollama native `format: json`) so
extraction/judgment/research return parseable output instead of prose.

## What works vs. what degrades

| Capability | On one small chat model |
|---|---|
| Casual chat, single-specialist delegation | ✅ Works |
| Simple coding / edits, classification, short summaries | ✅ Works (with a reliable tool-caller) |
| Memory extraction, context compaction, email/doc summaries, email drafts | ⚠️ Usable, lower quality |
| RAG + long-term memory | Needs an embedding model |
| Document OCR / vision | Needs a vision model |
| Deep research synthesis, weekly knowledge review | ❌ Unreliable on small models |
| Parallel swarms / pipelines | ❌ Disabled in the lite tier by design; the chat's *Turn into…* then offers no pipeline |

## Troubleshooting

- **"No model bound to topic X"** — a worker topic is unbound. Use *Use for all
  topics*, or bind the topic in the Models page.
- **Agent fails with malformed tool-call JSON** — the model is a weak
  tool-caller. Run `check-capabilities` and switch to a known-good model.
- **RAG / memory returns nothing** — bind an `embedding` model.
- **Mode isn't what you expect** — `agent.promptTier` is `auto`; check the
  default model's size, or pin the mode explicitly.
