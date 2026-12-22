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

## Trajectories

Every root turn that ran an agent leaves one JSON line in
`<workspace root>/trajectories/YYYY-MM-DD.jsonl` (gzipped the next day) and a
`trajectory_runs` row, unless `TRAJECTORY_LOGGING=false`. `steps` lists the
turn's model and tool calls, those of its child agents included, with model or
tool name (`unknown` for a tool that does not exist), tokens, duration and
outcome, never arguments or content.
`totalTokens` counts what the providers reported. `verification` has the counts
of the checks recorded in the session while the turn ran, whoever caused them,
and `trace` the path of its full trace,
when there are any. A child agent that outlives the turn is not in its steps.

The record also holds the user's message, the final answer and, for a failed
turn, the error. The user's and the system's vault values are masked in them as
in a full trace, with the same limits, and personal data in the first two. If
the vault cannot be read, the texts are left out (`contentOmitted: true`).
Records written before this are not changed: they can hold a vault value that an
answer repeated.

### Full traces

A full trace is the whole conversation of one agent run: every request to the
model with its tools, every reply and the outcome. It is written only when both
agree:

- an admin turns on `trajectories.fullTrace` (off by default), and
- the owner of the personal workspace turns it on there:
  `PATCH /api/me/workspaces/:id` with `{"fullTrace": true}`. An admin cannot do
  that for somebody else, not even while impersonating them, and transferring a
  workspace turns it off.

Rooms, shared spaces, sessions whose content is stored elsewhere and models run
by a vendor CLI are never traced.

Files are `<workspace root>/trajectories/traces/YYYY-MM-DD/<session>.<agent>.jsonl`,
one per agent run (child agents have their own), readable only by the server's
operating system user. Before anything is written, the user's and the system's
vault values are masked, then personal data as in the compact record. If the
vault cannot be read, no trace is written. Of a credential kept as JSON, as
`name=value` pairs or as a URL its parts are masked too: a password, secret,
token or key from 4 characters, any other string or line from 12. Masking finds
known values and patterns, not every secret: the password in a credential
stored as `user:password` is masked only together with the user, and one
removed from the vault before the turn began stays readable in the history the
turn loaded. Treat traces as private conversations. These vault reads are not
audited, as they would bury the real accesses.

Traces are gzipped the next day, deleted after `trajectories.traceRetentionDays`
and deleted with their session or workspace; `/clear` during a turn also removes
what that turn has written. When a workspace reaches
`trajectories.traceMaxMbPerWorkspace`, tracing pauses, its owner gets one
notification, and the daily sweep resumes it once a tenth of the space is free.
A run whose file would be larger than about 32 MB is not written. Turning traces
off stops new ones; existing files stay until they expire.

Agents cannot reach the directory with their file tools unless an admin adds
the workspace root as an additional path. The shell is different: with
`security.shellSandbox` off, commands run as the server's operating system user
and can read every user's files, traces included; the server logs a warning when
it traces like that, also when `auto` finds no sandbox. Set it to `required` on
an install with several users, and do not put the workspace root under a system
path such as `/opt` that the sandbox shows. Backups of the workspace root
contain the traces.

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
