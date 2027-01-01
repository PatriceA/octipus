# Observability

Use the Rust backend’s Prometheus endpoints to check health and HTTP request activity, and OpenTelemetry tracing to follow requests, turns and model calls in a collector. Use the verification ledger to inspect recorded completion checks for a session.

## Prometheus endpoints

| Path | Authentication | Samples |
|---|---|---|
| `GET /api/metrics` | `METRICS_TOKEN` | Build and uptime, process memory, database status and storage status |
| `GET /metrics` | `OCTIPUS_FRONT_METRICS_TOKEN`, falling back to `METRICS_TOKEN` | `http_requests_total` by route kind and status, and `http_request_duration_seconds` by route kind |

Supply the configured token in the Bearer authorization header. A disabled endpoint returns `404`. An enabled endpoint with a missing or invalid token returns `401`. The application endpoint preserves the legacy domain metric family definitions for agents, tools, models and channels. The Rust backend emits no samples for those families.

For example, point the Prometheus scrape job at `octipus:3005`, set its metrics path to `/metrics`, and configure Bearer authentication using the token set for that endpoint. See the [HTTP registry](../rust/crates/octipus-api/src/lib.rs) and the [metrics handlers](../rust/crates/octipus-api/src/native.rs).

## Tracing (OpenTelemetry)

Spans for requests, turns, pipeline stages, model calls, tool calls and
deliveries, exported over OTLP/HTTP to any OpenTelemetry collector (Jaeger,
Tempo, Honeycomb, Grafana Cloud, …). The exporter is
[`octipus-api/src/telemetry.rs`](../rust/crates/octipus-api/src/telemetry.rs);
the spans and their closed attribute list are
[`octipus-core/src/telemetry.rs`](../rust/crates/octipus-core/src/telemetry.rs).

### Turning it on

**Off by default.** Like the metrics endpoints, it is switched on by
environment variables, here the standard OpenTelemetry ones. Only
`octipus serve` exports; the other commands never do.

| Variable | Effect |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Turns tracing on; spans go to `<endpoint>/v1/traces`. |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Turns tracing on; the full traces URL, used as is. |
| `OTEL_TRACES_EXPORTER=otlp` | Turns tracing on with the default endpoint `http://localhost:4318/v1/traces`. |
| `OTEL_TRACES_EXPORTER=none` / `OTEL_SDK_DISABLED=true` | Off, whatever else is set. |
| `OTEL_EXPORTER_OTLP_HEADERS` / `_TRACES_HEADERS` | Headers for the collector, e.g. `authorization=Bearer%20…` (values URL-encoded). |
| `OTEL_EXPORTER_OTLP_TIMEOUT`, `OTEL_EXPORTER_OTLP_COMPRESSION` | Exporter timeout in ms (default 10000) and `gzip`; the `_TRACES_` forms win. |
| `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES` | Resource; the default `service.name` is `octipus`, `service.version` the running version. |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | Sampling (default `parentbased_always_on`), e.g. `parentbased_traceidratio` and `0.1`. Also `always_on`, `always_off`, `traceidratio`, `parentbased_always_off`; another name is logged and the default used. |
| `OTEL_BSP_*` | Batch size (512), queue size (2048), delay (5000 ms) and export timeout (30000 ms) of the batch span processor. |
| `OTEL_SPAN_*_COUNT_LIMIT`, `OTEL_ATTRIBUTE_COUNT_LIMIT` | Span limits. |
| `OCTIPUS_TRACE_TRUST_INBOUND=true` | Continue a caller's `traceparent` (see Propagation). Off by default. |
| `OCTIPUS_TRACE_PROPAGATE_OUTBOUND=true` | Send `traceparent` on webhook deliveries. Off by default. |

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4318
OTEL_SERVICE_NAME=octipus-prod
OTEL_TRACES_SAMPLER=parentbased_traceidratio
OTEL_TRACES_SAMPLER_ARG=0.25
```

Spans are sent as OTLP/HTTP with JSON bodies, which every collector accepts on
its HTTP port (4318); `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` is accepted
and logged, and the spans still go as JSON. A configuration this build cannot
honour is logged at `error` and leaves tracing off; the server boots normally:
`OTEL_TRACES_EXPORTER` without `otlp` (`console`, `zipkin`), or
`OTEL_EXPORTER_OTLP_PROTOCOL=grpc`. In a list such as `otlp,console` spans go
to OTLP and the rest is ignored with a warning. Export failures (a collector
that is down) are logged at `warn`, at most once a minute per message, with
the count held back since the last one.

At shutdown the pending spans get 1.5 s to reach the collector, after the
other shutdown work; spans not out by then are dropped, so a collector that
is down never holds up the process.

While tracing is off no exporter is built and no span is recorded: the spans
are `tracing` spans on their own target (`octipus::otel`) that no layer
enables. The log layers never see that target either, so the logs read the
same with tracing on or off.

### Spans

| Span | Kind | Where | Attributes |
|---|---|---|---|
| `<METHOD> <route>` | server | every request to the backend (the `track` middleware in [`lib.rs`](../rust/crates/octipus-api/src/lib.rs)) except health checks and metrics scrapes (`/health`, `/metrics`, with or without `/api`, and below them) and the web app's files | `http.request.method`, `http.route` (or `url.path` when no route matched), `url.scheme`, `http.response.status_code` |
| `agent.run` | internal | every orchestrated turn (`AgentService`), rooms included (the room queue) | `octipus.run_id`, `octipus.session_id`, `octipus.channel`, `octipus.trigger`, `octipus.outcome`, `octipus.topic` |
| `agent.child` | internal | a child agent spawn, past its gates (`run_child` in the swarm host) | `octipus.agent.parent_id`, `.role`, `.depth`, `.planned`, `.child_status` |
| `pipeline.run` | internal | a pipeline walk | `octipus.pipeline.id`, `octipus.session_id` |
| `pipeline.stage` | internal | each node visit: step, loop head, human input; in the serial walker and in parallel lanes | `octipus.pipeline.id`, `.node_key` (`n0`, `loop1`), `.stage_kind`, `.stage_type` |
| `chat <model>` | client | every HTTP model call, streaming or not (`Provider::complete` and `stream` in `octipus-models`), and every model call to a vendor CLI | `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.response.model`, `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.cache_read.input_tokens`, `octipus.llm.streaming` |
| `execute_tool <name>` | internal | every tool call an agent makes (the agent loop's dispatch, and the tool bridge of a CLI agent) | `gen_ai.tool.name`, `gen_ai.tool.call.id`, `octipus.tool.id`, `octipus.agent.id`, `octipus.agent.role` |
| `channel.deliver` | client | each message sent out on a channel (every adapter the channel registry hands out) | `octipus.channel`, `octipus.channel.attachments` |
| `webhook.deliver` | client | a hook's webhook action | `http.request.method`, `server.address`, `url.scheme`, `http.response.status_code` |

A streamed call's span ends when its stream is dropped, with the answering
model and the usage of the last chunk that reported one. A CLI model call
records no token counts: the CLI does not report them per call.
`octipus.llm.request_type` is in the attribute list but not recorded yet: the
Rust model request does not carry its type.

Parents follow the async call tree: each span instruments the future it
covers, and the tasks a turn spawns (its worker loop, a detached child)
carry the current span with them. So a model call made by a child agent
inside `spawn_child` nests under that tool call, under the turn, under the
request. Model calls and tool calls of a turn are siblings under `agent.run`,
in the order they ran. `octipus.run_id` is the same `run_…` id stamped into
the logs, so a trace and its log lines find each other; a room turn has none.

**Propagation.** By default an inbound W3C `traceparent` is not trusted: the
header is read before authentication, so honouring it would let any caller
force sampling on, switch it off for their own requests, or splice spans into
a trace id of their choosing. The request starts a new trace instead, with a
span link to the caller's context. Set `OCTIPUS_TRACE_TRUST_INBOUND=true` when
the server sits behind a proxy or gateway you control that sets the header;
the request then continues that trace.

Outgoing webhook deliveries carry nothing by default, so no trace id leaves
for a third-party host. With `OCTIPUS_TRACE_PROPAGATE_OUTBOUND=true` they carry
the `traceparent` of their span, unless the hook configures that header
itself (in any letter case). `tracestate` is never sent: it can hold whatever
an inbound caller put there.

Turns that arrive over the gateway WebSocket or a polling channel start a
trace of their own at `agent.run`.

**Not traced.** Database queries, WebSocket frames, and requests to model
providers below the `chat` span: no `traceparent` is sent to a provider.

### What spans never carry

Ids, names, counts, durations, status and the error class only. No prompt,
completion, message text, tool argument or result, file path, header, secret
or token. This is enforced in code: every span is built by a constructor in
`octipus-core/src/telemetry.rs` whose fields are checked against a closed
list of keys (`SPAN_ATTRIBUTE_KEYS`); the exporting layer adds no source
location, thread, target, level or timing fields; and log events inside a
span never become span events, because that layer sees no other target. A
test drives one request through a turn, model calls, tool calls and both
deliveries with marked content in the log events inside them, and fails if
any of it, or the query string, reaches a span. Specifically:

- **Errors** set the span status to `ERROR` and record `error.type` as the
  error's class (`ClassifiedError`, `ToolError`, a status code for an HTTP
  failure), never the message, which can quote user content; no exception
  events or stack traces are recorded.
- **URLs.** An inbound request that matched a route records the route
  template, written as Node wrote it (`/api/devices/push-token/:token`), and
  not its path, which can hold a token. One that matched none records its
  path with the token segment of a public media, invite or form link
  replaced. The query string is not recorded at all.
  A webhook records only the receiving host: a webhook URL's path is often its
  secret.
- **Channels** record the channel type, never the channel id (a phone number on
  WhatsApp) or the content.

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
A model call also has the upstream that served it, its request ID, billed cost
and cached and reasoning tokens; a tool call its operation ID, error class and
position in the batch. What the provider did not report is `null`, as are time
to first token and generation time, because root turns do not stream. Calls made
inside a codemode script are `script_call` steps and `list_tools` adds a
`tool_lookup` step with its timings. `runtime` has the version, prompt tier,
active experiments and `build`, which is `null` unless the binary was compiled
with `OCTIPUS_BUILD` set, for example to the commit.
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
