# Measure whether a harness adapter helps

A harness adapter is a LoRA that teaches a model the ways of one agent harness.
This guide compares a base model with its adapted version inside Octipus. It is
Phase 0 of
[the plan](../plans/harness-adapters-local-models-2026-12.md).

**To run it, follow [the run plan](../plans/harness-adapters-phase0-run-2026-12.md):**
every command in order, for one Linux machine with a GPU. This page has the
reasons and the other ways to set it up.

**State:** nobody has run this with the 27B model yet. The harness, the 20 tasks
and the comparison are tested with a real Octipus backend, a scripted model
server and the reference solutions. Steps marked **(not tried)** are written from
the documentation of the tools they name; correct them here when you run them.

You need:

- a GPU with 24 GB or more: a 27B model at 4 bits, the adapter and 64K tokens of
  context need about 21 GB by their sizes;
- `python3`, version 3.8 or newer, on the machine that runs `octipus eval`, and
  for the agent's shell. The tasks were checked with 3.8 to 3.13;
- a backend that answers `usage` on `/api/chat`.

## 1. Serve the models

Both models need the same quantization, context size, sampling settings and
**thinking on or off**: any of these changes the results more than an adapter may.
Write them down. The authors advise thinking **on** for the super-adapter, and
measured at temperature 0.8. Octipus sends no temperature to a custom model unless
its settings name one, so the server's default counts. With one GPU, serve one
model, do its run, then serve the other.

**llama.cpp** (advised). The adapter is released as a GGUF file that is loaded on
top of the base model's
([card](https://huggingface.co/harness-hub/Qwen3.8-27B-super-adapter-GGUF)). The
card advises a `Q8_0` base, and says that `Q4_K_M` drifts further from what the
adapter learned. The scores on it were not measured with llama.cpp.

```bash
llama-server -m base.gguf --jinja -c 65536 -np 1 --port 8081 --alias qwen3.8-27b-base
llama-server -m base.gguf --jinja -c 65536 -np 1 --port 8082 --alias qwen3.8-27b-super \
  --lora Qwen3.8-27B-super-adapter-lora-F16.gguf
```

`llama-server` answers whatever model name a request has. Give each model its own
port, and check with `GET /lora-adapters` what is loaded: `[]` for the base, one
entry with `"scale": 1.0` for the adapter.

**vLLM (not tried).** One server for both: the adapter shares the weights of the
base. In full precision (16 bits) they take about 54 GB. The super-adapter has rank
96, and 128 is the next value vLLM accepts. The parsers are those of the
[adapter's card](https://huggingface.co/harness-hub/Qwen3.8-27B-super-adapter):

```bash
vllm serve Qwen/Qwen3.8-27B --served-model-name qwen3.8-27b-base \
  --enable-lora --max-lora-rank 128 \
  --lora-modules qwen3.8-27b-super=harness-hub/Qwen3.8-27B-super-adapter \
  --language-model-only --enable-auto-tool-choice --tool-call-parser qwen3_xml \
  --reasoning-parser qwen3 --max-model-len 65536
```

**Ollama (not tried).** The adapter's cards do not mention it. A `Modelfile` with
`FROM qwen3.8:27b` and `ADAPTER ./Qwen3.8-27B-super-adapter-lora-F16.gguf` may
work. Set the context size as [OLLAMA.md](../OLLAMA.md) says (the default of 4096 is
too small for agents) and start the server with `OLLAMA_MAX_LOADED_MODELS=1`.

## 2. Register them

Add both on the **Models** page as `qwen3.8-27b-base` and `qwen3.8-27b-super`:
provider `ollama`, or **Custom (OpenAI-compatible)** with the server's `/v1`
address ([CUSTOM-PROVIDERS.md](../CUSTOM-PROVIDERS.md)). Enter as **Context
window** what the server really gives, 65536 for the lines above. Left
empty it counts as 128000, and long turns then fail at the server instead of being
compacted. Check each (`$URL` is the backend, `$TOKEN` an admin's API token):

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" "$URL/api/models/qwen3.8-27b-super/check-capabilities"
```

Child agents use the model bound to their topic, not `--model`. A backend without
a default model answers no turn at all, and a child whose lane has no model fails.
So before each run make the model under test the default and bind the text lanes to
it:

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" "$URL/api/models/qwen3.8-27b-base/default"
curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"model":"qwen3.8-27b-base"}' "$URL/api/topics/assign-all"
```

The comparison names every other model that took part, and does not trust attempts
with a model that only one of the runs used.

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
   WS=...                     # the personal workspace's id, GET /api/me/workspaces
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
4. Let the agent go on after a tool call that ended unclearly. A command that
   runs into its time limit, for example because the model's code never ends,
   makes Octipus ask before the next change (`action_recovery/retry`); in a run
   that is a setup error, and one of them spoils the file:

   ```bash
   curl -X PUT "$URL/api/auth/recovery-policy" -H "Authorization: Bearer $OCTIPUS_API_KEY" \
     -H 'Content-Type: application/json' -d '{"autoApproveRecovery":true}'
   ```

   Set it back to `false` when the user is to be used for anything else.
5. Hide the answers. The checks and solutions lie in `eval/fixtures/`, and an
   agent's shell can read them unless you do one of these:
   - Install bubblewrap, set `security.shellSandbox` to `required`, and keep the
     repository outside the workspace, `/usr`, `/etc`, `/opt`, `/tmp` and the
     folders in `workspace.additionalPaths`. Commands then see the workspace,
     the system's programs and the user's own program and build-cache folders
     (`~/.local/bin`, ...), but nothing else. Check that `/usr/bin/bwrap` exists:
     with Firejail instead, folders elsewhere stay visible.
   - Run the backend in its container, which has no copy of `eval/`, and run
     `octipus eval` on the host. Do not mount the repository.

   The sandbox holds for the shell tool. Leave CLI agents and the Docker tool off
   for this user.
6. Bind no embedding model (**Topics** page) while you measure. Without one
   Octipus stores no memories, so one attempt cannot teach the next. Learning
   checks skip eval sessions by themselves.

## 4. Run

Run `octipus eval` as the same system user as the backend: both write to the
copies. A backend in a container has its own user; the folders `octipus eval`
makes under the mount must be writable for it (run the command with that user's
id, `sudo -u '#<uid>'`).

Run it from the root of the repository, where the tasks are in `eval/`, or name
that folder with `--eval-dir`.

**First a pilot** with the base model, the 20 tasks once:

```bash
export OCTIPUS_API_KEY=...
DIR=$(curl -s -H "Authorization: Bearer $OCTIPUS_API_KEY" "$URL/api/workspace" | python3 -c 'import json,sys; print(json.load(sys.stdin)["rootPath"])')

octipus eval harness-fit --integration --base-url "$URL" --workspace-dir "$DIR" --model qwen3.8-27b-base
```

It answers three questions before you spend a day:

- **Does it run?** Setup errors name what is missing, a permission for example.
- **What does it cost?** The two full runs take six times as long.
- **Can the tasks show a difference?** Above 90% the base leaves no room for +10
  points; near 0% nothing is left to compare tool calls on. Then other tasks are
  needed, not more attempts.

**Then the two runs:**

```bash
octipus eval harness-fit --integration --base-url "$URL" --workspace-dir "$DIR" --repeat 3 --model qwen3.8-27b-base
octipus eval harness-fit --integration --base-url "$URL" --workspace-dir "$DIR" --repeat 3 --model qwen3.8-27b-super
```

- `$DIR` is the backend's path. With the backend in a container, pass the host
  side of that mount instead.
- Each run prints one line per attempt and saves `eval/results/eval-<time>.json`
  at the end. The exit code is 1 as soon as one task fails, which is normal here.
- A run that is cut off keeps its finished tests in
  `eval/results/partial-<time>.json`; it cannot be resumed. Ctrl-C removes the
  copies, but the backend finishes the turn it is in. A killed run (`kill`, a
  crash) leaves `eval-runs/` in `$DIR`: remove it before the next run.
- `--turn-timeout 600` shortens the longest wait. Use the same value for both.
- On one GPU, do not use the backend for anything else meanwhile.
- Use no other chat of the eval user during a run. The backend does not say which
  chat a question comes from, so a question there ends the running attempt as if
  its agent had asked.
- The run puts a file `build.gradle` in `eval-runs/`, above the copies, and removes
  it at the end. It makes Octipus take the copies for projects; without it the
  agent's file tool writes to a folder of its session instead.
- A file that an agent writes under a bare name (`cache.py` instead of the whole
  path) still goes to such a folder, `sessions/` in `$DIR`. It is not judged, and the
  run removes it after each attempt, so that no later one finds a solution there.
  Empty `sessions/` before the first run, and after a run that was cut off.

Look at the first attempts before you wait for all 60. The comparison refuses
files with setup errors. A turn that fails at the model server, or gets no answer
from the backend, is repeated twice; if attempts still end as `TURN FAILED`, fix
the server and repeat the run. After three attempts in a row without an answer
from the backend the run stops. A tool call of the model that nobody can read is
its own failure: the attempt has failed and is not repeated. When nearly every
attempt ends that way, look at the server's tool-call parser first.

## 5. Compare

```bash
octipus eval compare eval/results/eval-<base>.json eval/results/eval-<super>.json
```

It prints the passes per task, the tasks won and lost, the cost on the tasks both
solved, and which rule of the gate decided or nearly did. The rules are in
[EVALUATIONS.md](../EVALUATIONS.md#comparing-two-models). `NOT DECIDED` means that
attempts without a measurement could tip it: repeat the run that has them. Twenty
tasks show large effects only: when it warns that the +10 point rule may be
chance, run more tasks before you act on it.

The other suites of Phase 0 (`capability-tools`, `capability-orchestration`,
`small-mode`, `routing`) work the same way, without `--workspace-dir`.

## 6. Write the report

Put it in `docs/reports/harness-adapters-phase0-<date>.md`: the hardware, the
Octipus commit, both models with quantization, context size, thinking on or off
and server version,
the output of step 5, and what went wrong. Results files are not in git; add the
passes per task as a table.
