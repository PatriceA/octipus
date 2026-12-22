# Measure whether a harness adapter helps

A harness adapter is a LoRA that teaches a model the ways of one agent harness.
This guide compares a base model with its adapted version inside Octipus. It is
Phase 0 of
[the plan](../plans/harness-adapters-local-models-2026-12.md).

**State:** nobody has run this with a real model yet. The harness, the 20 tasks
and the comparison are tested with a fake backend and the reference solutions.
Steps marked **(not tried)** are written from the documentation of the tools they
name; correct them here when you run them.

You need about 16-20 GB of VRAM for a 27B model at 4 bits, `python3` on the
machine that runs `octipus eval`, and a backend that answers `usage` on
`/api/chat`.

## 1. Serve both models (not tried)

Pick one. Use the same quantization, context size and sampling settings for both
models.

**Ollama.** One `Modelfile` for the adapted model:

```
FROM qwen3.8:27b
ADAPTER ./super-adapter
```

```bash
ollama create qwen3.8-27b-super -f Modelfile
```

Ollama takes Safetensors adapters for some architectures only. If it refuses this
one, convert it with `convert_lora_to_gguf.py` from llama.cpp and name the GGUF
file in `ADAPTER`. Set the context size as [OLLAMA.md](../OLLAMA.md) says: the
default of 4096 is too small for agents.

**llama.cpp.** One server per model:

```bash
llama-server -m qwen3.8-27b-q4_k_m.gguf --jinja -c 32768 --port 8080
llama-server -m qwen3.8-27b-q4_k_m.gguf --lora super-adapter.gguf --jinja -c 32768 --port 8081
```

**vLLM.** One server for both:

```bash
vllm serve Qwen/Qwen3.8-27B --served-model-name qwen3.8-27b-base \
  --enable-lora --max-lora-rank 32 --lora-modules qwen3.8-27b-super=./super-adapter \
  --enable-auto-tool-choice --tool-call-parser hermes
```

## 2. Register them (not tried)

Add both on the **Models** page as `qwen3.8-27b-base` and `qwen3.8-27b-super`:
provider `ollama`, or **Custom (OpenAI-compatible)** with the server's `/v1`
address ([CUSTOM-PROVIDERS.md](../CUSTOM-PROVIDERS.md)). Check each:

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" "$URL/api/models/qwen3.8-27b-super/check-capabilities"
```

Child agents use the model bound to their topic, not `--model`. For a fair run,
bind the text lanes to the model under test before each run.

## 3. Prepare an eval user

Use a user of its own. The agent runs shell commands without asking, and what it
does ends up in that user's data.

1. Create the user, sign in as it and create an API token without scopes. Keep it
   in `OCTIPUS_API_KEY`. Without it `octipus eval` uses `~/.octipus/mcp-token`,
   which is an admin's.
2. Do not select an execution environment for this user: it would move the agent
   to other folders.
3. Allow what the tasks need. An action set to ASK makes `/api/chat` wait for an
   answer nobody gives; the run then stops the turn and reports a setup error.
   File access is allowed by default, running commands is not:

   ```bash
   WS=...                     # the personal workspace's id, GET /api/workspaces
   END=...                    # when the permission ends, as 2027-01-31T00:00:00Z
   allow() {
     curl -X PUT "$URL/api/tools/permissions" -H "Authorization: Bearer $OCTIPUS_API_KEY" \
       -H 'Content-Type: application/json' \
       -d "{\"toolId\":\"$1\",\"action\":\"$2\",\"level\":\"ALLOW\",\"scope\":{\"workspaceId\":\"$WS\",\"expiresAt\":\"$END\"}}"
   }
   allow shell execute
   allow shell execute_destructive   # rm -r and the like
   allow filesystem delete
   ```

   This lets the agent run any command as the backend's user. Do it only on a
   machine you can afford to lose, and remove the permissions afterwards
   (`DELETE /api/tools/permissions/shell/execute`, ...).
4. Set `memory.extractionCadence` to `off` while you measure, so that one attempt
   cannot teach the next. Learning checks skip eval sessions by themselves.

## 4. Run

Run `octipus eval` as the same system user as the backend: both write to the
copies.

```bash
export OCTIPUS_API_KEY=...
DIR=$(curl -s -H "Authorization: Bearer $OCTIPUS_API_KEY" "$URL/api/workspace" | python3 -c 'import json,sys; print(json.load(sys.stdin)["rootPath"])')

octipus eval harness-fit --integration --base-url "$URL" --workspace-dir "$DIR" --repeat 3 --model qwen3.8-27b-base
octipus eval harness-fit --integration --base-url "$URL" --workspace-dir "$DIR" --repeat 3 --model qwen3.8-27b-super
```

- `$DIR` is the backend's path. With the backend in a container, pass the host
  side of that mount instead.
- Each run prints one line per attempt and saves `eval/results/eval-<time>.json`
  at the end. The exit code is 1 as soon as one task fails, which is normal here.
- A run that is cut off saves nothing. Ctrl-C removes the copies, but the backend
  finishes the turn it is in; a killed run (`kill`, a crash) leaves `eval-runs/`
  behind.
- Start small: `--tag easy --repeat 1` runs the easy tasks once,
  `--turn-timeout 600` shortens the wait.
- On one GPU, do not use the backend for anything else meanwhile.

Look at the first attempts before you wait for all 60. Setup errors mean that the
installation has to be corrected, and the comparison refuses files with any.

## 5. Compare

```bash
octipus eval compare eval/results/eval-<base>.json eval/results/eval-<super>.json
```

It prints the passes per task, the tasks won and lost, the cost on the tasks both
solved, and which rule of the gate decided. The rules are in
[EVALUATIONS.md](../EVALUATIONS.md#comparing-two-models). Twenty tasks show large
effects only: when it warns that only the +10 point rule holds, run more tasks
before you act on it.

The other suites of Phase 0 (`capability-tools`, `capability-orchestration`,
`small-mode`, `routing`) work the same way, without `--workspace-dir`.

## 6. Write the report

Put it in `docs/reports/harness-adapters-phase0-<date>.md`: the hardware, the
Octipus commit, both models with quantization, context size and server version,
the output of step 5, and what went wrong. Results files are not in git; add the
passes per task as a table.
