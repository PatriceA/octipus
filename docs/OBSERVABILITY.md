# Observability

Octipus exposes Prometheus metrics, correlates every orchestrated turn with a
run id for log forensics, and can export OpenTelemetry traces over OTLP. All
three are off or invisible until an operator turns them on.

## Metrics endpoint

`GET /api/metrics` renders Prometheus text exposition from a single
[`prom-client`](https://github.com/siimon/prom-client) registry
(`src/core/telemetry.ts`).

- **Disabled by default.** The endpoint returns `404` unless `METRICS_TOKEN` is
  set. When set, a scraper must present the token as
  `Authorization: Bearer <token>` or `?token=<token>`. It's token-gated (not
  session-gated) so a Prometheus scraper can reach it without the login flow.
- The health/build gauge **names are stable** — existing dashboards built against
  the previous hand-rendered endpoint keep working.

Example scrape config:

```yaml
scrape_configs:
  - job_name: octipus
    metrics_path: /api/metrics
    authorization:
      credentials: ${METRICS_TOKEN}
    static_configs:
      - targets: ['octipus:3005']
```

## Metric catalog

### Health / build (gauges)

| Metric | Meaning |
|---|---|
| `octipus_up` | `1` while the API process is serving. |
| `octipus_build_info{version}` | Build version label. |
| `octipus_process_uptime_seconds` | Seconds since process start. |
| `process_resident_memory_bytes` | RSS. |
| `nodejs_heap_used_bytes` / `nodejs_heap_total_bytes` | Heap usage. |
| `octipus_db_up` | `1` if the primary database is reachable. |
| `octipus_storage_up` | `1` if the storage provider (cache/queue/pub-sub) is reachable. |

### Domain metrics (counters / histograms)

| Metric | Type | Labels | Emitted at |
|---|---|---|---|
| `octipus_root_agent_runs_total` | counter | `channel`, `role`, `status` | every orchestrated turn (`AgentService.handleMessage`) |
| `octipus_classifications_total` | counter | `topic`, `method` | message classification |
| `octipus_tool_executions_total` | counter | `tool`, `status` | every tool dispatch (`BaseTool` middleware) |
| `octipus_tool_execution_duration_seconds` | histogram | `tool` | " |
| `octipus_llm_requests_total` | counter | `provider`, `model`, `status` | `ProviderRouter.complete` / `.stream` |
| `octipus_llm_request_duration_seconds` | histogram | `provider`, `model` | " |
| `octipus_llm_tokens_total` | counter | `provider`, `model`, `direction` | non-streaming completions (prompt/completion tokens) |
| `octipus_swarm_spawns_total` | counter | `role`, `depth`, `planned` | child agent spawns (`SwarmSpawner.spawnChild`); `planned="true"` = parent supplied a `plan` (an executor is used only if configured) |
| `octipus_channel_messages_total` | counter | `channel`, `direction` | inbound/outbound channel messages |

Metric emission is best-effort: every emit is wrapped so a telemetry error can
never break a request or an agent turn.

## Run correlation (`runId`)

Every call to `AgentService.handleMessage` mints a `run_<uuid>` and binds
it as ambient context (`src/core/run-context.ts`, backed by
`AsyncLocalStorage`) for the whole turn — including every child agent, tool
call, and LLM request it fans out to.

Two consumers read it with no threading:

- **Logs** — the pino `mixin` stamps `runId` onto every log line emitted inside
  the turn. Grep one `runId` to reconstruct an entire turn across every
  component that touched it.
- **`agent_events`** — each row records the `run_id` (indexed), so an operator
  can pull a turn's full event trail across all its child agents with one query:

  ```sql
  SELECT * FROM agent_events WHERE run_id = 'run_…' ORDER BY id;
  ```

Events emitted outside any orchestrated turn have a `NULL` `run_id`.

## Tracing (OpenTelemetry)

Spans for requests, turns, pipeline stages, model calls, tool calls and
deliveries, exported over OTLP/HTTP to any OpenTelemetry collector (Jaeger,
Tempo, Honeycomb, Grafana Cloud, …). The code is `src/core/tracing.ts`.

### Turning it on

**Off by default.** Like the metrics endpoint, it is switched on by
environment variables, here the standard OpenTelemetry ones:

| Variable | Effect |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Turns tracing on; spans go to `<endpoint>/v1/traces`. |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Turns tracing on; the full traces URL, used as is. |
| `OTEL_TRACES_EXPORTER=otlp` | Turns tracing on with the default endpoint `http://localhost:4318/v1/traces`. |
| `OTEL_TRACES_EXPORTER=none` / `OTEL_SDK_DISABLED=true` | Off, whatever else is set. |
| `OTEL_EXPORTER_OTLP_HEADERS` / `_TRACES_HEADERS` | Headers for the collector, e.g. `authorization=Bearer …`. |
| `OTEL_EXPORTER_OTLP_TIMEOUT`, `OTEL_EXPORTER_OTLP_COMPRESSION` | Exporter timeout and `gzip`. |
| `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES` | Resource; the default `service.name` is `octipus`, `service.version` the running version. |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | Sampling (default `parentbased_always_on`), e.g. `parentbased_traceidratio` and `0.1`. |
| `OTEL_BSP_*` | Batch size, queue size and delay of the batch span processor. |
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
that is down) are logged at `warn`, at most once a minute per message.

At shutdown the pending spans get 1.5 s to reach the collector, after the
other shutdown work; spans not out by then are dropped, so a collector that
is down never holds up the process.

While tracing is off, the OpenTelemetry SDK is never loaded: the span helpers
return before touching it, and only the dependency-free
`@opentelemetry/api` package is imported.

### Spans

| Span | Kind | Where | Attributes |
|---|---|---|---|
| `<METHOD> <route>` | server | every HTTP request (the application layer, `src/api/http/app.ts`) except health checks and metrics scrapes | `http.request.method`, `http.route` (or `url.path` when no route matched), `url.scheme`, `http.response.status_code` |
| `agent.run` | internal | every orchestrated turn, rooms included (`AgentService`) | `octipus.run_id`, `octipus.session_id`, `octipus.channel`, `octipus.trigger`, `octipus.outcome`, `octipus.topic` |
| `agent.child` | internal | a child agent spawn (`SwarmSpawner.spawnChild`) | `octipus.agent.parent_id`, `.role`, `.depth`, `.planned`, `.child_status` |
| `pipeline.run` | internal | a pipeline walk | `octipus.pipeline.id`, `octipus.session_id` |
| `pipeline.stage` | internal | each node visit: step, loop head, human input | `octipus.pipeline.id`, `.node_key` (`n0`, `loop1`), `.stage_kind`, `.stage_type` |
| `chat <model>` | client | every model call, streaming or not (the provider accounting boundary) | `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.response.model`, `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.cache_read.input_tokens`, `octipus.llm.streaming`, `octipus.llm.request_type` |
| `execute_tool <name>` | internal | every tool call the agent makes (`ToolExecutor`) | `gen_ai.tool.name`, `gen_ai.tool.call.id`, `octipus.tool.id`, `octipus.agent.id`, `octipus.agent.role` |
| `channel.deliver` | client | each message sent out on a channel | `octipus.channel`, `octipus.channel.attachments` |
| `webhook.deliver` | client | a hook's webhook action | `http.request.method`, `server.address`, `url.scheme`, `http.response.status_code` |

Parents follow the async call tree (an `AsyncLocalStorage` context manager),
so a model call made by a child agent inside `spawn_child` nests under that
tool call, under the turn, under the request. Model calls and tool calls of a
turn are siblings under `agent.run`, in the order they ran. `octipus.run_id`
is the same `run_…` id stamped into the logs, so a trace and its log lines
find each other.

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
itself. `tracestate` is never sent: it can hold whatever an inbound caller put
there.

Turns that arrive over the gateway WebSocket or a polling channel start a
trace of their own at `agent.run`.

**Not traced.** Database queries (Drizzle's built-in spans would carry the
query parameters, and are inactive in the installed version), WebSocket
frames, and requests to model providers below the `chat` span: no
`traceparent` is sent to a provider.

### What spans never carry

Ids, names, counts, durations, status and the error class only. No prompt,
completion, message text, tool argument or result, file path, header, secret
or token. This is enforced in code: span attributes are typed against a closed
list of keys (`SPAN_ATTRIBUTE_KEYS`), and a test drives a request through a
turn, model calls and tool calls with marked content and fails if any of it
reaches a span. Specifically:

- **Errors** set the span status to `ERROR` and record `error.type` as the
  error's class (`DiaryUnreadable`, `ClassifiedError`, a status code for an
  HTTP failure), never the message, which can quote user content; no exception
  events or stack traces are recorded.
- **URLs.** An inbound request that matched a route records the route
  template (`/api/devices/push-token/:token`) and not its path, which can hold
  a token. One that matched none records its path through the log redactor
  (`redactUrlForLog`: the token segment of a public media, invite or form link
  is replaced). The query string is not recorded at all.
  A webhook records only the receiving host: a webhook URL's path is often its
  secret.
- **Channels** record the channel type, never the channel id (a phone number on
  WhatsApp) or the content.

## Verification evidence

Completion checks are recorded to an append-only `verification_evidence` ledger
to preserve the checks recorded for a task. A QA verdict may itself be
model-generated; the ledger does not turn that verdict into independent proof. Today QA-validation verdicts (initial + each retry)
are persisted; the schema-gate and `pre_verify` kinds are reserved for the
follow-up work.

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
