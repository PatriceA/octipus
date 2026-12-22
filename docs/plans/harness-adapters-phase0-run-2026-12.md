# Phase 0: run the measurement on your machine

Date: 2026-12-22. The question: does the released super-adapter make Qwen3.8-27B
a better agent **inside Octipus**? This page has every command, in order. The
reasons behind the rules are in the [guide](../guides/harness-fit.md), the
background in [the plan](harness-adapters-local-models-2026-12.md).

**What you do:** serve the base model, run 20 small coding tasks once as a pilot,
decide, then run them three times with the base model and three times with the
adapter. `octipus eval compare` gives the verdict.

**What it takes:** the setup is mostly waiting, for a download of about 18 GB and
for the first build of Octipus. Then the machine works alone. How long is only
known after the pilot: the two full runs take **six times the pilot**.

**What was tried (2026-12-22):** steps 2 to 4 as written here, on Linux with
llama.cpp build 13597, a 0.8B model of the same family instead of the 27B one, an
empty adapter, and the backend built by hand instead of by the installer. Not
tried: the 27B files, a GPU, and how long it takes. You need an Octipus that has
the fix for Qwen models on llama.cpp (known issue 93).

## 0. Is the machine enough?

Linux x86_64, or WSL2 on Windows, with 40 GB of free disk. Memory is counted from
the file sizes and has not been measured: model file + 1 GB adapter + 2.3 GB for
64K tokens of context + about 1 GB of working space.

| GPU memory | Base model file | Needs about | |
|---|---|---|---|
| 48 GB or more | `ggml-org/Qwen3.8-27B-GGUF`, `Qwen3.8-27B-Q8_0.gguf` (28.6 GB) | 33 GB | what the adapter's authors advise |
| 32 GB | `unsloth/Qwen3.8-27B-GGUF`, `Qwen3.8-27B-UD-Q6_K.gguf` (22.0 GB) | 26 GB | |
| 24 GB | `unsloth/Qwen3.8-27B-GGUF`, `Qwen3.8-27B-UD-Q4_K_M.gguf` (16.6 GB) | 21 GB | fits; the authors warn that 4 bits drift further from what the adapter learned |
| 16 GB or less | none | | too slow, do not start |

Both runs use the same file. If a 4-bit run says `NO PASS`, that is an answer for
4 bits only.

On a Mac these steps do not work as written: the built-in database and the
sandbox below are for Linux.

## 1. Get the model server and the files

As your normal user. You need the
[`hf` command](https://huggingface.co/docs/huggingface_hub/guides/cli) and
`llama-server` from llama.cpp: a [release build](https://github.com/ggml-org/llama.cpp/releases)
for your GPU, or the image `ghcr.io/ggml-org/llama.cpp:server-cuda`.

```bash
mkdir -p ~/fit-models && cd ~/fit-models
hf download unsloth/Qwen3.8-27B-GGUF Qwen3.8-27B-UD-Q4_K_M.gguf --local-dir .
hf download harness-hub/Qwen3.8-27B-super-adapter-GGUF Qwen3.8-27B-super-adapter-lora-F16.gguf --local-dir .
llama-server --version      # write it down for the report
```

Save this as `~/fit-models/serve.sh`. The base model gets port 8081, the adapter
8082, because `llama-server` answers to **any** model name: on one port you could
measure the same model twice and not notice.

```bash
#!/usr/bin/env bash
# serve.sh base | super
cd "$(dirname "$0")"
MODEL=Qwen3.8-27B-UD-Q4_K_M.gguf
case "$1" in
  base)  only=(--port 8081 --alias qwen3.8-27b-base) ;;
  super) only=(--port 8082 --alias qwen3.8-27b-super --lora Qwen3.8-27B-super-adapter-lora-F16.gguf) ;;
  *) echo "serve.sh base|super"; exit 2 ;;
esac
exec llama-server -m "$MODEL" "${only[@]}" --host 127.0.0.1 --jinja \
  -ngl all -c 65536 -n 16384 -np 1 -ctk q8_0 -ctv q8_0 \
  --temp 0.8 --top-p 1.0 --top-k 0 --min-p 0
```

- Thinking stays **on**, as the authors advise for this adapter and as Octipus
  users run local models.
- Temperature 0.8 is the authors' value. Octipus sends none for these models, so
  the server's counts.
- `-n 16384` ends a reply that goes round in circles. Octipus waits up to 30
  minutes for one reply.
- Only one of the two runs at a time.

Start the base model and leave it running in its own terminal:

```bash
bash ~/fit-models/serve.sh base
curl http://127.0.0.1:8081/lora-adapters     # in another terminal: must print []
```

If it stops for lack of memory, use `-c 32768` for both models, and `32768` in
step 3 as well.

## 2. Install a separate Octipus

The agent will run shell commands without asking. A Linux user of its own keeps
it away from your files and from an Octipus you already use.

```bash
sudo apt-get install -y bubblewrap python3 git curl build-essential pkg-config
sudo useradd -m -s /bin/bash octifit
sudo -iu octifit
```

Everything from here on runs **as `octifit`**.

```bash
bwrap --ro-bind / / true && echo sandbox works
```

If that fails with `Permission denied` (Ubuntu 23.10 and newer), run
`sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0` as your normal user.
It holds until the next restart.

```bash
curl -fsSL https://sh.rustup.rs | sh -s -- -y && . ~/.cargo/env

read -rsp 'New admin password (12+ characters, letters, digits, a symbol): ' ADMIN_PASS; echo
export OCTIPUS_SETUP_STORAGE=embedded OCTIPUS_SETUP_API_PORT=3105 \
  OCTIPUS_SETUP_ADMIN_USER=admin OCTIPUS_SETUP_ADMIN_PASS="$ADMIN_PASS" \
  OCTIPUS_SETUP_PROVIDER=ollama OCTIPUS_SETUP_MODEL=unused
curl -fsSL https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.sh | bash -s -- --non-interactive --start
```

The provider named here is a placeholder; step 3 replaces it. Port 3105 keeps
clear of an Octipus on 3005.

## 3. Set up the test

In the same terminal, so that `ADMIN_PASS` is still set. It registers both models,
creates the test user with its permissions and writes what later steps need to
`~/fit.env`.

```bash
cd ~/.octipus/app
cat > ~/fit-setup.sh <<'SETUP'
set -euo pipefail
URL=http://127.0.0.1:3105; CONTEXT=${CONTEXT:-65536}
field() { python3 -c 'import json,sys
d=json.load(sys.stdin)
for k in sys.argv[1].split("."): d=d[int(k)] if k.isdigit() else d[k]
print(d)' "$1"; }
call() { curl -sS --fail-with-body -X "$1" "$URL$2" -H "Authorization: Bearer $3" -H 'Content-Type: application/json' ${4:+-d "$4"}; }
token() { # user, password -> an API token
  local t; t=$(curl -sS --fail-with-body "$URL/api/auth/login-mobile" -H 'Content-Type: application/json' \
    -d "$(python3 -c 'import json,sys; print(json.dumps({"username":sys.argv[1],"password":sys.argv[2]}))' "$1" "$2")" | field token)
  call POST /api/auth/api-tokens "$t" '{"name":"harness-fit"}' | field token
}
ADMIN=$(token admin "$ADMIN_PASS")
for m in base:8081 super:8082; do
  call POST /api/models "$ADMIN" "{\"name\":\"qwen3.8-27b-${m%:*}\",\"provider\":\"custom-openai\",\"modelId\":\"qwen3.8-27b-${m%:*}\",\"endpoint\":\"http://127.0.0.1:${m#*:}/v1\",\"supportsTools\":true,\"contextWindow\":$CONTEXT}" >/dev/null
done
call PUT /api/settings/security.shellSandbox "$ADMIN" '{"value":"required"}' >/dev/null
EVAL_PASS="$(python3 -c 'import secrets; print(secrets.token_urlsafe(24))')-aA1"
call POST /api/admin/users "$ADMIN" "{\"username\":\"evaluser\",\"password\":\"$EVAL_PASS\"}" >/dev/null
KEY=$(token evaluser "$EVAL_PASS")
WS=$(call GET /api/me/workspaces "$KEY" | field workspaces.0.id)
END=$(date -u -d '+14 days' +%Y-%m-%dT%H:%M:%SZ)
for p in shell:execute shell:execute_destructive filesystem:delete; do
  call PUT /api/tools/permissions "$KEY" "{\"toolId\":\"${p%:*}\",\"action\":\"${p#*:}\",\"level\":\"ALLOW\",\"scope\":{\"workspaceId\":\"$WS\",\"expiresAt\":\"$END\"}}" >/dev/null
done
call PUT /api/auth/recovery-policy "$KEY" '{"autoApproveRecovery":true}' >/dev/null
DIR=$(call GET /api/workspace "$KEY" | field rootPath)
umask 077
printf 'URL=%s\nADMIN=%s\nexport OCTIPUS_API_KEY=%s\nDIR=%s\n' "$URL" "$ADMIN" "$KEY" "$DIR" > ~/fit.env
echo "ready; workspace $DIR"
SETUP
export ADMIN_PASS; bash ~/fit-setup.sh
```

Then the command that starts a run. It refuses when the wrong model is being
served, and makes the model under test the default, so that child agents use it
too:

```bash
cat > ~/fit-run.sh <<'RUN'
#!/usr/bin/env bash
# fit-run.sh base|super [more options for octipus eval]
set -euo pipefail
. ~/fit.env; cd ~/.octipus/app
which=$1; shift
case $which in base) port=8081; adapters=0 ;; super) port=8082; adapters=1 ;; *) exit 2 ;; esac
served=$(curl -sS --fail "http://127.0.0.1:$port/lora-adapters") || { echo "port $port is not ready: start serve.sh $which, or wait until it has loaded the model"; exit 1; }
n=$(python3 -c 'import json,sys; print(sum(a["scale"]==1 for a in json.loads(sys.argv[1])))' "$served")
[ "$n" = "$adapters" ] || { echo "port $port serves $n adapters, expected $adapters"; exit 1; }
model=qwen3.8-27b-$which
curl -sS --fail -o /dev/null -X POST -H "Authorization: Bearer $ADMIN" "$URL/api/models/$model/default"
curl -sS --fail -o /dev/null -X POST -H "Authorization: Bearer $ADMIN" -H 'Content-Type: application/json' \
  -d "{\"model\":\"$model\"}" "$URL/api/topics/assign-all"
rm -rf "$DIR/sessions" "$DIR/eval-runs"
date
~/.local/bin/octipus eval harness-fit --integration --base-url "$URL" --workspace-dir "$DIR" --model "$model" "$@" || true
date
RUN
chmod +x ~/fit-run.sh
```

## 4. Pilot, then decide

Keep the machine awake, and use a terminal that survives (`tmux`).

```bash
~/fit-run.sh base 2>&1 | tee ~/pilot.log
```

Look at the first lines: a line for each task, and no `SETUP ERROR`. Then:

| Pilot result | Do |
|---|---|
| a setup error | fix what it names, repeat the pilot |
| `TURN FAILED` | look at the terminal of `llama-server`, repeat |
| many answers in the results file read `I was unable to generate a response` | the model ended its turn without text and without a tool call. Those attempts count as failed. A few are fine; if it is a third or more, find out why before the long runs |
| 19 or 20 of 20 passed | stop: the tasks are too easy to show a gain. Keep the log |
| 0 to 2 of 20 passed | stop: too hard for this model, or something is wrong, for example a model that never finds the shell tool. Keep the log and the results file |
| 3 to 18 passed, and six times its duration is fine | go on |
| 3 to 18 passed, but it takes too long | add `--chat-template-kwargs '{"enable_thinking":false}'` to the last line of `serve.sh`, restart, repeat the pilot. Then it holds for both models |

## 5. The two runs

```bash
~/fit-run.sh base --repeat 3 2>&1 | tee ~/base.log
```

Stop `serve.sh base` (Ctrl-C) and start `bash ~/fit-models/serve.sh super` as your
normal user. Then:

```bash
~/fit-run.sh super --repeat 3 2>&1 | tee ~/super.log
```

- Do not use this Octipus or the GPU for anything else meanwhile.
- A run cannot be resumed. If it breaks off, start that one again; the other
  stays valid.
- Change nothing in `serve.sh` between the two runs.

## 6. Verdict

Each log ends with the results file it wrote, `eval/results/eval-<time>.json`.

```bash
cd ~/.octipus/app
~/.local/bin/octipus eval compare eval/results/eval-<base>.json eval/results/eval-<super>.json | tee ~/compare.txt
```

| Answer | Meaning |
|---|---|
| `PASS` | The adapter helps in Octipus. Next: decide about Phase 1's recommendation to users. If only the +10 points rule held, repeat both runs first: identical models pass that rule by luck in 8 to 16% of comparisons |
| `NO PASS` | No gain worth acting on, for this file size. Phases 2 and 3 stay closed |
| `NOT DECIDED` | Too many attempts without a measurement. It lists them; repeat the run they are in |

**Keep for the report:** `~/compare.txt`, `~/pilot.log`, both results files, the GPU, the
`llama-server` version, `git -C ~/.octipus/app rev-parse HEAD` and your
`serve.sh`. They hold the tasks and the model's answers, no passwords. The report
goes to `docs/reports/harness-adapters-phase0-<date>.md`.

## 7. Clean up

```bash
~/.octipus/app/bin/octi stop      # as octifit
exit
sudo pkill -u octifit; sudo userdel -r octifit     # deletes the test Octipus and its results
rm -r ~/fit-models                                 # about 18 GB
```

Copy the results out first. If you changed the `sysctl` in step 2, set it back to
`1` or restart.
