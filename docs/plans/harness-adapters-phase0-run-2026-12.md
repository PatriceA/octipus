# Phase 0: run the measurement on your machine

Date: 2026-12-22. The question: does a released harness adapter make a local Qwen
model a better agent **inside Octipus**? This page has every command, in order.
The reasons behind the rules are in the [guide](../guides/harness-fit.md), the
background in [the plan](harness-adapters-local-models-2026-12.md).

**What you do:** serve the base model, run 20 small coding tasks once as a pilot,
decide, then run them three times with the base model and three times with the
adapter. Step 6 gives the verdict.

**What it takes:** the setup is mostly waiting, for downloads and for the first
build of Octipus. Then the machine works alone. How long is only known after the
pilot: the two full runs take **six times the pilot**.

**What was tried (2026-12-22):** the scripts of steps 2 to 6, on Linux with
llama.cpp build 13597, a 0.8B Qwen3.5 model and an empty adapter, and the backend
built by hand instead of by the installer. Since then the model names became a
setting and the Qwen4 path was added; of that, only the scripts were tested,
against a stand-in for the servers. Not tried: the real model files, a GPU, and how
long it takes.

## 0. Which model?

An adapter works only on the model it was trained on.

| | **Qwen4-35B-A3B** | Qwen3.8-27B |
|---|---|---|
| Adapter | `harness-hub/Qwen4-35B-A3B-pi-adapted-GGUF` (14 MB) | `harness-hub/Qwen3.8-27B-super-adapter-GGUF` (956 MB) |
| Trained in | one harness, Pi | several harnesses |
| What its authors measured | as many tasks solved, with 9 to 33% fewer output tokens | more tasks solved |
| What you look for | the same results with fewer tokens | more solved tasks |
| Prompt it gets from Octipus | the full one | the short one, for models under 30B |

Take Qwen4 if it already runs well on your card: only a few of its experts work at a
time, so it is the faster of the two. The answer then holds for Qwen4 only. Adapters
trained in Hermes and OpenCode exist too (`harness-hub/Qwen4-35B-A3B-hermes-adapted-GGUF`,
`...-opencode-adapted-GGUF`). Each needs one more adapter run, the base run is shared.

Linux x86_64, or WSL2 on Windows, with 40 GB of free disk besides the model. On a Mac
these steps do not work as written: the built-in database and the sandbox below are for
Linux. Memory is counted from the file sizes and has not been measured:

| GPU memory | Qwen4-35B-A3B (`unsloth/Qwen4-35B-A3B-GGUF`) | Qwen3.8-27B (`unsloth/Qwen3.8-27B-GGUF`) |
|---|---|---|
| 48 GB or more | `Q8_0`, about 41 GB | `Q8_0` (29.1 GB), about 33 GB |
| 32 GB | `UD-Q4_K_XL`, about 27 GB | `UD-Q6_K` (22.0 GB), about 26 GB |
| 24 GB | none of 4 bits or more | `UD-Q4_K_M` (16.6 GB), about 21 GB |

Qwen4 also has a second file with a table of 12 to 22 GB. It stays in the main memory
(`-ot per_layer_token_embd=CPU` below). Both runs use the same files, and the verdict
holds for that file size only: neither adapter was tested by its authors on a
compressed model.

## 1. Get the model server and the files

As your normal user. If the model already runs with `llama-server`, **keep that program
and that file**. The file must be the plain Qwen4-35B-A3B, not one that somebody merged,
trained further or made "uncensored", and without an adapter inside. Otherwise you need
a [release build](https://github.com/ggml-org/llama.cpp/releases) of llama.cpp for your
GPU.

**AMD Instinct MI50 32 GB (gfx906):**

- Use **llama.cpp with Vulkan** (or a ROCm build of your own, if that runs for you) for
  both runs. AMD's current ROCm releases no longer support this card.
- Do not use Scream MI50 here. It is faster, but its readme names no way to load an
  adapter, the test needs the address `/lora-adapters` of `llama-server`, and the only
  file with the adapter merged in has 60 GB.
- Take `UD-Q4_K_XL`, the file Scream uses too: 24.7 GB on the card plus the table in the
  main memory, about 27 GB with 64K tokens of context. A 3-bit file fits as well, but is
  further from what the adapter was trained on.
- Heat: a run keeps the card busy for hours. On harness-arena.net a guard at 95 °C ended
  an Octipus run on this card. Keep the guard, and lower the power limit or improve the
  cooling before the long runs. A stopped server costs the whole run.
- Time, estimated from the same page: Octipus needed about 200 s for a repair and 540 s
  for a small module with Qwen4 on this card. That makes 1 to 3 hours for the pilot and
  7 to 18 hours for the two runs.

You need the [`hf` command](https://huggingface.co/docs/huggingface_hub/guides/cli) for
the adapter:

```bash
mkdir -p ~/fit-models && cd ~/fit-models
hf download harness-hub/Qwen4-35B-A3B-pi-adapted-GGUF Qwen4-35B-A3B-pi-adapted-lora-F16.gguf --local-dir .
llama-server --version      # write it down for the report
```

Do not take the 60 GB file from the same page: the adapter is already merged into it.

Save this as `~/fit-models/serve.sh` and set the first two lines. The base model gets
port 8081, the adapter 8082, because `llama-server` answers to **any** model name: on
one port you could measure the same model twice and not notice.

```bash
#!/usr/bin/env bash
# serve.sh base | adapter
SERVER=llama-server                                          # the one you use now, with its path
MODEL=/path/to/Qwen4-35B-A3B-UD-Q4_K_XL-00001-of-00002.gguf  # or the file you use now
LORA=~/fit-models/Qwen4-35B-A3B-pi-adapted-lora-F16.gguf
NAME=qwen4-35b
OPTIONS=(-ot per_layer_token_embd=CPU --temp 1.0 --top-p 0.95 --top-k 20 --min-p 0
  --chat-template-kwargs '{"reasoning_effort":"high"}')
case "$1" in
  base)    only=(--port 8081 --alias "$NAME-base") ;;
  adapter) only=(--port 8082 --alias "$NAME-adapter" --lora "$LORA") ;;
  *) echo "serve.sh base|adapter"; exit 2 ;;
esac
exec "$SERVER" -m "$MODEL" "${only[@]}" --host 127.0.0.1 --jinja \
  -ngl all -c 65536 -n 16384 -np 1 "${OPTIONS[@]}"
```

For Qwen3.8-27B change these lines:

```bash
MODEL=/path/to/Qwen3.8-27B-UD-Q6_K.gguf
LORA=~/fit-models/Qwen3.8-27B-super-adapter-lora-F16.gguf
NAME=qwen3.8-27b
OPTIONS=(-ctk q8_0 -ctv q8_0 --temp 0.8 --top-p 1.0 --top-k 0 --min-p 0)
```

- **Leave the size in `NAME`.** Octipus reads it there. Without it, or below 30B, a
  model gets a shorter prompt.
- Add options your card needs now, for both runs. Leave a draft model (MTP, DFlash) off
  for the first try. It changes the speed only, and nobody here tried it together with an
  adapter.
- Thinking stays **on**. Temperature and the rest are what the makers of the model
  (Qwen4) or of the adapter (27B) advise. Octipus sends none for these models, so the
  server's values count.
- `-n 16384` ends a reply that goes round in circles. Octipus waits up to 30
  minutes for one reply.
- Only one of the two runs at a time.

**Does the adapter do anything on your build?** Ask both the same question, without
chance in the answer:

```bash
cat > ~/fit-models/ask.sh <<'ASK'
curl -sS --fail "http://127.0.0.1:$1/lora-adapters"; echo
curl -sS --fail "http://127.0.0.1:$1/v1/chat/completions" -H 'Content-Type: application/json' -d '{"temperature":0,"max_tokens":600,
 "messages":[{"role":"user","content":"Plan how you would find a bug in a date library. Be brief."}]}' |
 python3 -c 'import json,sys; m=json.load(sys.stdin)["choices"][0]["message"]; print(m.get("reasoning_content") or "", m.get("content") or "")'
ASK
bash ~/fit-models/serve.sh adapter            # leave it running, and in another terminal:
bash ~/fit-models/ask.sh 8082 | tee ~/fit-models/adapter.txt
# Ctrl-C the server, then the same with:  serve.sh base   and   ask.sh 8081 | tee ~/fit-models/base.txt
diff ~/fit-models/base.txt ~/fit-models/adapter.txt | head -5
```

The first line must be `[]` for the base and one entry with `"scale":1.0` for the
adapter. The texts must be sensible and must differ. If they are the same, the adapter
has no effect on this build: do not start the runs.

Leave `serve.sh base` running for the pilot. If it stops for lack of memory, use a
smaller file, or `-c 32768` for both models and `CONTEXT=32768` in step 3 as well.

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
: "${NAME:?set NAME as in serve.sh}"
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
for m in base:8081 adapter:8082; do
  call POST /api/models "$ADMIN" "{\"name\":\"$NAME-${m%:*}\",\"provider\":\"custom-openai\",\"modelId\":\"$NAME-${m%:*}\",\"endpoint\":\"http://127.0.0.1:${m#*:}/v1\",\"supportsTools\":true,\"contextWindow\":$CONTEXT}" >/dev/null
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
printf 'NAME=%s\nURL=%s\nADMIN=%s\nexport OCTIPUS_API_KEY=%s\nDIR=%s\n' "$NAME" "$URL" "$ADMIN" "$KEY" "$DIR" > ~/fit.env
echo "ready; workspace $DIR"
SETUP
export ADMIN_PASS NAME=qwen4-35b      # NAME as in serve.sh
bash ~/fit-setup.sh
```

Then the command that starts a run. It refuses when the wrong model is being
served, and makes the model under test the default, so that child agents use it
too:

```bash
cat > ~/fit-run.sh <<'RUN'
#!/usr/bin/env bash
# fit-run.sh base|adapter [more options for octipus eval]
set -euo pipefail
. ~/fit.env; cd ~/.octipus/app
which=$1; shift
case $which in base) port=8081; adapters=0 ;; adapter) port=8082; adapters=1 ;; *) exit 2 ;; esac
served=$(curl -sS --fail "http://127.0.0.1:$port/lora-adapters") || { echo "port $port is not ready: start serve.sh $which, or wait until it has loaded the model"; exit 1; }
n=$(python3 -c 'import json,sys; print(sum(a["scale"]==1 for a in json.loads(sys.argv[1])))' "$served")
[ "$n" = "$adapters" ] || { echo "port $port serves $n adapters, expected $adapters"; exit 1; }
model=$NAME-$which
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
| 19 or 20 of 20 passed | 27B: stop, the tasks are too easy to show a gain. Qwen4: go on, fewer tokens can still show |
| 0 to 2 of 20 passed | stop: too hard for this model, or something is wrong, for example a model that never finds the shell tool. Keep the log and the results file |
| 3 to 18 passed, and six times its duration is fine | go on |
| 3 to 18 passed, but it takes too long | think less, restart, repeat the pilot: Qwen4 `"reasoning_effort":"low"` in `serve.sh`, 27B `--chat-template-kwargs '{"enable_thinking":false}'`. Then it holds for both runs |

## 5. The two runs

```bash
~/fit-run.sh base --repeat 3 2>&1 | tee ~/base.log
```

Stop `serve.sh base` (Ctrl-C) and start `bash ~/fit-models/serve.sh adapter` as your
normal user. Then:

```bash
~/fit-run.sh adapter --repeat 3 2>&1 | tee ~/adapter.log
```

- Qwen4: use `--repeat 5` in both commands if ten times the pilot is fine for you. It
  finds a real saving clearly more often.
- Do not use this Octipus or the GPU for anything else meanwhile.
- A run cannot be resumed. If it breaks off, start that one again; the other
  stays valid.
- Change nothing in `serve.sh` between the two runs.

## 6. Verdict

Each log ends with the results file it wrote, `eval/results/eval-<time>.json`.

```bash
cd ~/.octipus/app
~/.local/bin/octipus eval compare eval/results/eval-<base>.json eval/results/eval-<adapter>.json | tee ~/compare.txt
```

### Qwen3.8-27B: the gate decides

| Answer | Meaning |
|---|---|
| `PASS` | The adapter helps in Octipus. Next: decide about Phase 1's recommendation to users. If only the +10 points rule held, repeat both runs first: identical models pass that rule by luck in 8 to 16% of comparisons |
| `NO PASS` | No gain worth acting on, for this file size. Phases 2 and 3 stay closed |
| `NOT DECIDED` | Too many attempts without a measurement. It lists them; repeat the run they are in |

### Qwen4: count the output tokens

The gate above looks for more solved tasks or 30% fewer tool calls. The authors of the
Qwen4 adapter promise neither, so expect `NO PASS` even if it does what they say. Its
promise is measured with this:

```bash
cat > ~/fit-tokens.py <<'TOKENS'
import json, math, sys
def load(path):
    runs = {}
    for suite in json.load(open(path))["suites"]:
        for r in suite["results"]:
            runs.setdefault(r["testId"], []).append(r)
    return runs
base, new = load(sys.argv[1]), load(sys.argv[2])
if {t: len(a) for t, a in base.items()} != {t: len(a) for t, a in new.items()}:
    sys.exit("The two files do not hold the same tasks and attempts.")
broken = [t for runs in (base, new) for t, a in runs.items() for r in a if (r.get("metadata") or {}).get("turnFailed")]
if broken:
    sys.exit(f"NOT DECIDED: the server failed in {len(broken)} attempts ({', '.join(sorted(set(broken)))}). Repeat that run.")
passed = lambda runs: sum(r["passed"] is True for a in runs.values() for r in a)
def tokens(attempts):  # mean over the passed attempts; None: solved less than half
    n = [(r.get("usage") or {}).get("outputTokens") for r in attempts if r["passed"] is True]
    return sum(n) / len(n) if 2 * len(n) > len(attempts) and all(n) else None
pairs = {t: (tokens(base[t]), tokens(new[t])) for t in base}
pairs = {t: p for t, p in pairs.items() if None not in p}
for t, (a, b) in sorted(pairs.items()):
    print(f"{t:24}{a:10.0f}{b:10.0f}{100 * (b / a - 1):+8.0f}%")
total = sum(len(a) for a in base.values())
lost = 100 * (passed(base) - passed(new)) / total
print(f"passed: {passed(base)} -> {passed(new)} of {total}")
n = len(pairs)
if n < 8:
    sys.exit(f"NOT DECIDED: only {n} tasks solved by both, 8 are needed")
logs = [math.log(b / a) for a, b in pairs.values()]
mean = sum(logs) / n
error = math.sqrt(sum((x - mean) ** 2 for x in logs) / (n - 1) / n)
t = [1.895, 1.860, 1.833, 1.812, 1.796, 1.782, 1.771, 1.761, 1.753, 1.746, 1.740, 1.734, 1.729][min(n, 20) - 8]
saved, low, high = (1 - math.exp(mean + k * t * error) for k in (0, 1, -1))
print(f"output tokens saved: {100 * saved:.0f}% (90% interval {100 * low:.0f}% to {100 * high:.0f}%, {n} tasks)")
if lost > 10:
    print("NO PASS: it solves clearly less")
elif low > 0 and saved >= 0.10:
    print("PASS")
elif high < 0.10:
    print("NO PASS: no saving worth having")
else:
    print("NOT DECIDED: the saving is too uncertain")
TOKENS
python3 ~/fit-tokens.py eval/results/eval-<base>.json eval/results/eval-<adapter>.json | tee ~/tokens.txt
```

The rule is **fixed before the first run**. `PASS`: at most 10 points fewer passed
attempts, at least 10% fewer output tokens on the tasks both solve, and a 90% interval
that leaves out "no saving". In a simulation with assumed spreads, two identical models
got a `PASS` in about 5% of cases. A real saving of 25% was recognised in about half of
them with three repeats and in three quarters with five. An adapter that solves 15 points
less can still slip through in about one of seven, so look at the passed attempts too.

| Answer | Meaning |
|---|---|
| `PASS` | The adapter saves time in Octipus too, though it was trained in Pi. Next: decide about Phase 1's recommendation to users |
| `NO PASS` | It solves clearly less, or the saving does not carry over from Pi. The Hermes and OpenCode adapters are the next cheap try |
| `NOT DECIDED` | The server failed during a run, too few tasks were solved by both, or the saving is unclear. For the last, repeat both runs with `--repeat 5` and judge those alone |

**Keep for the report:** `~/compare.txt`, `~/tokens.txt`, `~/pilot.log`, both results files, the GPU, the
`llama-server` version, `git -C ~/.octipus/app rev-parse HEAD` and your
`serve.sh`. They hold the tasks and the model's answers, no passwords. The report
goes to `docs/reports/harness-adapters-phase0-<date>.md`.

## 7. Clean up

```bash
~/.octipus/app/bin/octi stop      # as octifit
exit
sudo pkill -u octifit; sudo userdel -r octifit     # deletes the test Octipus and its results
rm -r ~/fit-models                                 # the adapter, and models you put there
```

Copy the results out first. If you changed the `sysctl` in step 2, set it back to
`1` or restart.
