# Gateway Architecture

The Gateway Hub is the central WebSocket entry point for all clients — web UI, TUI, mobile, IDE extensions, and channel adapters. Every message, event, and command flows through a single authenticated connection with unified security, routing, and observability.

The web app holds **one gateway connection per browser tab** (`web/lib/gateway.ts`), shared by the chat page, the permission prompts, the recommended-models panel and the documents page. The legacy `/ws` and `/ws/permissions` sockets were retired (coworking S0d); the only other sockets are the browser extension's `/ws/browser-bridge` and voice (`/voice`, `/voice/media/:provider`).

## Architecture

```
                       ┌────────────────────────────────────┐
  Web UI ─────────────►│                                    │
  TUI (local) ────────►│        GATEWAY HUB                 │
  Mobile ─────────────►│                                    │
  IDE/ACP ────────────►│  - ConnectionManager (auth, budgets)│──► Root agent
  Telegram adapter ───►│  - GatewayEventBus (pub/sub)       │──► Agent Workers
  Slack adapter ──────►│  - CommandRegistry (9 commands)     │──► Tool Execution
  Teams webhook ──────►│  - FeedbackManager (emoji/stall)   │──► Permission Mgr
  WhatsApp webhook ───►│  - PresenceTracker (idle timeouts)  │
                       │  - RateLimiter (per-connection)     │
                       └────────────────────────────────────┘
```

## Connection Lifecycle

```
CONNECTING → AUTHENTICATING → ACTIVE → DRAINING → CLOSED
                                │
                                ├─ Idle timeout
                                ├─ Rate limit exceeded
                                ├─ Auth token expired
                                └─ Server shutdown (graceful drain)
```

## Authentication

Clients connect to `ws://host:port/gateway` and must send an auth message within 5 seconds.

| Client Type | Auth Method | Trust Level |
|-------------|-------------|-------------|
| Web UI | `session_token` (a 60 s ticket from `GET /api/auth/ws-ticket`, or the stored bearer) | `user` |
| TUI / editor | `session_token` (the CLI login in `~/.octipus/session.json`) | `user` |
| Mobile/IDE | `session_token` or `api_key` | `user` |
| Automation | `api_key` (a personal API token, `octi_…`) | `user` |
| Live-artifact SDK (embed page) | `artifact_token` (`{ artifactId, token }`, minted per page view) | `user`; may only ping and (un)subscribe `artifact:<id>` of that one artifact |

There are two methods for people, `session_token` and `api_key`, plus
`artifact_token` for live-artifact embeds, and one trust level for people:
`user`. Trust never widens what a connection may see or touch:

- Events reach a connection only when they belong to its user.
- Every ownership check compares user ids — joining a session, `/history`,
  `/proposals`, answering a permission request or approval, `agent.stop`. An
  admin's connection gets no further than anyone else's.
- Admin-only commands (`/reload-extensions`, `/mcp reconnect`) read
  `users.is_admin` from the database when they run.
- An admin answers someone else's permission request or approval only through
  the audited REST routes `POST /api/admin/permission-requests/:id/resolve`
  and `POST /api/admin/approvals/:id/resolve` (each takes a `reason`).

The machine token (`local`, `~/.octipus/local-token`) and the `hmac` adapter
method were removed: the first reached every user's sessions from loopback,
the second was never wired. The TUI signs in with the CLI login instead (see
[the TUI guide](../guides/tui.md)).

### Client address

The address used for the pre-auth cap and the audit log is the socket's peer
address. `X-Forwarded-For` / `X-Real-IP` are believed only when that peer is
listed in `security.trustedProxies` (`TRUSTED_PROXIES`); see
[CONFIGURATION.md](../CONFIGURATION.md#reverse-proxy). REST rate limits, login
lockouts and the audit log use the same rule ([client_ip.rs](../../rust/crates/octipus-api/src/pipeline/client_ip.rs)).

### Connection Budgets

- `gateway.maxConnectionsPerUser` (default 20) signed-in connections per user
  — one per browser tab, plus terminals. The one over the cap gets
  `auth_error` `Too many connections`; the web shows "Too many open tabs"
  with a Retry and tries again every 30 s, the TUI keeps its login and says so.
- Max 20 connections per address that have not authenticated yet. There is
  no per-address cap on signed-in connections: behind a reverse proxy every
  client shares one address, and that cap would become an install-wide one.
- `gateway.maxFrameBytes` (default 262144, 256 KiB) is the socket's
  `maxPayload` (read at server start): a bigger client frame closes the
  connection with 1009. `auth_ok` carries that same startup value as
  `maxFrameBytes` (not a later config change the socket does not enforce),
  so a client can refuse such a frame itself (the web chat page and the TUI
  do). Files do not travel in frames: the web and the TUI upload them with
  `POST /sessions/:id/attachments` and send `fileRefs`; inline `chat.send`
  `attachments` are held to 256 KiB each.

## Protocol

### Client → Gateway

| Message Type | Description |
|---|---|
| `auth` | Authentication handshake (must be first message) |
| `chat.send` | Send a chat message to the root agent; optional `mode` (see [Send modes](#send-modes)) and `turnId`, a client id echoed on the turn's `chat.response` / `chat.error` payloads, its `chat.delivery` and the `error` frames answering the send (with `sessionId`). A turn sent over `POST /api/chat` ends with the same events |
| `chat.interject` | Side-channel question sent while root agent is running (non-blocking) |
| `chat.steer` | Inject a message into the running root agent turn to change course mid-flight; a text-only `chat.send` with the same `mode` |
| `chat.queue.list` / `.edit` / `.cancel` / `.reorder` / `.promote` | List, edit, cancel, reorder or steer now your own queued messages of a session ([Queued messages](#queued-messages)) |
| `command` | Execute a gateway command (e.g., `/persona`, `/status`) |
| `subscribe` | Subscribe to event patterns over your own events (e.g., `agent.*`) and/or `resources` (e.g., `artifact:<id>`), each access-checked |
| `unsubscribe` | Remove event patterns and/or resources |
| `permission.respond` | Approve/deny a permission request |
| `approval.respond` | Approve/deny a pipeline approval (the requester only) |
| `agent.stop` | Stop one of your own running agents; stopping the session's running root also drops your messages queued behind it (`agent.stopped` carries `droppedQueued`; its envelope names the session, its payload says `root`) |
| `session.stop` | `{ sessionId }` — stop your turn in one of your sessions: your messages queued in it are dropped, then your running agents in it are stopped; nothing in your other sessions (that is `/abort`). Answered with a `session.stopped` event `{ stopped, droppedQueued, rootAgentId? }` (both 0: nothing had started) |
| `voice.set` | `{ sessionId, on }` — put one of your sessions into (or out of) voice mode for this connection: the propose-then-confirm gate applies, and its lifecycle is narrated to this connection as `voice.speak`. `on:false` counts only for the session this connection turned on; the session leaves voice mode when no connection of the user holds it there any more (also on close) |
| `replay` | `{ sessionId, afterEventId? }` — the events of one of your own sessions after `afterEventId`, for a reconnecting client (answered with `replay`; without `afterEventId` the answer is `gap: true` with no events) |
| `ping` | Heartbeat |

`chat.send` takes an optional `workspaceId` (one you own): a session the
server has not seen yet is created there. Without it, the connection's
workspace (`?workspace=`, else your default) is used; an existing session
keeps its own.

### Send modes

A session runs one turn at a time. `mode` on
`chat.send` and `chat.steer` says what to do when a turn is running:

| `mode` | Running turn | Nothing running |
|---|---|---|
| `auto` (default) | Steer it when its root takes input mid-turn and the message is plain text (no files, not a command); else queue | Normal turn |
| `queue` | Queue: its own turn after the running one and the turns already waiting | Normal turn |
| `steer` | Steer it; refused when its root cannot take input mid-turn | Refused |
| `restart` | Take the front place in the queue, then stop your running turn as `/stop` does (each of your agents ends at its next boundary): this message runs next, ahead of the turns already waiting (restarts in their own order). Another member's running turn is neither stopped nor jumped: the message queues | Normal turn |

The sender gets `chat.delivery` as soon as the server has decided:
`{ sessionId, mode, outcome, ahead?, reason? }` with `outcome` one of
`steered`, `queued` (`ahead` turns run first; 0 = starts now), `restarted` or
`refused` (nothing stored; `reason` says why). `reason` on a `queued` says why
`auto` did not steer. `reason` on a `steered` says that the turn ended just as
it took the message: it may not have been acted on, and the server does not send
it a second time. A turn that is writing its last answer takes no more messages:
`auto` queues them. A steered message is also published as `chat.message`
with `injected: true`.

The messages a connection sends to one chat are taken in as they were sent: the
next one waits until the one before has its `chat.delivery`, not until its turn
ends (ten seconds at most). Commands such as `/stop` do not wait, and a stop also
drops the messages sent before it that are still on their way.

Your turn can be reserved while its agent has not started yet (its history
loads, its message is stored). An `auto` message sent then is kept and
answered `queued` with `parked: true`: it joins that turn as a steer once its
agent runs, published as `chat.message` with `injected` and `promoted: true`
(a `chat.queue.promote` sends the same echo). Parked messages join in the
order sent; one under edit waits for the edit, and a `/stop` cancels them. If
the turn's agent ends first or another turn runs, it runs as its own turn. If
the running agent refuses it, the sender gets a second `chat.delivery`
(`queued`, `unparked: true`, `reason`) and it runs as its own turn. A `steer`
sent then is kept and answered the same way (where messages are kept;
otherwise it is refused: "The running turn is still starting and cannot take
messages yet.").

A buffered CLI root (`bufferOutput`: Mistral Vibe) reads guidance
only with a later Octipus tool response and otherwise reports it unhandled at
the end of its turn, so it does not take input mid-turn: `auto` queues the
message as the next turn, `steer` is refused. The worker says so
(`acceptsMidTurnSteering()`; a native worker takes it while running), and one
rule picks the target for the gateway and for
`AgentService.steer` (monitor and companion wake-ups), so a wake-up is not
steered into a buffered root either.

`/stop` (chat command and the gateway `/abort` aliases), `agent.stop` on the
session's running root and `POST /api/agents/:id/stop` on it drop the caller's
own messages waiting behind the running turn (and the caller's hook runs);
the reply says how many (`Stopped 1 running agent; 2 queued messages
dropped.`). Other members' messages in a group session stay queued, and so do
monitor and companion wake-ups, which their own services deliver. A dropped
`chat.send` ends with a `chat.error` whose payload has `cancelled: true`, its
`turnId` and its `followupId`; it was never run. The kept row is cancelled in
the background, so the stop does not wait for the database (see
[Queued messages](#queued-messages)). A send whose waiting place is dropped
without a kept row (no database) also gets `error` `CHAT_CANCELLED`. `POST /api/chat` answers
409 `{ error, cancelled: true }`, `/v1/chat/completions` 409 with code
`turn_cancelled`; a channel message gets a "Not run" reply. An orchestrated
hook run reports `droppedByStop`: it is logged as skipped, its cooldown and
max-executions reservation is handed back, its webhook delivery is released so
a redelivery can run it, and it is not retried on its own.

### Queued messages

A `chat.send` that waits for its session's turn is kept in the database
(`session_followups`) before it waits, so a restart neither loses nor repeats
it. Session commands and `restart` sends are not kept. Its `chat.delivery`
carries `followupId`. When your turn comes up, your first queued message by
position runs: a move changes which one, and an edit saved while it waits is
what runs. After a restart, waiting messages run again in order. A message
that was running is marked `interrupted`; it is listed and never run again.
This happens only when one process holds the sessions (embedded storage or
`OCTIPUS_SINGLE_PROCESS=1`).

Each frame takes `sessionId` and an optional `requestId`, and acts only on
your own messages. The answer is `chat.queue.result`
`{ op, sessionId, id?, result, reason?, requestId?, items? }`, where `result`
is one of:

- `done`;
- `dispatched`: it already went out, and nothing changed;
- `missing`: not yours, or gone;
- `refused`: a promote that could not steer.

Each change also publishes `chat.queue.updated` `{ sessionId, items }` to your
connections.

| Frame | What it does |
|---|---|
| `chat.queue.list` | `items`: your `pending`, `dispatching` and `interrupted` messages, in order (`id`, `content`, `status`, `position`, `mode`, `hasFiles`, `createdAt`, `turnId?`, `heldUntil?`) |
| `chat.queue.edit` | `{ id, action, content? }`: `hold` keeps it from starting while you edit, for up to two minutes; your turn waits for it. `save` replaces the text and ends the hold. `release` ends the hold and keeps the text |
| `chat.queue.cancel` | `{ id }`: cancel a waiting or interrupted message; its client gets `chat.error` with `cancelled: true` |
| `chat.queue.reorder` | `{ ids }`: these waiting messages first, the others after them in their order |
| `chat.queue.promote` | `{ id }`: steer it into the running turn now (published as an `injected` `chat.message`). Refused, and it stays queued, when nothing running takes the steer, for a command and for a message with files. `{ id, restart: true }` is Stop & send: it moves to the front and your running turn stops, so it runs next (any message); refused only when the running turn is another member's |
| `chat.steer.restart` | `{ turnId }`: Stop & send for a steer your running turn has not read yet (the `turnId` of its `chat.send`). The turn stops without dropping your queue; its unread steers go back to the queue as at a turn's end, and this one runs first. A steer a CLI already has (written to its input or shown in its context) is never taken back, since it may have been read. The answer carries `turnId`: `missing` when no turn runs, the agent has read the steer or a CLI has it, `refused` when the running turn is another member's or already stopping for another steer. Never done by the server on its own |

A root agent's steering receipts are published as `chat.steering` events
`{ agentId, stage, id?, count? }`. `stage: submitted` means a CLI took `count`
steers as batch `id`. `stage: read` means the model has batch `id`, or (from
the built-in loop) the next `count` steers. `stage: returned` (`messageId`,
`turnId?`, `followupId`) means the turn ended without reading a steer: it is
a queued message now; `first: true` marks the one a `chat.steer.restart` sent. The web composer shows them as
badges ([steering v2 S7](../plans/steering-v2-2026-11.md#s7-composer-ux-fixes-g7)).

### Gateway → Client

| Message Type | Description |
|---|---|
| `auth_ok` | Authentication successful (includes capabilities) |
| `auth_error` | Authentication failed |
| `event` | Gateway event (agent lifecycle, chat response, etc.) |
| `command.result` | Result of a command execution |
| `error` | Error message (rate limit, validation, etc.) |
| `pong` | Heartbeat response with server time |
| `subscribed` | The resources of a `subscribe` that passed the access check (a refused one answers `error` `FORBIDDEN`) |
| `events_dropped` | Notification that events were dropped from the replay buffer |
| `permission.pending` | `{ requests, approvals }` — your open permission requests and root-agent approvals. Sent after every `subscribe` with patterns, and again after a `permission.respond` that found the request already answered. Authoritative: the client replaces its list |
| `replay` | `{ sessionId, events, gap }` — answer to `replay`; `gap: true` when `afterEventId` is missing or no longer buffered and the client must reload from REST |
| `chat.delivery` | `{ sessionId, mode, outcome, ahead?, reason?, followupId?, parked? }` — what became of a `chat.send` / `chat.steer` ([Send modes](#send-modes)); `followupId` names a kept queued message; `parked`: it joins your starting turn once that runs; `unparked`: that turn refused it after all |
| `chat.queue.result` | Answer to a `chat.queue.*` frame ([Queued messages](#queued-messages)) |

### Pending snapshot

A tab opened after a prompt was raised still shows it: on `subscribe` the hub
reads the user's open permission requests and root-agent approvals and sends
`permission.pending`. Live `permission.request`, `permission.resolved`,
`agent.approval_required` and `approval.resolved` events raised while the
snapshot is read are held (`ConnectionContext.hydrationQueue`) and sent after
it, minus a request already in the snapshot — so a resolution during
hydration cannot resurrect a request, and no request arrives twice.

### Web frame mapping

What the web consumed on the retired `/ws` and `/ws/permissions`, and where it
comes from now:

| Legacy frame | Gateway |
|---|---|
| `connected` | `auth_ok` |
| `agent_event` (incl. `thought/text_delta`) | `chat.delta`, `agent.action`, `agent.event` (the worker's own kind in `payload.agentEvent`) |
| `turn_event` (`status_update`, `approval_required`, `worker_*`, `team_*`, `pipeline_event`), `chat_response` | `rootAgent.status`, `agent.approval_required`, `agent.spawned` / `agent.completed`, `team.*`, `pipeline.event`, `chat.response` |
| `chat_error` | `chat.error` (to every tab of the user; the sender also gets `error` `CHAT_ERROR`) |
| `permission_request` | `permission.request`, `permission.resolved` |
| `pending_requests` | `permission.pending` |
| `response_recorded`, `approval_resolved` | `permission.resolved`, `approval.resolved` (every tab; a refused answer is `error` `APPROVAL_NOT_FOUND` / `APPROVAL_EXPIRED` / `PERMISSION_ERROR` to the sender) |
| `swarm_event` | `swarm.*` |
| `document_event` | `document.enqueued` / `processing` / `completed` / `failed` (stamped with the uploader) |
| `model_install_progress` | `model.install_progress` (stamped with who started the install) |
| `steer_result` | `chat.message { injected: true }` (`source: steer:<connectionId>`), or the `chat.send` fallback when nothing is running |
| `speak` | `voice.speak` |
| in-app proactive delivery (`webchat:<you>`) | `chat.message { proactive: true }` |
| client `chat`, `steer`, `approval_response`, `permission_response`, `voice` | `chat.send`, `chat.steer`, `approval.respond`, `permission.respond`, `voice.set` |

## Event Bus

The `GatewayEventBus` is a typed pub/sub system that replaces scattered EventEmitter patterns:

- **Pattern matching**: Subscribe to `agent.*`, `swarm.*`, `chat.message`, or `*` (all events)
- **Replay buffer**: Last 200 events per session for reconnection (`swarm.*` events included; `voice.speak` is never kept). At most `gateway.replayMaxSessions` sessions (default 500) keep one — the least recently active is dropped first — and a session's buffer goes when it is deleted, archived or purged with its space (`session-lifecycle.ts`). A client reads it with `replay`, for its own existing sessions only.
- **Error isolation**: One handler throwing doesn't break other handlers
- **Per-user delivery**: every event names its user (`GatewayEvent.userId` is required) and goes to that user's connections only — trust level and admin rights widen nothing. The only user-less types are listed in `GLOBAL_EVENT_TYPES` (`protocol.ts`) with their reason, and none of them reach a client by user. `publishEvent(event, only)` can narrow delivery to some of the user's connections (`voice.speak` goes to the voice-mode connection only), never widen it.
- **User-less types**: resource events (artifact, room and similar) go only to a resource through `publishToResource`; two more stay on the internal bus: `audit` (connection-manager signals; the pre-auth ones have no user yet) and `extension.notify`. Host extensions are files the operator installs (`~/.octipus/extensions`), so there is no installing user to stamp. `extension.notify` therefore stays user-less and on the internal bus (other extensions read it); it never reaches a client. This differs from the coworking spec (§4.1 L4), which planned to stamp it with the extension's installing user.
- **Resource delivery**: `hub.publishToResource(resource, message)` sends to connections whose `ConnectionContext.resources` holds the resource, outside the bus and the user rule. A connection joins a resource only through a `subscribe` that `canSubscribeToResource` (`resource-access.ts`) accepts: `artifact:<id>` for the owner of the artifact's workspace, or for an `artifact_token` connection of that artifact; `chat:inbox` for any user connection (the web chat page holds it while open: an in-app delivery to `webchat:<you>` counts as delivered only when one of your connections does). Live-artifact events (`artifact.data_updated`, `artifact.version_updated`, `artifact.source_error`) travel this way.

### Event Families

| Family | Events | Emitter |
|---|---|---|
| `chat.*` | `chat.message`, `chat.response`, `chat.delta`, `chat.error` | Root agent, message handler, `WebChatChannel` (in-app delivery) |
| `agent.*` | `agent.spawned`, `agent.completed`, `agent.failed`, `agent.stopped`, `agent.status`, `agent.event`, `agent.action`, `agent.iteration`, `agent.blocked` | AgentManager / Executor |
| `swarm.*` | `swarm.node_spawned`, `swarm.node_completed`, `swarm.budget_warning`, `swarm.call_graph_cycle_blocked`, `swarm.narration` | SwarmSpawner / AgentWorker / SwarmCallGraph |
| `permission.*` | `permission.request`, `permission.resolved` | PermissionManager |
| `approval.*` | `agent.approval_required`, `approval.resolved` | ApprovalManager (root agent) |
| `document.*` | `document.enqueued`, `document.processing`, `document.completed`, `document.failed` | Document queue |
| `model.*` | `model.install_progress` | hwfit installer |
| `voice.*` | `voice.speak` | Narrator (event bridge) |
| `tool.*` | `tool.invoked`, `tool.result` | ToolExecutor |

Additional event families exist for worker lifecycle, pipelines, sessions, and extensions. See the [WebSocket contract](../../contract/ws-messages.schema.json) for the complete list of `GatewayEventType` definitions.

`swarm.node_spawned` payload includes `rootSessionId`, `nodeId`, `parentNodeId`, `kind`, `depth`, `topicPath`, `role`, `model`, `budgets`, and a `taskBriefPreview` (first 200 chars). The web UI composes the live swarm tree from these events and falls back to `GET /api/swarm/nodes` for rehydration.

### Event Bridge

The `connectEventBridge()` function subscribes to:
- Root agent events → mapped to `chat.response`, `agent.spawned`, `agent.completed`, `approval.resolved`, etc.; each is also narrated (`voice.speak`) to the connections that put its session into voice mode
- Agent manager events → mapped to `agent.*` and `chat.delta`, with the agent's session
- Permission requests and resolutions → `permission.request`, `permission.resolved`
- The document queue → `document.*`; local model installs → `model.install_progress`

Every source is imported when the bridge connects; one that cannot load fails startup.

## Rate Limiting

Sliding window rate limiter per connection per action type:

| Action | User Limit |
|--------|-----------|
| `chat.send` | 30/min |
| `command` | 60/min |
| `subscribe` | 30/min |
| default (`chat.steer`, `permission.respond`, `replay`, `voice.set`, …) | 60/min |

Room and document frames (coworking S2/S3) will get their own buckets.

## Commands

Built-in commands available via the gateway protocol:

| Command | Aliases | Description |
|---------|---------|-------------|
| `/help` | `/h`, `/?` | List available commands |
| `/status` | `/s` | Show session status and running agents |
| `/persona` |  | Configure the root agent persona |
| `/abort` | `/stop`, `/cancel` | Cancel your running agents |
| `/clear` | `/cls` | Clear conversation display |
| `/compact` | | Compact session context |
| `/cost` | | Show cumulative token usage and cost for this session |
| `/diff` | | Show git diff for workspace changes |
| `/changes` | | Review git changes — list, or a file diff |
| `/reload-extensions` | `/reload` | Re-discover and reload user extensions |
| `/persona` | | Configure the root agent persona |
| `/version` | `/v` | Show Octipus version and build info |

## Feedback System

The `FeedbackManager` maps agent lifecycle events to emoji reactions:

| Agent State | Emoji | Debounce |
|-------------|-------|----------|
| Classifying | 🤔 | 700ms |
| Agent started | 🧠 | 700ms |
| Tool use | 🔧/📖/💻/🔍 | 700ms |
| Completed | ✅ | Immediate |
| Error | ❌ | Immediate |
| Soft stall (10s) | 😐 | — |
| Hard stall (30s) | 😬 | — |

## Channel adapters

The [channel adapters](../../rust/crates/octipus-api/src/routes/channels) handle inbound messages and outbound delivery. The [WebSocket contract](../../contract/ws-messages.schema.json) defines the frames sent over the gateway.

## API Endpoints

| Endpoint | Description | Auth |
|----------|-------------|------|
| `GET /api/gateway/status` | Hub status (connections, events) | User |
| `GET /api/gateway/connections` | Active connection list | Admin |
| `GET /api/gateway/events/stats` | Event bus metrics | User |
| `GET /api/gateway/adapters` | Channel adapter status | User |

## Implementation

- [Gateway](../../rust/crates/octipus-api/src/gateway) handles upgrades, connections, subscriptions, rate limits and message dispatch.
- [Gateway status routes](../../rust/crates/octipus-api/src/routes/gateway_routes.rs) expose the HTTP endpoints above. See the [native route inventory](../../rust/crates/octipus-api/native-routes.json) and [OpenAPI contract](../../contract/openapi.json).
- [Web gateway client](../../web/lib/gateway.ts), [terminal chat client](../../src/tui-pi) and [terminal editor](../../src/tui-editor) use the gateway protocol.

**Last updated 2026-12-25.** Checked against the Rust source and local documentation links. Runtime examples were not executed.
