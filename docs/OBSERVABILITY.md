# Observability

Use the Rust backend’s Prometheus endpoints to check health and HTTP request activity. Use the verification ledger to inspect recorded completion checks for a session.

## Prometheus endpoints

| Path | Authentication | Samples |
|---|---|---|
| `GET /api/metrics` | `METRICS_TOKEN` | Build and uptime, process memory, database status and storage status |
| `GET /metrics` | `OCTIPUS_FRONT_METRICS_TOKEN`, falling back to `METRICS_TOKEN` | `http_requests_total` by route kind and status, and `http_request_duration_seconds` by route kind |

Supply the configured token in the Bearer authorization header. A disabled endpoint returns `404`. An enabled endpoint with a missing or invalid token returns `401`. The application endpoint preserves the legacy domain metric family definitions for agents, tools, models and channels. The Rust backend emits no samples for those families.

For example, point the Prometheus scrape job at `octipus:3005`, set its metrics path to `/metrics`, and configure Bearer authentication using the token set for that endpoint. See the [HTTP registry](../rust/crates/octipus-api/src/lib.rs) and the [metrics handlers](../rust/crates/octipus-api/src/native.rs).

## Verification evidence

Completion checks are recorded to an append-only `verification_evidence` ledger
to preserve the checks recorded for a task. A QA verdict may itself be
model-generated; the ledger does not turn that verdict into independent proof. QA-validation verdicts can be recorded in the ledger.

| Column | Meaning |
|---|---|
| `kind` | `qa_verdict` \| `schema_gate` \| `pre_verify` \| `adhoc` |
| `passed` | Did the deliverable pass this check? |
| `confidence` | `high` \| `medium` \| `low` (verdict-style checks) |
| `detail` | Check-specific payload (issues, feedback, retry count) |
| `session_id` / `pipeline_id` / `stage` | Where the check ran |

Read a session's evidence (ownership-scoped — you only see your own sessions;
admins see all):

```
GET /api/verification/:sessionId
→ { sessionId, verified, evidence: [ … ] }
```

`verified` **fails loud**: a session with *no* recorded evidence is **not**
verified (never assume a pass we can't show); it is `true` only when at least
one check ran and none failed. This aggregate describes recorded checks, not
all required acceptance criteria, and does not certify task correctness. Recording is best-effort at the call site — a
ledger write can never break the pipeline.

## Trajectory export

The [trajectory recorder](../rust/crates/octipus-agent/src/trajectories/mod.rs)
stores run metadata and daily JSONL records under the user’s workspace when
trajectory recording is enabled.

`octipus trajectories export` turns recorded runs into training or evaluation
data, one JSON example per line. It is an operator command on the host; there is
no API route for it.

```
octipus trajectories export [--format chat|tools|rollout] [--out file.jsonl]
  [--from YYYY-MM-DD] [--to YYYY-MM-DD] [--outcome success|failure|partial|cancelled]
  [--verified passed|failed|any] [--model <name or id>] [--dir <workspace root>]
```

| Format | Source | One line per |
|---|---|---|
| `chat` (default) | the daily records in `<workspace>/trajectories/` (see `TRAJECTORY_LOGGING`, `trajectory_runs`) | root turn |
| `tools` | the full traces in `<workspace>/trajectories/traces/<day>/` | stretch of an agent run in which the model saw one growing conversation |
| `rollout` | the full traces | agent run |

Example lines, shortened (`…`) and wrapped:

```
chat     {"messages":[{"role":"user","content":"List the files"},{"role":"assistant","content":"There is one file."}],
          "meta":{"rootSessionId":"…","outcome":"success","startedAt":"…","endedAt":"…","steps":3,"totalTokens":912,"modelsUsed":["local"]}}
tools    {"messages":[{"role":"system","content":"…"},{"role":"user","content":"List the files"},
            {"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"ls","arguments":{"path":"."}}}]},
            {"role":"tool","tool_call_id":"c1","name":"ls","content":"a.txt"},{"role":"assistant","content":"There is one file."}],
          "tools":[{"type":"function","function":{"name":"ls","description":"…","parameters":{…}}}],
          "meta":{"rootSessionId":"…","agentId":"…","parentAgentId":null,"outcome":"success","model":"local","adapter":null,"startedAt":"…","endedAt":"…","verified":true,"channel":"webchat","firstReply":2}}
rollout  {"prompt":[…],"completion":[…],"tools":[…],"reward_inputs":{"verified":true,"checks":2,"failed":0,"toolCalls":1},"meta":{…}}
```

- **`tools`** is the layout TRL's `SFTTrainer` takes. A compaction or another
  edit of earlier messages starts a new example, and so does a change of the
  tool set. A recorded reasoning text is written as `reasoning_content`. `arguments` is an object, as chat templates
  expect; load the file with a `datasets` version that has the `Json` type
  (checked with 5.2.0), because older ones pad the arguments with `null`.
- **Mask what stands before `meta.firstReply`** when you train on `tools`. It is
  the index in `messages` of the first reply that this example is for. Assistant
  messages before it are context: replies of earlier turns, or of an earlier
  example of the same run, which the model saw again. A trainer that learns every
  assistant message would count them twice, and would learn tool calls under a
  tool set they were not made with (the last answer at the iteration limit runs
  without tools).
- **Only replies the agent kept are targets.** A reply counts when the next
  request holds it or when it became the final response. One that was dropped
  because new guidance arrived, replaced by the output guard, or summarised away
  by a compaction before the trace shows it was kept is left out. So is the last
  reply of a run that failed or was stopped before it had an answer, with its
  tool calls: `tools` ends at the reply before it, and `rollout` skips the run,
  so a reward set holds few stopped or over-budget runs.
- **`rollout`** ends the prompt before the run's first reply; the rest is the
  completion. `verified` is `null` when no check ran. Runs with a compaction or
  a tool set change after the first reply, and runs whose last reply was left
  out, are skipped and counted.
- **Filters.** `--from` and `--to` compare the start time, both inclusive, and
  also take RFC 3339 times; a plain date is a UTC day. `--verified passed` needs
  at least one check and no failed one; a run without checks is neither `passed`
  nor `failed`. The daily records know no cancelled turns: in `chat` those are
  `failure`.
- **Workspace root.** The stored `workspace.rootPath`, else `WORKSPACE_PATH`,
  else `~/.octipus/workspace`. The command prints the directory it uses, and
  says so when it could not read the setting from the database.
- **Summary.** Counts of scanned, exported, filtered, malformed, incomplete (no
  end recorded, such as a run still going) and skipped runs go to stderr. An
  empty result exits 0; a missing directory, files of which none could be read or
  a failed write do not. `.jsonl`
  and `.jsonl.gz` files are both read.

**Privacy.** The PII filter runs again over every message, tool argument, tool
result and tool description, on top of the recorder's own redaction. It matches
patterns (mail addresses, phone and card numbers, keys, IP addresses), not names
or anything else that identifies a person, and it leaves call ids, tool and model
names and the rest of `meta` as they are. The user id is not exported. Read
an export before you share it. `--out` creates the file with mode 0600 and
replaces it only when the export is complete.

The daily records also feed the learning loop via
`skill_distill source=trajectory` (see [Skill lifecycle](LANE-ROLE-SKILL-ROUTING.md)).
