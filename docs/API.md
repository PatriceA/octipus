# API Reference

This guide describes common routes. See the [native route inventory](../rust/crates/octipus-api/native-routes.json) and the [OpenAPI contract](../contract/openapi.json) for the HTTP surface. The [MCP tool contract](../contract/mcp-tools.json) and [WebSocket schema](../contract/ws-messages.schema.json) cover the other interfaces. Most routes use `/api`; hosted artifacts, the gateway, and `/v1` have separate paths. Authentication can use a session cookie or Bearer token. Public health/authentication routes and signed webhook/SSO flows have their own requirements.

## Getting an API token

For scripts, use an `Authorization: Bearer <token>` header. The browser normally uses an HttpOnly session cookie. Throughout these docs the placeholder is `$OCTIPUS_API_TOKEN`. There are two ways to get a token:

- **Login JWT** — `POST /api/auth/login-mobile` returns a session token in the body for native/script clients. `POST /api/auth/login` sets the browser cookie and does not return the token in JSON. Sessions expire.
- **Personal Access Token** — create a long-lived token under **Settings → API Tokens** in the web UI (or `POST /api/auth/api-tokens`). Best for scripts, cron, and webhooks. Manage them via the [API Tokens](#api-tokens) endpoints; revoke with `DELETE /api/auth/api-tokens/:id`.

Admin-only endpoints (anything marked *admin*, plus system-scoped vault writes) require a token belonging to an admin user. Export it once:

```bash
export OCTIPUS_API_TOKEN="<your-token>"
curl -H "Authorization: Bearer $OCTIPUS_API_TOKEN" http://localhost:3005/api/auth/me
```

## Health

| Method | Endpoint | Auth | Description |
|--------|----------|------|-------------|
| GET | `/api/health` | No | Basic health check |
| GET | `/api/health/detailed` | No | Service status with latencies |
| GET | `/api/health/ready` | No | Readiness probe |
| GET | `/api/health/live` | No | Liveness probe |
| GET | `/api/health/storage` | No | Storage provider (cache/queue/pub-sub) health |

## Authentication

| Method | Endpoint | Auth | Description |
|--------|----------|------|-------------|
| POST | `/api/auth/register` | No | Register new user (audited as `user_created`); `security.registration` applies, `inviteToken?` is redeemed with the account (SPACES.md → Registration modes) |
| GET | `/api/auth/registration` | No | `{mode, firstAccount}`: the registration mode |
| POST | `/api/auth/login` | No | Login with credentials; a TOTP account without `totpCode` gets `401 { requiresTOTP: true }` (audited as `login` / `login_failed`) |
| POST | `/api/auth/login-mobile` | No | Login returning bearer token in response body (for native clients) |
| POST | `/api/auth/logout` | Yes | Logout and invalidate session |
| GET | `/api/auth/me` | Yes | Get current user info |
| GET | `/api/auth/ws-ticket` | Yes | Get a short-lived (60 s) token to sign a socket in: the gateway `auth` frame, or the `/voice` URL |
| POST | `/api/auth/passkey/register/options` | Yes | Generate WebAuthn registration options |
| POST | `/api/auth/passkey/register/verify` | Yes | Verify WebAuthn registration response |
| POST | `/api/auth/passkey/auth/options` | No | Generate WebAuthn authentication options |
| POST | `/api/auth/passkey/auth/verify` | No | Verify WebAuthn authentication response |
| POST | `/api/auth/totp/setup` | Yes | Setup TOTP 2FA |
| POST | `/api/auth/totp/enable` | Yes | Enable TOTP after verification |
| POST | `/api/auth/totp/disable` | Yes | Disable TOTP 2FA |
| POST | `/api/auth/link` | Yes | Redeem channel link code |

Login, login-mobile and register take an optional `returnTo`: a same-origin
path (one leading `/`, no `//`, no backslash, no whitespace or control
characters). Anything else is refused with 400; a valid one is echoed back as
`returnTo` in the response (`/` when none was sent).

## Idempotency keys

`POST /api/chat`, `POST /api/agents`, `POST /api/sessions`,
`POST /api/pipelines`, `POST /api/hooks` and
`POST /api/tools/:toolId/tools/:toolName/execute` accept an
`Idempotency-Key` header (or `X-Idempotency-Key`, at most 255 characters).
Keys are per user and per endpoint. Without the header nothing changes.

- First request: runs. A success (status below 400, no `error` field, and for
  tool execution no `result.error` / `result.success: false`) is kept for 24 h;
  a failure frees the key so a retry runs again.
- Retry after it finished: the stored status and body, with
  `Idempotent-Replayed: true` (a chat answer over 16k characters is replayed
  cut, naming the session that holds it). A chat retry does not add the message again or
  start a second turn.
- Retry while it still runs: waits for it up to ~20 s, then answers
  `409 { code: "idempotency_in_progress", status: "in_progress", sessionId? }`
  with `Retry-After: 5`. Retry with the same key later for the result.
- Same key, different request body: `422 { code: "idempotency_key_reused" }`
  (for sessions, `channelId` is ignored when comparing; for a chat, `turnId` is).

The claim lives in the shared kv store (the same mechanism as webhook delivery
ids, in-process only while the store is down) and is renewed while the work
runs; a crashed run frees its key after 15 minutes.

## Agents

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/agents` | List all agents |
| POST | `/api/agents` | Spawn new agent |
| GET | `/api/agents/:id` | Get agent details. Your own agent opens from any of your personal workspaces, and so do its `/events` |
| DELETE | `/api/agents/:id` | Stop and remove agent |
| POST | `/api/agents/:id/message` | Send message to agent |
| GET | `/api/agents/:id/events` | Get agent events (cursor-based: `?after=<seq>`) |

## Sessions

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/sessions` | List sessions |
| GET | `/api/sessions/search?q=<words>&limit=<1-50>` | Your chats of the current workspace whose title or messages contain every word ([rules](CHAT-CONTINUITY.md#search)): `{results: [{session: {id, title, updatedAt}, count, messages: [{id, role, createdAt, snippet: [{text, match}]}]}], hasMore}`, newest match first. `messages` holds at most the 3 newest of `count`, and is empty when only the title matches. `limit` defaults to 20. `422` without `q`, or over 200 characters |
| GET | `/api/sessions/:id` | Get session details |
| PATCH | `/api/sessions/:id` | Change `title`, `status`, `context`, `metadata`, `pinned`, or [set it aside](#snooze-and-settle): `snoozedUntil`, `settled` |
| GET | `/api/sessions/pull-requests` | The [pull requests](#pull-requests-and-settle-actions) linked to my chats of the current workspace |
| GET, POST | `/api/sessions/:id/pull-requests` | A chat's pull requests and what settling it did; link one `{url}` |
| DELETE | `/api/sessions/:id/pull-requests/:pullRequestId` | Unlink it |
| GET | `/api/sessions/:id/messages` | Get session messages. A row's `metadata.attachments` lists its files: `{type: image\|audio\|file, path, filename, mimeType, size, source: user\|assistant}` |
| POST | `/api/sessions/:id/restart` | Owner only. Send `{companion: boolean, deletePrevious: boolean}` for a fresh web chat. Companion requires the current supervisor ID and preserves the saved binding. The previous session is deleted only on explicit request. An ineligible or busy chat returns 409. |
| POST | `/api/sessions/:id/branch` | Start a new chat from a message: `{messageId}`. Answers the new session, which holds a copy of the conversation up to and including that message ([rules](CHAT-CONTINUITY.md#branch)). `409` with the reason when the chat cannot be branched there; `404` when it is not your own |
| POST | `/api/sessions/:id/attachments` | Upload files for a message (multipart `files`, ≤ 10 files of ≤ 10 MB): `{uploaded: [{path, name, size}]}`. Pass the paths as `fileRefs` of the message |
| GET | `/api/sessions/:id/apps/:appId` | The page of an [MCP App](MCP-INTEGRATION.md#mcp-apps-a-page-under-the-answer) of an answer (`metadata.mcpApps`): `{ html }`, read from its server; 409 when the server cannot give it |
| POST | `/api/sessions/:id/apps/:appId/call` | What an app's page asks of its server: `{method: "tools/call", params: {name, arguments}}` or `{method: "resources/read", params: {uri}}` → `{ result }`. Runs under the permission rules and waits for an approval they ask for; 409 when refused. Needs the chat scope |
| GET | `/api/sessions/:id/files?path=…` | One file of the session's folders. `type` is `text`, `image`, `audio`, `pdf`, `binary` or `too-large`; media come as `dataUrl`. `view=preview` answers a small copy of an image, `view=download` any file up to 10 MB as `type: download`. |
| GET | `/api/sessions/:id/files/access?path=…` | Check whether a path is readable in this session with `{readable: boolean}`. Uses the same session scope and OS permissions as the file view without reading content or listing directories. |
| GET | `/api/sessions/:id/guest-links` | [Guest links](GUEST-LINKS.md): `{enabled, links: [{id, createdAt, expiresAt, lastReadAt}], messages: [{id, linkId, guestName, content, createdAt}]}`, the live links and the guests' messages waiting for you |
| POST | `/api/sessions/:id/guest-links` | A read-only link to your personal chat: `{hours?}` (1 minute to 24 hours, default 24). Answers `{id, path, url, expiresAt}`, the only time the link is shown. Signed in to the app only; `403` in a space, for a group's or a room's chat, at protection level 3 or higher, or with `sessions.guestLinks` off; `409` past five live links |
| DELETE | `/api/sessions/:id/guest-links/:linkId` | Revoke a guest link. Signed in to the app only |
| POST | `/api/sessions/:id/guest-messages/:messageId` | Decide a guest's waiting message: `{status: "sent" \| "edit" \| "dismissed"}`. `sent` runs it as a turn marked as the guest's |
| GET | `/api/guest/session?after=<messageId>` | No sign-in, the link's token in `x-octipus-guest`: the shared chat's `{title, expiresAt, messages: [{id, role, content, createdAt}], waiting: [{id, content, createdAt}]}`, words only; `waiting` is this link's undecided messages. `404` for any link that does not work |
| POST | `/api/guest/messages` | No sign-in, the link's token in `x-octipus-guest`: leave the owner a message, `{name?, content}`. `429` over 5 a minute per link, or with 10 waiting in the chat |

## Verification

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/verification/:sessionId` | Get verification evidence and status for a session |

## Models

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/models` | List all models |
| POST | `/api/models` | Register new model |
| GET | `/api/models/:name` | Get model details |
| PATCH | `/api/models/:name` | Update model config |
| DELETE | `/api/models/:name` | Delete model |
| POST | `/api/models/:name/default` | Set as default model |
| GET | `/api/topics` | Get topic bindings and configuration |
| GET | `/api/models/health` | Check provider health |
| GET | `/api/models/cli/status` | CLI tool availability |
| GET | `/api/models/cli/quota` | CLI quota status |
| GET | `/api/models/providers/ollama/models` | List available Ollama models |
| GET | `/api/models/providers/litellm/models` | List LiteLLM models |
| GET | `/api/models/providers/:provider/known` | Known models for a provider |

### Own models (`/api/me/models`)

A user's own model rows, run with their own key ([SPACES.md → Own
models](SPACES.md#own-models)). Owner-only, admins included; another user's
model answers 404. Bodies are validated against an allowlist (400 otherwise).

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/me/models` | My models, with the allowed `providers` and the `topics` I may bind |
| POST | `/api/me/models` | Add a model (201) |
| PATCH | `/api/me/models/:slug` | Update one of my models |
| DELETE | `/api/me/models/:slug` | Delete one of my models |

## Roles

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/roles` | List all roles: tools, lane, description, prompt, critical rules, read-only flag |
| POST | `/api/roles` | Create a role (admin). Body: `{ role, systemPromptTemplate, toolIds, description?, coreToolIds?, criticalRules?, defaultTopic?, readOnly? }` |
| PATCH | `/api/roles/:role` | Update a role (admin). Every field optional; absent = unchanged |
| DELETE | `/api/roles/:role` | Delete a user-created role (admin). A role that ships with Octipus returns 400 |

A role's LANE is its `defaultTopic` resolved through `canonicalTopic` — the
model binding it runs on. Nothing selects a role out of a lane; a role is chosen
by an agent naming it in `spawn_child`, off its one-line `description`.



## Topics

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/topics` | List all topics with current model bindings and config |
| PATCH | `/api/topics/:topic/config` | Update topic config (executorModel, temperature, maxTokens) (admin) |
| PUT | `/api/topics/:topic/binding` | Set topic's primary/backup model binding (admin) |
| POST | `/api/topics/assign-all` | Bind one model as primary for all text topics (admin) |

## Hooks

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/hooks` | List all hooks |
| POST | `/api/hooks` | Create hook |
| GET | `/api/hooks/:id` | Get hook details |
| PATCH | `/api/hooks/:id` | Update hook |
| DELETE | `/api/hooks/:id` | Delete hook |
| POST | `/api/hooks/:id/toggle` | Toggle hook enabled state |

## Vault

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/vault` | List credentials |
| POST | `/api/vault` | Store credential |
| PATCH | `/api/vault/:id` | Update credential |
| DELETE | `/api/vault/:id` | Delete credential |
| POST | `/api/vault/:id/rotate` | Rotate credential |

## Pipelines

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/pipelines` | Create and start a pipeline from a template. Returns `202` with `{ pipelineId, sessionId }` as soon as the run has an id — the run itself continues in the background. |
| GET | `/api/pipelines` | List the user's pipeline runs of the request's workspace (`X-Octipus-Workspace`) and those without one; an admin gets every user's. `rootAgentId=` answers the run which that agent leads, in any personal workspace |
| GET | `/api/pipelines/:id` | Get pipeline detail with nodes |
| POST | `/api/pipelines/:id/stop` | Stop a running pipeline |
| GET | `/api/pipelines/:id/plan` | List the plan a `foreach` node iterates |
| POST | `/api/pipelines/:id/plan` | Append plan items (editable while running) |
| PATCH | `/api/pipelines/:id/plan/:itemId` | Edit or reorder a plan item |
| DELETE | `/api/pipelines/:id/plan/:itemId` | Drop a still-pending plan item |
| POST | `/api/pipelines/:id/pause` | Pause at the next node boundary |
| POST | `/api/pipelines/:id/resume` | Resume from the newest checkpoint, or from `fromSeq` (rewind) |
| GET | `/api/pipelines/:id/checkpoints` | List checkpoints (node-boundary snapshots) |
| PATCH | `/api/pipelines/:id/checkpoints/:seq` | Edit what the next node will read |
| GET | `/api/pipelines/templates` | List pipeline templates |
| POST | `/api/pipelines/templates` | Create pipeline template |
| PUT | `/api/pipelines/templates/:id` | Update pipeline template |
| DELETE | `/api/pipelines/templates/:id` | Delete pipeline template |

## Runs

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/runs/:sessionId/events` | The run log — one ordered stream of node, plan and tool events |
| GET | `/api/runs/:sessionId/trace` | The same log folded into spans, with per-span duration and cost |

## Skills

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/skills` | List domain knowledge skills. `workspaceId`: the one personal workspace the skill applies to, or `null` for all. `canMove`: the caller may change that |
| GET | `/api/skills/:id` | Get skill details |
| POST | `/api/skills` | Create custom skill; `workspaceId` (one of your personal workspaces, or `null`) says where it applies |
| PATCH | `/api/skills/:id` | Update skill. `workspaceId` moves it, `null` to all workspaces: only its owner (`403`), into an own personal workspace (`404`), and not a shared skill (`409`). Moving is no edit of the skill's text |
| DELETE | `/api/skills/:id` | Delete custom skill |
| GET | `/api/skills/usage?sessionId=` | What each skill is set to: `{ skills: [{ id, name, description, workspaceId, mode, available, alwaysEverywhere, alwaysWorkspaceIds }], workspaceId }`. `mode` is what counts in the chat, or in the selected workspace; `workspaceId` is that workspace, `null` for a chat in none. See [Selecting skills](skill-selection.md) |
| PATCH | `/api/skills/usage` | `{ skillId, mode: "automatic" \| "always" \| "session", sessionId?, workspaceId? }`. With `workspaceId`, `always` and `automatic` are for the chats of that workspace; a `sessionId` beside it is the chat it is set from (one of that workspace, else `404`), whose own choice goes |
| GET | `/api/skills/exchange/export?ids=a,b` | Export skills as one versioned JSON bundle with a content hash (unsigned: sign it offline with `octi plugin sign-skill-bundle`). See [Exchanging skills](SKILL-EXCHANGE.md#api). |
| GET | `/api/skills/exchange/registry?q=&tag=` | The configured skill registries' listings (`skills.registries`; none by default, then nothing is fetched): newest version per name, listed signature status, installed version and whether an update is available. See [Registries](SKILL-EXCHANGE.md#registries). |
| POST | `/api/skills/exchange/preview` | Read a bundle or the JSON of `GET /api/skills/export` (`{ bundle }`), a SKILL.md or that export's markdown (`{ skillMd }`), for admins an https bundle (`{ url }`), or a registry listing (`{ registry: { registry, name, version } }`): its skills in full, signature, trust verdict and name collisions. Writes nothing. |
| POST | `/api/skills/exchange/install` | Install a previewed source: `contentHash` from the preview and a decision (`skip`, `rename`, `replace`) for every collision; audited. `409` on an undecided collision or a changed source. |

These routes, the topic assignments and the skill proposals reach the skills of the selected workspace (`X-Octipus-Workspace`) and those that apply to all. `?allWorkspaces=true` reaches the caller's skills of every workspace.

## Persona

Per-user root agent persona — name, tone, narration volume, free-form self-facts — plus the per-arm voices that shadow it. Same controls as the `/persona` slash command (see [CHAT-COMMANDS.md](CHAT-COMMANDS.md#persona)) and the web `/persona` page. Writes delegate to `handlePersonaCommand` so validation matches across all three surfaces.

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/persona` | Resolved persona for the current user (name, pronouns, tone, narration, presetId, signaturePhrases, userFacts) |
| GET | `/api/persona/presets` | List shipped persona presets (`personas/*.yaml`) — no auth |
| PATCH | `/api/persona` | Update one or more of `{ name, tone, narration, presetId }` |
| POST | `/api/persona/facts` | Append a free-form self-fact (`{ fact }`, 4–280 chars) |
| DELETE | `/api/persona/facts/:idx` | Remove the N-th free-form fact (0-indexed across `extra:*`) |
| POST | `/api/persona/reset` | Restore Octipus default — drops custom name and facts |
| GET | `/api/persona/arms` | Per-arm persona bindings (`{ arms: { review: "terse-engineer" } }`); `{}` when no arm has its own voice |
| PUT | `/api/persona/arms/:role` | Shadow one arm's voice with `{ presetId }`. 400 with the reason for an unknown role/preset; for the root identity use `PATCH /api/persona` |
| DELETE | `/api/persona/arms/:role` | Clear it — that arm runs with no persona, as before |

## Tools

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/tools` | List registered tools |
| GET | `/api/tools/:id` | Get tool details |
| GET | `/api/tools/all` | All built-in and expanded MCP tool definitions |
| GET | `/api/tools/permissions` | User permission overrides |
| PUT | `/api/tools/permissions` | Set an override, optionally scoped with expiry |
| DELETE | `/api/tools/permissions/:toolId/:action` | Reset permission |
| POST | `/api/tools/:toolId/tools/:toolName/execute` | Execute a tool function |

An override body contains `toolId`, `action`, `level` (`ALLOW`, `ASK`, `DENY`),
optional `reason`, and optional `scope`. A scope requires a future `expiresAt`
and at least one of `sessionId`, `workspaceId`, `pathPattern`, `commandPattern`.
Scope conditions are combined; unavailable/mismatched scope evidence blocks.
A scoped ALLOW cannot overwrite an existing DENY (`409`); review that denial
first. Removing an override restores the manifest default, which may be ALLOW;
set ASK explicitly when the intent is to require approval.

Direct execution accepts `{ "args": { ... } }` and runs unattended. ASK returns
HTTP `409` with `code: "approval_required"`; other execution failures return
`400` with `code: "tool_execution_failed"`. An attended agent's descendants can
use the session's approval surface. MCP permissions use tool ID `mcp`, action
`<serverId>.<remoteToolName>`. Argument patterns constrain authorization, not
filesystem or shell isolation.

## Notifications

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/notifications` | List notifications (paginated): those of the active workspace and of none. `?workspace=all` lists every workspace's. Each has `workspaceId` and `workspaceName`, both `null` when it belongs to no workspace you can open |
| POST | `/api/notifications/:id/read` | Mark notification as read. `?workspace=all` finds it in every workspace, as the list does |
| POST | `/api/notifications/read-all` | Mark all notifications of the active workspace and of none read; with `?workspace=all`, those of every workspace you can open |

## Chat

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/chat` | Send a chat message. `projectPath` is the [project folder](MULTI-REPO.md#project-folder-of-a-chat) of a conversation that has no messages yet. It must lie in the workspace files or an additional path, or in the folders of the chat's [execution environment](EXECUTION_ENVIRONMENTS.md) when it has one, by default the default environment. A folder that cannot be used gets `400` with `code: "project_unavailable"`, and no conversation is made; a check that failed (database, disk) gets `500`, and one that differs from the folder of an existing conversation `409` with `project_conflict`. When the turn's own agent needs an action set to ASK, the request waits for an answer (`/api/chat/approve`), also from a client that cannot show the question: such a client needs those actions at ALLOW or DENY first. A program's turn (`oneShot: true` or `channel: "mcp"`) does not wait: ASK is refused at once, unless the chat's execution environment lets background work ask. A program that answers or watches `GET /api/permission-requests/pending` and `GET /api/chat/approvals/pending` itself sends `waitForApproval: true` as well: its turn then waits as any other. Interactive answers are replaced unless the body declares `renders: ["inline_ui"]` — a view by its text, an HTML block by a plain line. Your other connections learn the end of the turn on the gateway, as for `chat.send`: `chat.response` and `session.stats`, or `chat.error` for a message `/stop` dropped before it ran. `turnId` (1 to 64 characters, your own id) is echoed on `chat.sent`, `chat.response` and `chat.error`: a client that sends here and also listens uses it to show the answer once. `messageId` in the answer and in the event is the stored message, when there is one. The end of a program's turn carries `oneShot: true`: do not notify for it. A command that is answered at once (`/status`, `/help`, `/stop`) carries `control: true`, in the answer and on the event: it does not end a turn that runs. `notify: true` pushes to your phones when the turn ended ([Told on the phone](CHAT-CONTINUITY.md#told-on-the-phone)). An `Idempotency-Key` replay publishes nothing again, and neither does a message that answers an open question. `mode` (`queue`, `steer` or `auto`, as for `chat.send`; no `restart`; `null` is no `mode`) sends the message into a turn of yours that runs in the session: `steer` answers `{ delivery: "steered", messageId, reason? }` at once, or `{ delivery: "refused", reason }`; `auto` steers, or else waits and runs the message, whose answer then carries `delivery: "queued"` and `steerReason`, or `delivery: "ran"` when no turn was running; `queue` answers `queued` or `ran` the same way. A command answered at once (`control: true`) has `delivery: "ran"`, and an answer to an open question has no `delivery`. A message with `fileRefs` is never steered. A steered message the turn ends without reading stays in the conversation and is not queued again: send it again. Without `mode` the answer has no `delivery`. `model`, `toolsUsed`, `routedRoles` and `usage` are described below |
| POST | `/api/chat/approve` | Respond to an approval request. A vault draft can only be declined here. |
| POST | `/api/chat/approvals/{id}/secret` | Owner only. Complete the pending [vault draft](AUTHENTICATED-CONNECTIONS.md#an-agent-asks-for-a-key) with `{value, connect}` or `{username, password, connect}`. Only explicit `connect: true` enables the proposed API. Returns `{success: true}`. |

`model` (a registry name or a model id) runs this turn's root agent on that
model, before the session's `/model` choice and the topic binding; child agents
keep the model of their role. Unknown, disabled, not yours to use, an embedding
or media model, or bound to no text topic: `400 { error, code: "model_unavailable" }`, and no
session is created. The turn never moves to another model: if the conversation's
protection level or the channel rules the named model out, the reply is that
error; the same goes for a Companion supervisor or maintenance session, which
stays on its bound model. After the turn the session is compacted to fit the model that ran it, so
one turn on a model with a small context window can summarize a long
conversation for good. Compare models in fresh sessions (no `sessionId`).

A turn that did not succeed is also answered with `200`: `response` says why, and
`outcome` is `failed` or `cancelled`. `notStarted: true` says that nothing of it ran.
A success has neither field. When the model ran, the answer is in the conversation;
some refusals, such as a used-up session budget, leave nothing there.

Send an `Idempotency-Key` header to retry safely after a lost connection. The turn
goes on without its client, runs once, and the same key gets its answer for a day
(`Idempotent-Replayed: true`), also when it failed: to run it again, use a new key.
While it still runs, the retry waits up to 20 seconds and then gets
`409 { code: "idempotency_in_progress" }`. A request answered with an error status
leaves its key free.

Three booleans add facts about the finished turn, its child agents included
(`octipus eval` reads them). Without them a turn runs no extra query.

| Request | Adds to the response |
|---|---|
| `toolsUsed` | `toolsUsed`: the tool names called, in first-use order |
| `routedRoles` | `routedRoles`: the roles of the child agents |
| `usage` | `usage`: `{ inputTokens, outputTokens, totalTokens, modelCalls, toolCalls, toolErrors, models }`, `models` by registry name |

A field that could not be measured is left out, so read a missing one as "not
reported", not as zero: the turn failed, was stopped, blocked or cleared, a provider
reported no token counts (`usage`), or a CLI agent took part, whose own tool
calls Octipus does not record (`usage`, `toolsUsed`). A child agent still
running when the answer comes counts with what it has done by then. Not
counted: pipelines, compaction, failed model calls, the closing summary of a
run that reached its iteration limit, and model calls a tool makes itself
(vision, embeddings, image generation). `toolErrors` counts calls that failed,
not answers that report a problem (a missing parameter, a command's exit code).

## Companion threads

The project home's list, for the active personal workspace
(`X-Octipus-Workspace`). A thread is a Companion goal with its linked sessions, a
light thread, or a personal chat that belongs to no goal. A light thread is one
task in one session, without an outcome or criteria. Companion's own sessions are
never listed.

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/companion/threads?limit=` | The threads, grouped. `limit` (1 to 200, default 50) counts goals and chats separately |
| POST | `/api/companion/threads/:id/reviewed` | The owner has seen a goal's results: `{ through }`, the thread's `finishedAt`. Returns `{ id, reviewedAt }`. The mark never moves back. Chats have none: `404` |
| POST | `/api/companion/threads` | Start a light thread: `{ requestKey, title, request, projectPath? }`. `requestKey` is a UUID you choose. Without `projectPath` the thread starts in the workspace's [default repository](#workspace-project); `null` means no project folder. Returns `{ id, sessionId, actionId, title, state, revision }`. The same key and body return the same thread; another body gives `409`. Works with Companion off |
| POST | `/api/companion/threads/:id/done` | The owner marks a light thread done: `{ through }`, the `finishedAt` you saw, or `null`. `409` while work is queued, running or interrupted, or when `finishedAt` is newer or no longer the same kind (`null` or a time) |
| POST | `/api/companion/threads/:id/cancel` | Cancel a light thread (`{}`). Queued work is dropped and the running turn stops. If that fails, repeat the call: it stops what is left of the thread's work, never what you started in its session since |
| POST | `/api/companion/threads/:id/promote` | Make a light thread a full goal: `{ outcome, acceptanceCriteria }`. From then on it completes only with evidence. Work that has not started yet starts with both. If it has started, send the criteria to its session yourself |

`done`, `cancel` and `promote` return `{ id, kind, title, state, revision }`, also
when repeated. A full goal gets `409` for `done` and `cancel`; a chat gets `404`.

`GET` answers `{ observedAt, threads, total, limit, warnings }`. A thread has:

| Field | Meaning |
|---|---|
| `id`, `kind`, `title` | The goal's (`goal`), the light thread's (`thread`) or the session's (`chat`) |
| `group` | `needs_you`, `review`, `working`, `paused`, `idle` or `done`. The [first rule that matches](WORKSPACE_DESK.md#project-home) decides; threads come sorted in this order, newest first |
| `queued` | Accepted, but waiting to start. The group is `working` |
| `activity` | One sentence on why it is in this group. For queued work: what it waits for |
| `sessionId`, `sessions` | The session that decided it, and all of them (`{ id, title }`). `sessionId` is `null` when the goal itself decided, such as a decision it needs: open the goal (`/companion?goal=<id>`) |
| `finishedAt`, `updatedAt` | The end of the last finished run, and the last change |

`warnings` name what could not be read, such as pending requests.

The [workspace overview](#workspace-overview) counts the same groups for every
workspace at once.

## Documents

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/documents/upload` | Upload one or more documents |
| GET | `/api/documents` | List documents (with optional filtering by category/status) |
| GET | `/api/documents/:id` | Get document details |
| GET | `/api/documents/:id/raw` | Stream original file (with `?download=1` for attachment mode) |
| DELETE | `/api/documents/:id` | Delete document |
| POST | `/api/documents/:id/cancel` | Cancel document processing |

## Research

The core research endpoints (`/api/research`) are removed: deep research is
the example plugin `rust/plugins/research`, which a page and agents call as plugin
tools, and which runs through the plugin host API scopes `agent:run` and
`documents:write` ([PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md#host-api)).

## Tasks

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/tasks` | List user's tasks (`?status=`, `?due=today`, `?category=`, `?assigneeKind=`/`?assigneeRef=`, `?view=next` for next-action order with a `bucket` and `reason` each). Without `status`: every active task, then a page of done ones (see below) |
| GET | `/api/tasks/:id` | Get one task |
| POST | `/api/tasks` | Create a task (`parentId`, `blockedBy[]`, `estimate` optional; the to-do fields below; `quick` instead of `title` for a capture line) |
| PATCH | `/api/tasks/:id` | Update task; status is `open` / `in_progress` / `done` / `archived`; `parentId: null` and `blockedBy: []` clear the links; the to-do fields below |
| GET | `/api/tasks/my-day` | Today's My Day (`?tz=`): `{timezone, date, tasks, suggestions}` (see below) |
| POST | `/api/tasks/parse` | Preview a capture line without creating anything: `{text, tz?}` → the parse (see below) |
| DELETE | `/api/tasks/:id` | Delete task (its sub-tasks become top-level) |
| POST | `/api/tasks/:id/notes` | Link a note to the to-do: `{noteId}` (an existing note) or `{title}` (a new note made for it, that title as its first line) → `{note}` (a `linkedNotes` entry). Idempotent. See [Note ↔ to-do links](#note--to-do-links) |
| DELETE | `/api/tasks/:id/notes/:noteId` | Unlink a note from the to-do (the note and its line stay) → `{unlinked: true}`; `404` when there is no such link in reach |
| GET | `/api/tasks/role-agents` | The caller's role agents: task counts, on/off, `pipelineTemplate` (the template each task runs through, or null) |
| PUT | `/api/tasks/role-agents` | Turn a role agent on or off (`{role, enabled}`); with `enabled: true`, `pipelineTemplate` (an id or name) makes it run each task through that pipeline and `null` makes it work tasks itself. A template with a required parameter is refused |

**The unfiltered list.** `GET /api/tasks` with no `status` (and no `view`)
returns `{serverNow, tasks, done}`: `tasks` holds every active task (in
progress, then open; each by priority, due date, newest) followed by one page
of done tasks, most recently completed first. Finished tasks never push an
active one out of the list. `?doneLimit=` sets the page size (default 50,
0–500; `0` returns only the active tasks) and `?doneOffset=` where it starts.
`done` is `{total, offset, limit, hasMore}`: load more by asking again with
`doneOffset` advanced by `limit` while `hasMore` is true. Archived tasks are not
in this list; ask for them with `?status=archived`. `?status=X` returns one
page of that status (done and archived most recently finished first):
`?limit=` (default 200, at most 500) and `?offset=`, with
`page: {total, offset, limit, hasMore}` instead of `done`. That is how an
archived or completed view pages. Other filters (`due`, `category`, assignee) apply to both
parts. Clients that call it without parameters (the mobile app) keep working:
`tasks` is the same array shape as before.

To show a to-do list, use the unfiltered call, not one call per status:
`GET /api/tasks` gives **all** active to-dos (never cut at a page, unlike
`?status=open`) plus the 50 most recently done, and `?doneLimit=0` gives only
the active ones. For a "Completed" view, page the done ones with
`?doneLimit=50&doneOffset=50` and so on (each response repeats the active
tasks; take the ones with `status: "done"`), or ask for a larger first page
(`doneLimit` up to 500). `done.total` is the count for a "Completed (n)"
label.

A parent or blocker the caller cannot see, a self-link, or a parent loop is a
`400`. Only an active (open or in-progress) blocker blocks; a done one is
inert and stays in the array.

### To-do fields (star, order, My Day, repeat, due time, steps)

Every task row carries these (all present on every row; older clients may
ignore them). `important`, `myDayOn` and `sortOrder` are **the caller's own**
(per user, also in a space: each member has their own star, My Day and
order); the other fields belong to the task.

| Field | Type | Meaning |
|---|---|---|
| `important` | boolean | The caller's star (the Important list). Default `false` |
| `sortOrder` | number | The caller's manual order within a list, **ascending**; until they reorder, the task's default (minus its creation time in ms, so the newest is first). To move a task between two neighbours, PATCH the midpoint of their `sortOrder`s; to the top, the first one's minus 1. Any finite number |
| `myDayOn` | `YYYY-MM-DD` \| null | The day (in the caller's zone) they put it in My Day. It **is** in My Day only while that equals today's date there, so My Day empties itself at midnight; no write happens |
| `repeat` | object \| null | `{unit: "day"\|"week"\|"month"\|"year", interval: 1..365, weekdays?: [0..6], tz, anchorDay?}` (0 = Sunday, `weekdays` only with `"week"`). The server stamps `tz` (the IANA zone the series runs in) and, for month and year rules, `anchorDay` (the day of the month the series keeps: the 31st comes back on the 31st whenever a month has one; changing only the time, or the date to the day the anchor gives in a shorter month, keeps it). Read-only for clients: send a rule without them (or echoed back unchanged) |
| `repeatNextId` | uuid \| null | On a finished (done, or skipped = archived) repeating task: the occurrence that made |
| `dueAt` | ISO \| null | As before. **Due time:** a due *day* is stored as the last millisecond of that day in the user's zone (seconds `59`, ms `999`); any other value is a due *time*. Send a bare `YYYY-MM-DD` for a day, a full ISO instant for a time |
| `remindAt` | ISO \| null | As before: when the reminder fires (notification); a changed value re-arms it |
| `parentId` | uuid \| null | As before. A to-do's **steps** are its children (`parentId` = the to-do); create one with `POST /api/tasks {title, parentId}` and tick it with `PATCH {status: "done"}` |

Writing them (`POST` and `PATCH /api/tasks`, JSON):

- `important: boolean`, `sortOrder: number`, `myDay: true|false` (`null` on
  PATCH = false) set the **caller's own** layer. Any reader of the task may
  send them, a space viewer too; a PATCH with only these fields needs no
  write access and changes nothing anyone else sees. Clients send `myDay`,
  never `myDayOn`.
- `repeat`: a preset name (`"daily"`, `"weekdays"`, `"weekly"`, `"monthly"`,
  `"yearly"`), a rule object, or `null` to stop repeating. A bad rule is a
  `400` naming the problem. Writing `repeat` or `dueAt` re-stamps the anchor.
- `tz`: the client's zone, for `myDay` and a bare `dueAt` day in this request.

**Time zones.** "Today" in one request (My Day, a bare due day, capture) uses
the request's `tz` as given. Anything long-lived uses the user's stored zone
(`preferences.timezone`): a repeat series' `tz`, agent work, `/todo`,
reminders. Every `tz` a client sends on these routes is offered to the stored
zone by these rules (also `PUT /api/auth/timezone {timezone, source: "device"}`):

- never over a zone the user chose in Settings (`source: "user"`);
- **a fixed-offset zone (`Etc/GMT-1`, `Etc/UTC`, `UTC`, `GMT`) never replaces a
  named zone** (`Europe/Berlin` stays when a phone reports `Etc/GMT-1`); a
  named zone does replace a fixed one;
- otherwise a different zone replaces the stored one.

These rules are the condition of one database update, so a zone chosen in
Settings at the same moment is never replaced. A **bare offset** (`+05:30`,
`-0800`, `UTC+2`) is not a zone anywhere a zone is accepted: it is ignored as
`tz` and never stored (Postgres reads such a string with the opposite sign).
The mobile app sends an IANA fixed zone (`Etc/GMT-1`) for an offset.

A series is stamped with the stored named zone first, then a named request
zone, and only then a fixed offset (which ignores DST). `PUT /api/auth/timezone`
with `source: "user"` fixes the zone (devices stop changing it); `"follow"` sets
it and lets devices update it again. The answer is `{timezone, timezoneSource}`.
The mobile app, which can only send an offset, should send `tz` as it does and
read the stored zone from `GET /api/auth/me` `preferences.timezone`.

**Repeating to-dos.** When an occurrence of a series leaves the active set —
completed (`PATCH {status: "done"}`, an agent's `complete_task`/`update_task`)
or **skipped** (archived, or deleted: deleting an occurrence does not end the
series; to end it, set `repeat: null`) — the next occurrence is created
**exactly once**: a new open task with the same title, notes, list, priority,
assignee and rule, its steps copied open (deleted steps are not), each user's
star and order copied (not My Day), due one step on in the series' zone at the
same local time (repeated until it is today or later), `remindAt` moved by the
same amount. The finished row's `repeatNextId` names it. Completing again, or
two completions at once, never makes a second one; if the server fails to make
it at once, a sweep makes it within minutes. Setting the finished task back to
`open` (an Undo) deletes the next occurrence only while it is provably
untouched — still open, unclaimed, never edited, no comment, no step added or
ticked, nobody's star or order changed, and made less than 10 minutes ago —
and then clears `repeatNextId`; otherwise it stays.

**Agents and future occurrences.** An occurrence is not work before the start
of its due day in the series' zone for anything that picks work up by itself:
the role heartbeat skips it, the tasks tool's next view leaves it out, and
`POST /api/tasks/:id/checkout` with an `actor` (a runner) answers
`409 {reason: "not_due", dueAt}`. An explicit request is not stopped: the
user's own checkout (no `actor`), a runner sending `early: true`, and the
tool's `checkout_task` with `now: true` (when the user asked for it now) claim
it. The user can always edit or complete it.

**Lists.** A list is the `category` of its to-dos, plus lists made empty.
`GET /api/tasks/lists` → `{lists: [{name, open}]}` (`open`: open top-level
to-dos). `POST /api/tasks/lists {name}` makes an empty list (`409` if one of
that name exists in any case). `PATCH /api/tasks/lists {name, newName}` renames
it (every to-do in it moves; onto an existing name the lists merge) →
`{name, taskIds}`. `DELETE /api/tasks/lists?name=…` deletes it; its to-dos stay,
in no list → `{taskIds}`. `POST /api/tasks/lists/move {taskIds, name|null}`
puts to-dos in a list (the Undo of a delete). In a space these are the space's
lists, written by editors.

**Capture.** `POST /api/tasks` with `quick: "call dentist tomorrow 3pm !high
#personal"` (and `tz`) parses the line on the server and creates "call
dentist", due tomorrow 15:00 in `tz`, priority 3, list `personal`; any field
sent explicitly wins (`title` too). `POST /api/tasks/parse {text, tz?}` returns
the same parse without creating anything — `{title, due: {date, time} | null,
dueAt, priority, important, category, repeat, tokens: [{kind, text, start, end,
label}], timezone}` (`kind`: `due` `time` `repeat` `priority` `important`
`list`; `start`/`end` index the text) — for showing chips. The web, these two
routes and `/todo` share the [quick-add parser](../rust/crates/octipus-api/src/routes/tasks/quick_add.rs).

**Capture grammar** (English; conservative, so ordinary words stay words):

- **Marks**, read anywhere as whole words: `#list` (a letter first; matched to
  an existing list ignoring case and `-`/`_`), `!high` `!medium` `!low` `!1`–`!3`,
  `!!` (medium), `!!!` (high), `*` or `!important` (star). A lone `!` is text.
- **Dates**: today, tonight (20:00 unless a time is given), tomorrow (tmrw),
  day after tomorrow, a weekday name (the next one; today excluded), on/by/due
  + weekday (also short: fri), next + weekday (that day of next week), next
  week (Monday), (this) weekend, next month (the 1st), in 3 days / 2 weeks /
  a month, 2026-12-01, dec 5, 5th december (a past day this year means next
  year).
- **Times**: 3pm, 3:30 pm, 15:00, optionally after "at"; at noon, at midday,
  in the morning (09:00) / afternoon (14:00) / evening (18:00). A bare number
  ("at 7", "3 options") is never a time. A time alone is today while it is
  still ahead, else tomorrow.
- **Repeats** only with "every": every day / weekday / week / month / year,
  every 2 weeks, every other day, every mon and wed (first due on the next of
  those days still ahead, counting today until its time has passed). "Daily",
  "weekly" and the like are words.
- Dates, times and repeats are read only as a **clause at the end or the start
  of the line** (only spaces, commas, semicolons, colons or dashes between its
  parts and the edge): "Buy Sunday paper" and "Plan next week with Anna" stay
  titles. Nothing is read inside a URL, an e-mail address, a domain or a word
  ("Monday.com", "Today's").
- **Literal text**: "double quotes" or a backslash before a word keep it as
  text; the quotes or backslash leave the title. Clients take a chip back by
  quoting its text. A line that would leave no title is taken literally.

**My Day.** `GET /api/tasks/my-day?tz=Europe/Berlin` →
`{timezone, date, tasks, suggestions}`: `tasks` are those picked today, active
and done; `suggestions` are active top-level tasks not picked today, each a
task row plus `bucket` and `reason` — first those left in My Day on an earlier
day (`bucket: "earlier"`, reason "in My Day yesterday"), then the next-action
ranking's pressing ones (`doing`, `overdue`, `today`, `high`, `inbound`,
`upcoming`), at most 12.

### Note ↔ to-do links

A to-do can be linked to notes: notes **attached** to it, or the note **line**
it was made from. Every task row (`GET /api/tasks` in every form, `GET
/api/tasks/:id`, `GET /api/tasks/my-day`'s `tasks`, and the answers of `POST`
and `PATCH`) carries

| Field | Type | Meaning |
|---|---|---|
| `linkedNotes` | array | The notes it is linked to **that the caller can open**, oldest link first: `{id, title, slug, noteKind, noteDate, archived, anchor}`. `anchor` is set when the to-do was made from a line of that note (see below), null for an attached note. An archived note is listed with `archived: true`; a deleted one is gone. Empty when none |

and `GET /api/notes/:id` carries `linkedTasks`: the to-dos linked to the note
that the caller can open, `{id, title, status, dueAt, completedAt, repeating,
anchor}`.

**Making links.** `POST /api/tasks` takes `noteId` (link the new to-do to that
note) and, with it, `noteAnchor` (it was made from the line of that note that
carries this anchor). `POST /api/tasks/:id/notes {noteId | title}` attaches a
note to an existing to-do (`title`: a new note made for it). `POST
/api/notes/:id/todos {lines?}` makes to-dos of a note's task lines on the
server: every unticked `- [ ]` line that is not a to-do yet, or the 0-based
`lines` given (a ticked one then becomes a done to-do); each line gets its
marker and its link → `{tasks, marked}` (`marked: false` with a `reason` when
the note could not take the markers: the to-dos are then attached instead).

**Line markers.** A task line made a to-do ends in ` ^todo-<anchor>` (the
anchor: 6–16 lowercase letters and digits, random):

    - [ ] Call the dentist ^todo-k3x9qa2b

The marker names the link, never the to-do, so a note says nothing about a
to-do to a reader who cannot open it. A client that makes a to-do from a line
picks a new anchor, creates the to-do with `noteId` and `noteAnchor`, then
writes the marker into the line as an ordinary edit of the note (the web does
this; `409 {code: "anchor_taken"}` when that line is already another to-do).
Clients draw the marker as a chip and leave it out of titles and previews.

**Ticks follow each other**, change for change, never state for state:

- A to-do moved between done and not done (by anyone: the web, the mobile app,
  an agent), or restored from deleted, ticks or unticks its line on the
  server: a personal note by one UPDATE conditional on the text the server
  read (read again on a race), a space note merged into its live text. A
  client editing that note sees the new text on its next read; a save made
  from the older text is refused as `stale` (the web merges it with the change
  and saves again when the two do not touch the same text). In a space that
  takes the agent's note changes as proposals (`agent_edit_mode: suggest`), an
  **agent's** completion is proposed as an edit of the note (the line follows
  once a member accepts it), as all its note edits there are; a member's is
  written. A run of ticks on a closed space note is one revision.
- A tick that could not be written (the note busy, out of reach for a moment)
  is **owed**: the link remembers it and it is made when the note is next
  opened by someone who may write it (`GET /api/notes/:id`) or refreshed, so
  line and to-do always come back together.
- Any change of a note that ticks or unticks a marked line completes or
  reopens its to-do, **as the person who made the change and within their
  reach** (a to-do they cannot see is left alone; a guest's tick never
  completes an internal to-do): a save, a merged write, a restored revision,
  an accepted proposal, and each update typed in a live space note, as it
  reaches the server, in order. Only a line whose tick **changed** counts: a
  marker that only appears (a line just made a to-do) or only disappears (a
  line deleted) changes nothing. The audit names who: the user, the agent and
  its run, or an admin acting for the user.
- **One marker, one line, one link**: a save takes a marker that has no link
  in that note (copied from another note) or a second copy of a marker
  (a pasted line) off its line; the line stays a plain task line, which may
  become a to-do of its own. The save's answer is the text as saved.
- A **deleted** (archived) to-do is never brought back by a tick, and deleting
  one leaves its line as it is; restoring it to open unticks its line.
- **Repeating** to-dos: the line stays with the occurrence it was made from
  (ticked when that is done); its attached notes move on to the next
  occurrence (one link per series) and the note of its line is attached
  there. Deleting (skipping) an occurrence hands its links, line included, to
  the next one.
- **Deleting the line** leaves the to-do and its link (an undo brings the
  line's link back); **editing** the line keeps the link (the to-do keeps its
  own title).
- A **stale or offline** client: a save refused as stale writes nothing (the
  to-do's change stands); the web merges it and saves again, and a real clash
  asks the user.

**Who sees what.** Both ends of a link are always in one scope: a user's
personal to-dos and notes, or one space's (a personal note can never be linked
to a space to-do, nor a space note to a personal one). A link is made only by
someone who can write the to-do and reach the note there, and is shown only
through the reader's own access on each side: a space guest sees the linked
notes of their folders only and, from a note, the to-dos of their rooms only.
A remote member of a federated space reads the host's task rows without links.

**Live updates.** Every write to one of your personal tasks (yours, an agent's,
a repeat's), and every change to your own star / My Day / order (in a space
too), sends the gateway event `tasks.changed` with payload `{taskId}` to your
connections (subscribe to the pattern `tasks.changed`); refetch on it
(debounced) instead of polling. Space tasks send `task.changed` to the space's
subscribers as before.

## Recurring Tasks

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/recurring-tasks` | List recurring tasks |
| POST | `/api/recurring-tasks` | Create recurring task |
| PATCH | `/api/recurring-tasks/:id` | Update recurring task |
| DELETE | `/api/recurring-tasks/:id` | Delete recurring task |

## Email

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/email/send` | Send (gated). `to`/`cc`/`bcc` comma-separated, ≤ 50 recipients; `replyTo` threads it; `provider`/`account` pick the mailbox; `format: plain\|rich`; `originalAt` (where the quoted or forwarded original starts: only what is above it is formatted); `attachments: [{upload}\|{forward:{messageId, attachmentId}}]`, ≤ 20 files / 25 MB |
| POST | `/api/email/uploads` | Hold one file (`file`, multipart) for a mail being written; ≤ 25 MB; held 1 h, for its uploader only |
| DELETE | `/api/email/uploads/:id` | Let go of a held file |
| POST | `/api/email/snooze` | `{ids, wakeAt, provider?, threadId?, from, subject, snippet}`: archive now, back in the inbox unread at `wakeAt` |
| GET | `/api/email/snoozed` | Snoozed conversations, soonest first; `error`/`retryAt` when a wake failed |
| POST | `/api/email/snoozed/:id/unsnooze` | Bring it back now |
| POST | `/api/email/snoozed/:id/dismiss` | Let a snooze go: nothing is moved, the mail stays in the archive |
| GET/PUT | `/api/email/index` | The local header index: on/off (`{enabled}`; off deletes it) and per-mailbox status |
| POST | `/api/email/imap/message/:id/summarize` · `/reply-options` · `/draft` · `/task` | AI help for IMAP mail; 403 at protection level 3–4 unless the models are local |
| PUT | `/api/email/imap/triage/label/:id` | The caller's own label on an IMAP mail they can read |
| GET | `/api/mail/client/messages` | IMAP/POP3 list in the Email page's shape (`account`, `folder`, `q`, `unread`, `pageToken`, `limit`) |
| GET | `/api/mail/client/messages/:id` | One IMAP/POP3 message in the Email page's shape |
| POST | `/api/mail/client/messages/batch` | `{ids ≤ 100, action: read \| unread}` |
| GET | `/api/email/accounts` | Connected Google / Microsoft 365 mailboxes |
| GET | `/api/email/messages` | One folder page (`folder`, `q`, `unread`, `pageToken`, `limit` ≤ 50, `provider`, `refresh`) with stored triage and the inbox unread count |
| GET | `/api/email/thread/:threadId` | A conversation, oldest first, with cc and attachments |
| GET | `/api/email/message/:id/attachment/:attachmentId` | One attachment, always as a download (max 25 MB) |
| POST | `/api/email/messages/batch` | `{ids ≤ 100, action}`: archive, unarchive, trash, untrash, read, unread, star, unstar. Nothing is deleted for good |
| GET/PUT | `/api/email/triage/settings` | How "Triage inbox" runs: `scope`, `applyLabels`, `autoArchive`, `archiveCategories`, `instructions`, `skipDialog`, `auto` (automatic triage); GET adds `lastAuto` |
| POST | `/api/email/triage/preview` | `{items: [{id, unread}]}`: what a run would do and what the models are told. Asks no model |
| POST | `/api/email/triage/run` | Rows may carry `mailbox` (`google`, `google:<address>`, `imap:<id>`); `mailboxes` with `newest` runs over several. Start a background run over `items` or the `newest` N (202; 409 while one runs) |
| GET | `/api/email/triage/run` | The current or last run: progress, then the result |
| POST | `/api/email/triage/run/cancel` | Stop the current run |
| PUT | `/api/email/triage/label/:id` | The owner's label `{priority, category, item?}`; with `item` any mail can be labelled |
| GET | `/api/calendar/calendars` | The caller's calendars (own and shared), visibility preferences, `microsoftSharedAccess`; `?fresh=true` re-reads the providers |
| PUT | `/api/calendar/preferences` | `{ visible?: ["google:<id>"], hideDeclined? }`; only the given fields change |
| GET | `/api/calendar/events` | `from`, `to` (≤ 93 days): events of the visible calendars; `partial`, `failedCalendars`, `truncated` |
| POST | `/api/calendar/events` | Create (`provider`, `account?`, `calendarId?`, `reminderMinutes?`, `recurrence?`, `timeZone?`, `title`, `start`, `end`, `allDay`, `location?`, `description?`, `attendees?`, `confirm: true`) |
| PATCH | `/api/calendar/events/:id` | Change; fields left out are unchanged; `attendees` is the complete new guest list; `scope: "all"` changes the whole series; `account?`; 409 with `attendees` unless `notifyAttendees: true` when the event has guests |
| DELETE | `/api/calendar/events/:id` | Body `{ provider, account?, calendarId?, confirm: true, notifyAttendees?, scope? }` |
| GET | `/api/calendar/events/:id/details` | `provider`, `account?`, `calendarId?`: whole description, guests with answers, reminder, the series' recurrence |
| POST | `/api/calendar/freebusy` | `{provider, account?, attendees ≤ 20, from, to ≤ 8 days}`: busy and failed per guest, and the caller's own busy time |
| POST | `/api/calendar/events/:id/respond` | `{ provider, account?, calendarId?, response: accepted \| tentative \| declined }` |
| GET | `/api/me/calendar-feed` | Whether the caller has a calendar feed link: `{active, createdAt, lastReadAt}` |
| POST | `/api/me/calendar-feed` | Make a new link, ending the old one: `{path, url}` (`url` when a public address is configured). Login session only; the link cannot be read back |
| DELETE | `/api/me/calendar-feed` | Remove the link. Login session only |
| GET | `/api/feeds/calendar/{token}.ics` | The feed (`text/calendar`), no sign-in: the token is the key ([what is in it](CALENDAR.md#calendar-feed-your-octipus-work-in-another-calendar-app)) |
| POST | `/api/email/triage` | Run email triage (`items`, `autoArchive`, `applyLabels` → Gmail label / Outlook category `Octipus/<category>`) |
| GET | `/api/email/categories` | The user's triage categories and the presets |
| PUT | `/api/email/categories` | Save the user's categories (`{categories: {name: description}}`, `null` resets) |
| POST | `/api/email/message/:id/save-draft` | Save a reply (`{body}`) as a draft in the mailbox, threaded under the message; nothing is sent |

## Onboarding

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/onboarding` | What is already set up, for the setup guide (models, CLI tools, areas, mailbox, chats, heartbeat, permissions, role agents, templates, saved progress). Install-wide details for admins only |
| PUT | `/api/onboarding/progress` | Save the guide's progress (`dismissed`, `useCases`, `answers` without secrets, `completed`) |
| PUT | `/api/onboarding/standing-instructions` | Write (or append to) the pinned user-level `heartbeat` note (`{body}`) |
| GET | `/api/onboarding/import` | Administrators: MCP servers and instructions of Claude Code, Codex, Cursor and OpenClaw on this machine, without credentials. Creates nothing. See [MCP](MCP-INTEGRATION.md#import-from-claude-code-codex-cursor-or-openclaw) |
| POST | `/api/onboarding/import` | The same for a pasted configuration file (`{text}`, JSON, JSON5 or TOML, up to 1 MiB) |

`GET /api/onboarding` reports `models.chatAssigned` for the caller's ordinary
personal chat, `models.textReady` for all five primary install text assignments,
`models.backgroundAssigned` for the install background lane, and
`models.embeddingReady` for the embedding assignment. These flags describe
configuration. Use the model connection test and the knowledge readiness API
for their respective checks. The summary keeps model names and connection
details admin-only and never returns personal connection details.

The admin summary includes enabled status, model IDs and server addresses
for install Ollama rows in `models.ollamaModels`. A progress write with
`completed: false` clears `completedAt`. Omit `completed` to preserve it.
`models.modelConfigs` gives administrators the provider, model ID, enabled
status and a connection override flag for each install row. The summary
provides a chat probe target only when the guide can check the saved connection.

## Heartbeat

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/heartbeat/me` | The caller's heartbeat: `enabled`, `intervalMinutes` (null = the server's), `watchEmail`, `watchEmailSince`, the server settings, the connected mailbox, whether standing instructions exist, and the last 10 outcomes of the inbox watch |
| PUT | `/api/heartbeat/me` | Change them: `enabled`, `intervalMinutes` (5–1440, `null` resets), `watchEmail` |

## Capabilities

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/capabilities` | List available capabilities and status |

## SAML & SSO

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/saml/:orgSlug/metadata` | Retrieve organization SAML metadata |
| POST | `/api/saml/:orgSlug/acs` | Organization SAML assertion consumer service |

## SCIM (System for Cross-domain Identity Management)

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/scim/v2/Users` | List users |
| POST | `/api/scim/v2/Users` | Create user in the token's org (a member with that `userName` is returned as-is; one held outside the org is 409 `uniqueness`) |
| GET | `/api/scim/v2/Users/:id` | Get user |
| PATCH | `/api/scim/v2/Users/:id` | Apply supported SCIM user updates; `userName`/`emails` only on an account the org alone holds (no other org, not an install admin, no own password), else 403 |
| DELETE | `/api/scim/v2/Users/:id` | Remove the user from the token's org; deactivate when no other org holds them |
| GET | `/api/scim/v2/Groups` | List groups |

## Organizations & Admin

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/admin/orgs` | List organizations (admin) |
| POST | `/api/admin/orgs` | Create organization (admin) |
| GET | `/api/admin/users` | List all users (admin) |
| POST | `/api/admin/users` | Create user (admin) |
| PATCH | `/api/admin/users/:id` | Update user (admin) |
| GET | `/api/admin/quotas` | List usage quotas (admin) |
| GET | `/api/admin/quotas/:userId` | Get user quota details (admin) |
| PATCH | `/api/admin/quotas/:userId` | Update user quota overrides (admin) |
| DELETE | `/api/admin/quotas/:userId` | Clear user quota overrides (admin) |
| POST | `/api/admin/impersonate/:userId` | Start impersonation session (admin) |
| POST | `/api/admin/impersonate/stop` | Stop impersonation session |
| GET | `/api/admin/impersonate` | List recent impersonation sessions (admin) |
| GET | `/api/admin/audit` | Audit log (admin) |
| GET | `/api/admin/permission-requests` | Pending tool permission requests of every user (admin); a space's requests only for its members |
| POST | `/api/admin/permission-requests/:id/resolve` | Answer someone else's permission request: `{approved, reason}` (reason required, audited) |
| GET | `/api/admin/approvals` | Pending root-agent approvals of every user (admin); a space's only for its members |
| POST | `/api/admin/approvals/:id/resolve` | Answer someone else's approval: `{approved, reason, response?}` (reason required, audited) |
| GET | `/api/admin/group-channels` | Every group-channel enrolment (admin) |
| PATCH | `/api/admin/group-channels/:id` | Change an enrolment's mode, quiet hours, rate limit or `listenIn` (admin, audited) |
| DELETE | `/api/admin/group-channels/:id` | Remove an enrolment (admin, audited) |

Requests and approvals are answered by their requester on every other path
(REST and the gateway); these two routes are the admin's only way to answer
for someone else.

### My workspaces and organizations

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/me/workspaces` | My personal workspaces (the default one is created on first access); spaces are listed under `/api/spaces` |
| GET | `/api/me/workspaces/overview` | What waits and works in every workspace and space I can open: see [below](#workspace-overview) |
| GET | `/api/me/needs-you` | The threads of all my workspaces that need me: see [below](#needs-you) |
| GET | `/api/me/sessions/:id/workspace` | Where a session is that I can open: `{ sessionId, sessionKind, workspace: { id, name, kind, isDefault } }`, `sessionKind` being `chat` or `room`. Everything else is the same `404`, whether it exists or not |
| POST | `/api/me/workspaces` | Create one: `{slug, name, isDefault?}` (201) |
| PATCH | `/api/me/workspaces/:id` | Rename: `{name}`; turn [full traces](OBSERVABILITY.md#full-traces) on or off for a personal workspace of mine: `{fullTrace}` (either or both). Without a [shell sandbox](OBSERVABILITY.md#full-traces) on the server, agents of other users can read the traces |
| POST | `/api/me/workspaces/:id/default` | Make it my default workspace |
| GET | `/api/me/workspaces/:id/deletion` | What deleting it does, or how far that is: see [below](#deleting-a-workspace) |
| POST | `/api/me/workspaces/:id/deletion/stop` | Stop the work in it without deleting it |
| DELETE | `/api/me/workspaces/:id` | Delete one of my personal workspaces and everything in it: `{digest, name}`, see [below](#deleting-a-workspace) |
| POST | `/api/me/workspaces/:id/transfer` | Give it to another user: `{recipientUserId}` or `{recipientUsername}`; its content moves with it, except its [instructions, repositories and models](#workspace-project), which are deleted |
| GET, PUT | `/api/me/workspaces/:id/settle-actions` | What a settling session of a personal workspace of mine does: see [below](#pull-requests-and-settle-actions) |
| GET, PUT | `/api/me/workspaces/:id/project` | Instructions, repositories and models of a personal workspace of mine: see [below](#workspace-project) |
| GET | `/api/me/workspaces/:id/model-options` | What can be chosen as `models` there, and the general settings: see [below](#workspace-project) |
| GET | `/api/me/orgs` | My organization memberships |

#### Workspace project

What the owner sets for the work of a personal workspace. Another user's
workspace and a shared space get `404`. Agents have no tool for it. An API token
with scopes needs `api:write` to save (`403` otherwise), because the instructions
steer every new conversation and the models decide what it costs.

`GET` answers `{ workspaceId, instructions, revision, updatedAt, repos, models }`. Before
the first save `revision` is `0`, `updatedAt` is `null` and the rest is empty. A
repository has:

| Field | Meaning |
|---|---|
| `rootPath`, `name` | The folder with links resolved, and its last part |
| `baseBranch` | A branch name or `null` |
| `isDefault` | New threads and Companion sessions start here. At most one |
| `available`, `reason` | Whether new work can start in the folder now, and if not, why |

An entry of `models` is one [model the workspace sets](MODEL-ROUTING.md#models-of-a-workspace).
What has no entry uses the general setting:

| Field | Meaning |
|---|---|
| `scope`, `name` | `topic` with `build`, `everyday`, `verify`, `research` or `background`, or `role` with the name of a role |
| `slot` | `primary`, `backup` or `executor`; only `primary` for `background` and for a role |
| `modelName` | The registered name of the model |
| `available`, `reason` | Whether it can be used now, and if not, why. Turns that need it fail with that reason |

`PUT` takes `{ expectedRevision, instructions?, repos?, models? }`, `repos` being a
list of `{ rootPath, baseBranch?, isDefault? }` and `models` one of
`{ scope, name, slot, modelName }`, each scope, name and slot once. Each part you send replaces the stored
one, and the answer is as for `GET`. When someone saved in between it is `409` with
`code: "revision_conflict"`, unless everything you send is stored already, so a
repeated request is safe. What breaks a rule gets `400` with a sentence and a
`code`:

| `code` | Rule |
|---|---|
| `instructions_too_long` | At most 16,000 characters |
| `too_many_repos` | At most 50 repositories |
| `several_defaults` | One default |
| `duplicate_repo` | Each folder once, after links are resolved |
| `folder_unavailable` | A new folder exists and is one a new [chat may use](MULTI-REPO.md#project-folder-of-a-chat), with the default execution environment if there is one. A stored one that went away may stay |
| `invalid_branch` | A valid branch name |
| `model_unavailable` | A new model is one you can use, is turned on and can chat. A stored one that is not any more may stay |
| `unknown_role` | The role of a new entry exists |

`GET .../model-options` answers `{ topics, roles, models }`: per topic
`{ topic, label, primary, backup, executor, slots }` with the names that apply without
a setting of the workspace (`null` for none) and the slots you can set, the roles as `{ role, topic }`, and the
models you can choose as `{ name, modelId, provider }`.

[Multi-repo workflows](MULTI-REPO.md#instructions-and-repositories-of-a-workspace)
says which conversations use them.

#### Deleting a workspace

Deleting a personal workspace deletes everything that belongs only to it. The
owner sees what that is and agrees to it first. The default workspace cannot be
deleted. Shared spaces have their [own rules](SPACES.md).

`GET /api/me/workspaces/:id/deletion` answers
`{ workspaceId, name, digest, counts, files, stays, running }`:

| Field | Meaning |
|---|---|
| `counts` | What is deleted, as `{ kind, count }` without zeros: `chats`, `runs` (sessions of schedules and other automatic work), `notes`, `documents`, `tasks`, `taskLists`, `memoryFacts`, `skills`, `skillProposals`, `artifacts`, `schedules`, `pipelines`, `secrets`, `mailAccounts`, `mailMessages`, `contacts`, `cases`, `records`, `recordsElsewhere` (records of its types that are filed in another workspace), `recordTypes`, `repositories`, `environments`, `companionGoals`, `channelLinks`, `shareLinks`, `worktrees` (of its agents and pipelines, with the files in them that Git ignores) |
| `files` | `{ count, bytes, complete }` of the workspace's folder and documents, without what stays. `complete` is `false` when there are more than were counted, some could not be read, or the data folder is not there. Then `stays` may lack a repository; it stays all the same |
| `stays` | What is not deleted, as `{ kind, label?, count? }`: `global_entries` (they apply to every workspace), `repository` (every Git repository, also one in the workspace's folder or an upload, and folders in them that something else uses, or the link there that leads to one), `scan_folder`, `shared_folder` (the folder `default`, which work without a workspace uses too), `worktree` (it holds changes nobody committed or a repository of its own, or something else works in it; it stays also when that changes later), `linked_folder` (the workspace's folder is a link to it; the uploads and tool results of its chats there stay too. The link goes, unless something else works in a folder by its path), `documents_elsewhere` (`count` documents in a folder outside the current documents folder), `branches` (made for its worktrees), `remote_files` (on the machine of an SSH environment), `learned` (profile facts, and proposed skills that apply to all workspaces), `global_schedule` (goes on in a new chat of the default workspace), `usage_history` and `audit_history` (without content), `vendor_history` (what command-line agents keep), `backups` |
| `running` | `{ chats, agents, pipelines, jobs, scans, companion }`: what is stopped first. `agents` and `pipelines` include what its schedules started in chats of other workspaces, and a schedule's run that waits for such a chat; other work of those chats goes on. `scans` are scans of its folders, which end at their next file |
| `digest` | Stands for the name, the entries, when they were changed, the number and size of your files, and the worktrees that go and those that stay. A new message, arriving mail, an automatic run and running work do not change it: what arrives until the end is deleted too |

`DELETE /api/me/workspaces/:id` takes `{ digest, name }`, `name` being the
workspace's name as the owner typed it. It answers `202` with
`{ workspaceId, name, state, left, failing }` as soon as the agreement is stored, and the
server goes on by itself. From then on `GET .../deletion` answers the same shape:

| `state` | Meaning |
|---|---|
| `stopping` | Running work is being stopped, which can take 25 seconds. If it does not stop, or the server is restarted, nothing is deleted: the workspace is as before, without the work that did stop, and `GET` shows what a deletion does again |
| `deleting` | The entries are being deleted. There is no way back |
| `cleaning` | The entries are gone and files are being removed, also after a restart. `left` has the paths of what could not be removed yet, up to 20 and then how many more. `Settings: execution environments` in it stands for the workspace's environments. A worktree that got uncommitted changes after you agreed is there too, until you commit or remove them. While a disk is not there, `left` has the folders and documents of the workspace on it |
| `done` | Finished. Files that cannot be removed in 7 days and at least nine tries are given up and stay in `left`. `left` also names what stays because something else began to use it after you agreed, with `(something else uses it now)`, again up to 20 and then how many more. A file that running work wrote at the last moment is removed a minute later; if that fails the state is `cleaning` again. When even looking for late entries and files fails, `left` says so |

A step that fails is tried again by itself, 2, 4, 8 minutes and so on after the last
try, and every six hours in the end. The files have their own count, from when they
begin to go.
What is on a disk that is not there is tried again too; everything else is removed.
`failing` is `true` after three tries, and when something was given
up. A schedule of the workspace does not start any more, also when its owner runs it. The server log says why.

A repeated `DELETE` changes nothing and answers the state, `200` once it is `done`.
Without an answer ask `GET` what happened. The server keeps the state for 30 days,
and `GET /api/me/workspaces` lists it in `deletions` if there is any.

`POST /api/me/workspaces/:id/deletion/stop` stops the running work, waits up to 10
seconds and answers what `GET` does. Nothing is deleted and new work can start.
What was stopped says that the owner stopped it. Use
it when agents keep changing the content while you read what is deleted.

| Status | `code` | When |
|---|---|---|
| `400` | `cannot_delete_default` | It is the default workspace |
| `400` | `confirmation_required` | `digest` or `name` is missing |
| `400` | `name_mismatch` | Compared exactly, without the spaces around it |
| `403` | `in_person_required` | An API token, an agent, the MCP server or an admin acting as the user asks. This holds for all three routes |
| `404` | `workspace_not_found` | Not a personal workspace of the caller |
| `409` | `content_changed` | Something was added or changed since. `preview` has what `GET` answers now |

A request with `X-Octipus-Workspace` naming the workspace gets
`404 workspace_denied`. For its owner the answer also has `deletion`: `deleting`
while it can still come back, then `deleted`. The deletion routes answer whichever
workspace is named.

Files in `.octipus` of a repository go when Octipus made them for one of its chats:
uploads, long tool results, generated images and speech. One stays when a chat, note,
artifact, to-do, comment, remembered fact, record or schedule names it that is not
deleted, or when a chat of another workspace works in it.

An API token with scopes needs `api:write` to create, change or give away a
workspace, and to make one the default.

#### Workspace overview

`GET /api/me/workspaces/overview` answers `{ workspaces, warnings }`, whichever
workspace is active. Archived workspaces and spaces are left out.

| Field | Meaning |
|---|---|
| `id`, `name`, `kind`, `isDefault` | `kind` is `personal` or `shared` |
| `needsYou`, `working` | The sizes of these groups in the workspace's [threads](#companion-threads), without the `limit` of that list. `null` for a shared space: threads are personal, so nothing is known there, which is not the same as none |
| `lastActivity` | The last change to one of your goals or chats there, without Companion's own conversation and group chat threads; in a space also to a room you can enter. `null` when there is none |

`warnings` name what could not be read, as in the thread list. The counts may then
be too low.

#### Needs you

`GET /api/me/needs-you` answers `{ items, warnings }`, whichever workspace is
active: every [thread](#companion-threads) of my personal workspaces that is in
the `needs_you` group, newest first, each with its `workspaceId`. A warning
means the list may be short. Today, the bell and the desktop tray show this
list.

#### Snooze and settle

`PATCH /api/sessions/:id` with `{ snoozedUntil }` (a time to come, or `null`)
sets a session aside until then; `{ settled: true }` says you are done with it,
`false` takes that back. Setting one clears the other. A new message ends
`settled`; a snooze ends at its time. A snoozed or settled chat leaves the
`needs_you` group, except while it waits for an answer. The retention sweep
(`sessions.retentionDays`) counts a snoozed session as idle only from the end of
its snooze.

In the session list, a session that is not kept and has nothing going on is
shown as settled after 7 days without a change.

#### Pull requests and settle actions

A chat is linked to a pull request on GitHub when one of its agents opens it
with `github.pr_create` or with `gh pr create` in `shell.run`, or when its
owner links it. From an agent's command, only the address that ends the output
is linked, and nothing from a `gh pr create` with `--dry-run` or `--help`. By
hand: `POST /api/sessions/:id/pull-requests` `{url}`, where `url` is
`https://github.com/<owner>/<name>/pull/<number>` (`400` otherwise; at most 20
per chat). Linking a linked one checks it again. A pull request that a coding
CLI opens with its own tools is not seen, so link it by hand. Other forges are
not supported.

`GET /api/sessions/:id/pull-requests` answers `{ pullRequests, settleLog }`;
the two other routes answer `{ pullRequests }`. A pull request is `{ id,
sessionId, repo, number, url, source: agent | user, state: open | merged |
closed, title, checkedAt, checkError, mergeOutcome: settled | kept | earlier |
null }`. Only the chat's owner reads or changes them.

Octipus asks GitHub about an open one every 5 minutes (every hour after a week,
every 6 hours once it is closed), 30 at most in one pass, with the owner's
access:

- a chat in a shared space: the space's [GitHub connection](SPACES.md);
- else the owner's [API connection](AUTHENTICATED-CONNECTIONS.md) to
  `https://api.github.com` (it needs `GET`);
- else, for an administrator only, the server's `gh` login.

`checkError` says why a check failed. It is tried again an hour later.

The chat settles when one of its pull requests merged and none is open. It
waits while it is working or needs its owner: an agent or pipeline running,
planning, paused or waiting for approval, a failed last run, a failed pipeline
that no run has succeeded after, a blocked plan step, a paused chat, or a
pending permission request or approval. A kept (`pinned`) chat is not settled,
and one that an open goal supervises waits for the goal. A merge is noted as
`earlier` and settles nothing when it happened before the link (by GitHub's
`merged_at`; a minute is allowed, ten for a link an agent made), before the
owner's last own message in the chat (a turn a monitor or a schedule started is
not theirs), or before they unsettled, snoozed or reactivated it.

`GET` and `PUT /api/me/workspaces/:id/settle-actions` `{ cleanWorktrees,
stopProcesses }` choose what a settling chat of a personal workspace also does.
Both are off by default; `PUT` needs `api:write`. They run when the owner
settles a chat (`settled: true`), when a merge settles it, and when the 7-day
idle sweep completes it. A kept chat, or one with a run still going, is left
alone. `settleLog` lists what was done, skipped or failed.

- `stopProcesses` stops the commands the chat started with
  `shell.run_background` (`SIGTERM` to the process group, `SIGKILL` 3 seconds
  later). Octipus knows those it started since it last started itself.
  Commands run over SSH are not stopped.
- `cleanWorktrees` removes the worktrees made for the chat's agents. One stays
  when it has uncommitted changes, untracked or ignored files (build output
  included), submodules or another repository inside it, files marked
  `skip-worktree` or `assume-unchanged`, or a commit that is neither on a remote, nor merged
  into the repository's checked-out branch, nor the head of the chat's merged
  pull request. Branches are never deleted.

## Spaces

Shared workspaces ([SPACES.md](SPACES.md)). A caller who is not a member gets
404 for every space id; a member whose role lacks the action gets 403
(`forbidden_role`); `last_owner`, `space_full`, `archived`,
`not_purgeable` and `funding_off` answer 409. Bodies reject unknown fields (422).

| Method | Endpoint | Who | Description |
|--------|----------|-----|-------------|
| GET | `/api/spaces` | any user | My spaces with my role |
| POST | `/api/spaces` | per `spaces.creation` | Create a space `{name}`; the caller becomes its owner |
| GET | `/api/spaces/:id` | member | Name, my role, member count, archived, `funding`, `sponsorUserId`, `sponsorModels` |
| PUT | `/api/spaces/:id/funding` | owner | `{mode?: "own" \| "unattended" \| "sponsored", sponsor?: "me" \| null, sponsorModels?}`; only the sponsor sets `sponsorModels` (their own model rows) |
| GET | `/api/spaces/:id/budget` | member | The space's budgets with this period's spend; the member cap with my own share |
| PUT | `/api/spaces/:id/budget` | owner | `{kind: "space" \| "space_member", period: "day" \| "month", limitUsd: number \| null, warnRatio?}`; `null` removes it |
| PATCH | `/api/spaces/:id` | owner | Rename `{name}` |
| POST | `/api/spaces/:id/archive` | owner | Make read-only and stop its agents |
| POST | `/api/spaces/:id/unarchive` | owner | Undo archive |
| DELETE | `/api/spaces/:id` | owner | Delete for good; only archived for `spaces.purgeAfterArchiveDays` |
| GET | `/api/spaces/:id/members` | member | `{userId, username, role, joinedAt}` |
| PATCH | `/api/spaces/:id/members/:userId` | owner | Change role `{role, scope?}`; `scope` = `{rooms, folders}` for guests (SPACES.md → Guests) |
| DELETE | `/api/spaces/:id/members/:userId` | owner, or self | Remove a member, or leave |
| GET | `/api/spaces/:id/invites` | owner | Invites (never the token) |
| POST | `/api/spaces/:id/invites` | owner | `{role, scope?, expiresInHours?, maxUses?}` → `{id, token, role, expiresAt, maxUses}`; the token is shown once |
| DELETE | `/api/spaces/:id/invites/:inviteId` | owner | Revoke an invite of this space |
| GET | `/api/spaces/:id/activity` | member | Audit rows of the space, newest first; `?limit=&before=` |
| PUT | `/api/spaces/:id/agent-edit-mode` | owner | `{mode: "suggest" \| "direct"}`: whether the agent's note writes become edit proposals |
| GET | `/api/spaces/:id/file-leases` | member | Live file leases ("Ben is editing"): `{path, holderUserId, holderName, holderKind, expiresAt}` |
| POST | `/api/spaces/:id/file-leases` | editor, owner | `{path, renew?}` take (or renew) the lease on a space file; 409 `lease_held` with `heldBy` when someone else has it (or a directory above it, or a file under it) |
| DELETE | `/api/spaces/:id/file-leases?path=` | member | Release your lease |
| GET | `/api/spaces/:id/github` | member | Whether the space has a GitHub token: `{connected, connectedBy, connectedAt}`; never the value |
| PUT | `/api/spaces/:id/github` | owner | `{token}`: store the space's GitHub token (replaces the previous one) |
| DELETE | `/api/spaces/:id/github` | owner | Remove it → `{removed}` |
| GET | `/api/spaces/:id/connections` | member | [Project connections](PROJECT-CONNECTIONS.md): `{connections, canSetUp}`, each `{id, name, transport: "stdio" \| "http", protectionLevel, callTimeoutSeconds, changeTtlHours, state, tools, proposeTools}`. `state`: `active`, `paused`, `archived` (the space), `orphaned` (whoever set it up is no longer administrator and owner); `tools` and `proposeTools`: the names released for reading and for proposing. A guest gets an empty list. No answer contains the address or login; 409 `connection_unavailable` tells an administrator who is owner the kind of problem and at most the host |
| POST | `/api/spaces/:id/connections` | administrator who is owner | `{name, protectionLevel: 1-4, callTimeoutSeconds?, endpoint}` → the connection, all tools blocked. `endpoint`: `{transport: "stdio", command, args?, env?}` or `{transport: "http", url, headers?}`. All changes of connections need a signed-in session (403 `in_person_required`) |
| PATCH | `/api/spaces/:id/connections/:connectionId` | owner | `{name?, protectionLevel?, callTimeoutSeconds?, changeTtlHours?: 1-720, paused?}` |
| DELETE | `/api/spaces/:id/connections/:connectionId` | owner | Remove it with its address and login; its open changes are stopped |
| PUT | `/api/spaces/:id/connections/:connectionId/endpoint` | administrator who is owner | `{endpoint}`: replace the program or address and the login; open changes are stopped |
| GET | `/api/spaces/:id/connections/:connectionId/tools` | owner | Connects and lists what the server offers: `{tools: [{name, state, hash, definition, releasedDefinition, releasedMode, check}]}`. `state`: `blocked`, `read`, `propose`, `changed` (blocked, the server changed it), `gone`. 409 `connection_unavailable` when it cannot be used |
| PUT | `/api/spaces/:id/connections/:connectionId/tools` | owner | `{name, mode: "read", hash}` releases the tool as listed with that `hash` (409 `tool_changed` when it differs now); `{name, mode: "propose", hash, check?}` releases it for proposing changes, `check`: `{tool, arguments}`, a tool released for reading and, for each of its arguments, the argument of `name` that has the value; `{name, mode: "blocked"}` blocks it |
| GET | `/api/spaces/:id/changes` | member | [Proposed changes](PROJECT-CONNECTIONS.md#proposed-changes): `{changes, more, canDecide}`; each with `callsDone` of `callsTotal`. `view=open` (default) or `log`, 50 at a time, older ones with `before=<number>`. Guests get 403 |
| GET | `/api/spaces/:id/changes/:connectionChangeId` | member | One in full: calls with `arguments` as they are sent, `check.before`, `result`; `digest`, `obstacle` (why it can no longer run), `madeBefore`, `canDecide`, `canWithdraw`, `canResolve`. `state`: `waiting`, `approved`, `running`, `done`, `failed`, `unclear`, `stopped`, `rejected`, `returned`, `withdrawn`, `expired` |
| POST | `/api/spaces/:id/changes/:connectionChangeId/decision` | owner or editor | `{decision: "approve" \| "return" \| "reject", digest, comment?}`; `return` needs a comment. `digest` is that of the change shown (409 `other_content`). 409 `already_decided`, `expired`, or `cannot_run` with the reason. Like the next two: a signed-in session only (403 `in_person_required`) |
| POST | `/api/spaces/:id/changes/:connectionChangeId/withdraw` | requester; owner or editor for an approved one | Before it starts, or between two calls while the connection is paused |
| POST | `/api/spaces/:id/changes/:connectionChangeId/resolve` | owner or editor | `{happened, note?}` for an `unclear` one. Sends nothing |
| GET | `/api/spaces/:id/rooms` | member | Rooms I can enter, with `unreadCount` and `muted` |
| POST | `/api/spaces/:id/rooms` | editor, owner | `{title, visibility: "space" \| "private", memberIds?}` |
| GET | `/api/spaces/:id/rooms/:roomId/messages` | room access | `?before=&after=&limit=` (message ids); posts and replies with `authorUserId`, `authorName` |
| POST | `/api/spaces/:id/rooms/:roomId/messages` | commenter+ | `{content, addressed?, clientId?, inlineUi?: {action}}` (`action` answers a view of the room: `{blockId, name, componentId, context, data?}`, checked against it, 400 when it fails; the post is addressed): REST fallback of `room.post` → `{messageId, queuedPosition?, notQueued?, delivery?}` (`delivery`: `steered` into the poster's running turn, or `context` for it, [SPACES.md → Rooms](SPACES.md#rooms)); `/…` → `{commandResult}` |
| PATCH | `/api/spaces/:id/rooms/:roomId` | room creator, owner | `{title?, visibility?}` |
| GET | `/api/spaces/:id/rooms/:roomId/members` | room access | A private room's members, or the space's for an open one |
| GET | `/api/spaces/:id/rooms/:roomId/mode` | room access | `{mode, quietHoursStart, quietHoursEnd, timezone, maxUnpromptedPerDay, minMinutesBetween, listenIn, feedback: {up, down}}` |
| PUT | `/api/spaces/:id/rooms/:roomId/mode` | room creator, owner | `{mode?: "mention" \| "listen" \| "proactive", quietHoursStart?, quietHoursEnd?, timezone?, maxUnpromptedPerDay?, minMinutesBetween?, listenIn?}` (`listenIn`: the room's other posts reach a running turn as context, default `true`) |
| PUT | `/api/spaces/:id/rooms/:roomId/messages/:messageId/feedback` | room access | `{value: 1 \| -1 \| null}` on the agent's unprompted post |
| POST/DELETE | `/api/spaces/:id/rooms/:roomId/members/:userId` | room creator, owner | Private rooms only; removal ends the member's subscriptions and turns there |
| PATCH | `/api/spaces/:id/rooms/:roomId/me` | room access | `{muted?, lastReadMessageId?}` |
| GET | `/api/spaces/:id/memory` | member | Space memory entries, newest first |
| POST | `/api/spaces/:id/memory` | editor, owner | `{body}` (≤ 500 characters) |
| DELETE | `/api/spaces/:id/memory/:entryId` | editor, owner | Retract an entry |
| GET | `/api/me/work` | signed in | My open tasks assigned to me, across my spaces and personal workspaces: `{groups: [{workspaceId, name, kind, tasks}]}` |
| GET | `/api/invites/:token` | public | Preview `{spaceName, inviterName, role, expiresAt}`; rate-limited per IP |
| POST | `/api/invites/:token/accept` | signed in | Join → `{workspaceId, role, alreadyMember}`; rate-limited per IP |

### Live space notes

In a space, `POST /api/notes` takes `baseSha256` (the sha of the body the
edit was made from — `GET /api/notes/:id` returns the live text and its sha
as `bodySha256` while the note is open in an editor). The edit is merged with
what others wrote since, or refused with 409 `{code: "stale",
currentSha256}`; a note over `spaces.noteMaxBytes` is a 413. A body write
to an existing space note without `baseSha256` is a 400 `{code:
"base_required"}`: read the note first. Omitting `body` on an existing space
note saves only its title, tags and kind. Line endings are stored as `\n`.

| Method | Endpoint | Who | Description |
|--------|----------|-----|-------------|
| GET | `/api/notes/:id/revisions` | member | Revisions, newest first: `{id, createdAt, origin, size, authors[], onBehalfOf}` |
| GET | `/api/notes/:id/revisions/:revisionId` | member | One revision with its body |
| POST | `/api/notes/:id/revisions/:revisionId/restore` | editor, owner | Write that revision's text as a new revision |
| POST | `/api/notes/:id/merge` | editor, owner | `{base, text}`: merge a live editor's text the server never got (typed offline, or unsent when the document was rebuilt) from `base`, the last server text it synced, as the member's typing → `{changed, merged, sha256, revisionId}`; 409 `stale` on a clash (nothing applied) |
| GET | `/api/notes/proposals?noteId=&status=` | member | The agent's edit proposals |
| POST | `/api/notes/proposals/:proposalId/accept` | editor, owner | Apply it (merged through the live document); 409 `{status: "stale", base, current, proposed}` when it collides with a newer edit |
| POST | `/api/notes/proposals/:proposalId/reject` | editor, owner | Close it |

In a personal workspace these routes answer 404.

## Swarm

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/swarm/nodes?rootSessionId=<id>` | List swarm nodes in a session (tree rehydration after WS replay ages out). Session owner or admin. |
| GET | `/api/swarm/nodes/:id` | Full node detail including `result` jsonb. |
| POST | `/api/swarm/nodes/:id/cancel` | Cancel a node and all descendants. Runs `AgentManager.stop` on each plus a DB walk; returns `{ cancelled, nodeId, descendantIds, stoppedLive }`. |

## Trajectories

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/trajectories?outcome=&from=&to=&limit=` | List trajectory runs (one per `handleMessage`). Filters by outcome (`success` / `failure` / `partial` / `cancelled`) and date range, capped at 1000. |
| GET | `/api/trajectories/:id` | Single trajectory record. |

## Skill Proposals

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/skills/proposals?include=candidates` | `{ proposals, candidateCount }`. `proposals`: the caller's pending proposals (every user's for an admin), most `exemplarCount` first, then oldest; with `include=candidates`, the candidates follow in the same order (`status: "candidate"`). Each row adds `workspaceId` (where its skill will apply, `null`: in all workspaces), `sourceRefs`, `sessionCount`, `signal`, `previousDraft`, `surfacedAt`, `mergedIntoId` and `similarSkill: {id, name, similarity} \| null`; patch rows (`kind: "patch"`: `targetSkillId`, `patchOldText`, `patchNewText`, `baseContentHash`) add `currentContent` and `stale`. The embedding is never returned. `candidateCount`: candidates not shown yet, in the same scope. See [Session learning](SESSION-LEARNING.md#the-life-of-a-skill-proposal). |
| POST | `/api/skills/proposals/:id/approve` | Promote a pending proposal or a candidate to a skill, or apply a patch. The skill is embedded right after the approval and is then found by skill discovery for every role of the caller ([skill discovery](LANE-ROLE-SKILL-ROUTING.md#skill-discovery)). Body: `{ name?, systemPrompt?, workspaceId? }` (not for patches: `400 override`). `workspaceId` says where the skill applies: absent as proposed, `null` in all workspaces; `404 workspace` when it is not the owner's own. `404` when it is not an open proposal of the caller. `409 {code: "stale" \| "locked" \| "missing" \| "invalid"}` when it cannot be applied as it stands; it stays pending. See [Session learning](SESSION-LEARNING.md#repairing-a-learned-skill). |
| POST | `/api/skills/proposals/:id/reject` | Reject a pending proposal or a candidate and suppress it for 90 days; returns `{ rejected: true, suppressedUntil }`. The proposals merged into it are rejected with it. `404` when it is not open (a `merged` proposal cannot be rejected). |
| POST | `/api/skills/proposals/bulk-reject` | Body `{ ids: string[] }` (1-100, else `422`); returns `{ rejected: string[], notFound: string[] }`; an id that is not an open proposal of the caller is listed in `notFound`. |
| POST | `/api/skills/proposals/:id/merge` | Body `{ intoId }`: merge `:id` into `intoId` with the background model (count-only when it is unavailable); `:id` becomes `merged`; returns `{ merged: true, verdict: "merged" \| "unchanged", mergeDegraded, proposal }` (the target). `404 not_found` (either is not the caller's), `409 not_open`, `400 same \| patch \| owner`. |
| POST | `/api/skills/proposals/:id/surface` | Show a candidate now, without the recurrence gate or the caps; returns `{ surfaced: true, proposal }`. `404` when it is not a candidate of the caller. |
| POST | `/api/skills/proposals/consolidate` | Consolidate the caller's own proposals and lesson notes (admins included); returns `{ merged, expired, promoted, embedded, degraded, notesMerged, notesArchived }`. `notesMerged`: lesson notes absorbed into another lesson note (and archived); `notesArchived`: lesson notes archived as unused past `learning.lessonTtlDays`. See [Session learning](SESSION-LEARNING.md#lesson-notes). `401` without a user. |
| GET | `/api/sessions/:id/distill-nudge` | The session's open offer to distil a finished run into a skill: `{ nudge: { messageId, offeredAt } \| null }`. Only the session's owner sees one (an admin reading another user's chat, or acting as them, gets `null`); it lapses once another answer follows it. See [Session learning](SESSION-LEARNING.md#offer-to-distil-a-finished-task). |
| POST | `/api/sessions/:id/distill-nudge/:messageId` | Decide the offer on that answer. Body `{ decision: "accept" \| "dismiss" \| "never" }`; needs chat scope; refused (`403`) while acting as another user. `accept` dispatches `distill_skill` through the tool middleware and files a pending proposal: `{ state: "accepted", distilled, proposalId?, status?, message }`. `dismiss`: `{ state: "dismissed", message }`; `never` also turns the offers off (`optedOut: true`). Errors carry `code`: `404 not_found` (not the caller's offer), `409 decided` (already decided), `409 lapsed` (another answer followed it), `403 refused` (a policy, a plugin, or an ASK the click cannot answer), `502 failed` (with `final: true` when the offer is now closed). |
| PUT | `/api/auth/distill-nudge` | Body `{ enabled: boolean }`: turn the caller's distil offers on or off (`preferences.distillNudge`, audited as `settings_changed`); returns `{ distillNudge }`. Refused (`403`) while acting as another user. |

## Knowledge

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/knowledge/readiness` | Run the KB self-check (DB + embedding model + vector write probe). Returns 503 with `{ kb: { ready: false, reasons: [...] } }` if the KB is not ready. |
| GET | `/api/knowledge` | Browse entries (lightweight, no vectors). |
| GET | `/api/knowledge/stats` | Counts per source type. |
| POST | `/api/knowledge/search` | Search (`mode`: `hybrid` / `semantic` / `keyword`). An archived note's chunks are never returned; the rows returned are counted as read (`last_accessed_at`). 503 if KB not ready. |
| GET | `/api/knowledge/:id` | Full entry. |
| DELETE | `/api/knowledge/:id` | Delete entry. |
| POST | `/api/knowledge/cleanup` | Orphan / stale / short / duplicate cleanup with optional `dryRun`. |
| GET | `/api/knowledge/cleanup-history` | Recent cleanup runs. |
| POST | `/api/knowledge/index` | Index a file or directory. 503 if KB not ready. |

Every knowledge route works on the caller's own entries plus the product docs
(another user's entry is a 404). An admin adds `?scope=install` to list, read,
search, delete, clean up or count across the whole install, or to see every
cleanup run; each such request writes a `knowledge_install_access` audit row.
`?scope=install` from a non-admin is a 403.

`mode='graph'` is available to agents through the `knowledge` tool, not on
this route — see [KNOWLEDGE-GRAPH.md](KNOWLEDGE-GRAPH.md).

## Notes

Authored markdown notes — the knowledge graph's Tier 2 surface. Full model in
[KNOWLEDGE-GRAPH.md](KNOWLEDGE-GRAPH.md). Every route works in the request's
workspace (`X-Octipus-Workspace`): it sees that workspace's notes plus
user-level ones, and creates new notes in it. No route takes a `workspaceId`
in its body.

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/notes` | List notes. Query: `kind`, `tag`, `includeArchived`, `limit` (default 100, max 500), `q`, `archived=only`. `q` searches on the server: a note matches when every word of `q` (up to 8, case-insensitive, `%`/`_` literal) appears in its title, slug, tags or body; title matches come first, then pinned, then most recently updated. Archived notes never match unless `archived=only`. `preview=true`: each note carries `preview` (at most 140 characters of its text as plain text, without its title line) instead of `body` — for lists; without it the full `body` is returned as before. `archived=only` lists only archived notes (each with `archivedAt`), most recently archived first: the archive view. |
| POST | `/api/notes` | Create or update a note (re-links `[[wikilinks]]`/`#tags` and re-indexes). With `id` it updates that note. Without `id`, a note already at the slug (given, or derived from the title; archived notes included) is **updated**; send `createOnly: true` to create only, which answers `409 {code: "exists", id, slug}` and writes nothing when the slug is taken. The web app sends it for every new note. Personal notes: `ifSha256` (the `bodySha256` the edit was made from) saves only while the stored body still has it, else `409 {code: "stale", currentSha256}` and nothing is written (space notes merge through `baseSha256` instead). Re-indexing for search is deferred: the answer says `indexed: false, indexQueued: true`, and the note is re-embedded once it has had no save for 5 seconds (in the server process: a restart inside that window keeps the earlier chunks until the next save). |
| POST | `/api/notes/query` | Property query: `{ kind?, tag?, frontmatter?, sort?, order?, limit? }`. |
| GET | `/api/notes/index` | Lightweight `{id,title,slug,noteKind,workspaceId}` list, by title — the source for `[[` autocomplete. `workspaceId` is null for a note that applies to everything; the workspace's own note comes before one of the same title. A note that was moved also carries `movedFrom` (the slugs it was moved away from), so a client resolves an old `[[link]]` as the server does. |
| GET | `/api/notes/tags` | Tag → count across active notes. |
| POST | `/api/notes/capture` | Append `{ text, date? }` to the day's daily note of the request's workspace, created if there is none. A user-level daily note is left as it is. The web app sends its own calendar day as `date` (`YYYY-MM-DD`); without it the server's UTC day is used. A day whose note is archived answers `409 {code: "archived", id}` (the line is not hidden in it). |
| GET | `/api/notes/daily?date=YYYY-MM-DD` | `{ note, template }`: the workspace's own daily note of the day if it exists (`note: null` otherwise; nothing is created) and the text a new one starts from. The Today page shows the day with it and creates the note on the first keystroke. |
| POST | `/api/notes/daily` | `{ date: "YYYY-MM-DD", restore?, fresh? }` (the caller's calendar day) → `{ note }`: the workspace's own daily note of the day (`daily/<date>`, kind `daily`), created from the daily template only while the day has none (a note created meanwhile is returned, never replaced). A day whose note the user **archived** answers `409 {code: "archived", id}` and writes nothing: `restore: true` brings it back (answered with `restored: true`), `fresh: true` starts a new note for the day (the archived one moves aside to `daily/<date>-archived-…`, answered with `fresh: true`). `400` for a day that does not exist (`2026-02-31`). |
| POST | `/api/notes/:id/move` | `{ slug }` → `{ note }`: give the note another slug — another folder (`projects/plan`) or name. The id, text and title stay. The old slug is added to `frontmatter.movedFrom` (and taken out of any other note's: one note holds a moved slug), and a `[[link]]` to a slug resolves to the note at that slug, else to the active note that was moved away from it (the exact slug always wins): links to the old slug keep working, before and after the move. `movedFrom` is written by this route alone: `POST /api/notes` ignores it in `frontmatter` and keeps the note's own. `409 {code: "exists", id, slug}` when another note (an archived one included) has the slug, `400 {code: "invalid_slug"}` for a slug that is empty once normalized, `404` when the caller cannot reach the note; in a space, editors and owners only. Renaming a note (a new `title` on `POST /api/notes` with its `id`) never changes its slug. |
| GET | `/api/notes/:id` | Read a note with its backlinks and `linkedTasks` (the to-dos linked to it that the caller can open; see [Note ↔ to-do links](#note--to-do-links)). |
| POST | `/api/notes/:id/todos` | `{ lines?: number[] }` → `{ tasks, marked, reason? }`: make to-dos of the note's task lines that are not to-dos yet (every unticked one, or the 0-based `lines`), each marked and linked. `404` when the caller cannot reach the note. |
| GET | `/api/notes/:id/suggestions` | Semantically related, not-yet-linked entities (computed, not persisted). |
| PATCH | `/api/notes/:id/pin` | `{ pinned: boolean }`. |
| POST | `/api/notes/:id/restore` | Undo an archive: the note is back in lists, search and recall → `{ restored: true }` (also for a note that is not archived, which is left untouched). `404` when the caller cannot reach the note; in a space, editors and owners only (`403` otherwise). |
| DELETE | `/api/notes/:id` | Archive (soft): the note's chunks stay but no search or recall returns them. On a lesson note this is your own archive: a later learning review that finds the same lesson drops it instead of reviving the note. `?hard=true` also deletes the note's chunks and edges. |

## Graph

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/graph` | Global mode: active notes + resolved edges (max 2000 nodes / 5000 edges). With `entryType` + `entryId`: local neighbourhood, `hops` clamped 1–5. Ghost (unresolved) edges are never returned. Notes and edges of another workspace are left out, also as a step between two notes that apply to everything. |
| GET | `/api/graph/canvas` | [JSON Canvas](https://jsoncanvas.org/) projection of a neighbourhood. Query: `entryType`, `entryId`, `hops` (1–5). |

## MCP

The Rust `octipus-mcp` binary provides MCP over stdio or HTTP+SSE. See
[MCP integration](MCP-INTEGRATION.md) for client configuration. The routes
below manage external MCP connections.

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/mcp/servers` | List MCP servers with connection status (admin). |
| POST | `/api/mcp/servers` | Add a server (admin). |
| POST | `/api/mcp/servers/:id/toggle` | Enable/disable. |
| PUT | `/api/mcp/servers/:id/exposure` | Set `exposure` and/or the whole `toolExposure` map ([Tool exposure](MCP-INTEGRATION.md#tool-exposure)). |
| PUT | `/api/mcp/servers/:id/description` | Set the one-line description agents see in the `MCP SERVERS` prompt section; `""` clears it. |
| PUT | `/api/mcp/servers/:id/tools/:tool/exposure` | Set one tool's exposure override; `{ "exposure": null }` removes it. |
| POST | `/api/mcp/servers/:id/oauth` | Start the sign-in of a remote server: `{ clientId?, clientSecret?, scope? }` → `{ url }`, or 400 with `needsClient` and `redirectUri` (admin). |
| DELETE | `/api/mcp/servers/:id/oauth` | Disconnect and forget the sign-in (admin). |
| POST | `/api/mcp/servers/:id/connect` | Connect manually. |
| POST | `/api/mcp/servers/:id/disconnect` | Disconnect. |
| DELETE | `/api/mcp/servers/:id` | Remove. |
| GET | `/api/mcp/tools` | All tools across connected servers. |
| GET | `/api/mcp/servers/:id/tools` | Tools for one server. |
| GET | `/api/mcp/circuit` | Circuit-breaker state for every server (admin). |
| POST | `/api/mcp/circuit/:serverId/reset` | Force-close a server's breaker (admin). |

## Voice

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/voice/transcribe` | Transcribe audio (base64) to text |
| POST | `/api/voice/speak` | Speak text (`{ text, voice_id?, format? }`); the audio bytes |

## Media

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/media/images` | Draw with the Image generation lane: `{ prompt, aspect_ratio?, n? }` → `{ images: [{ mimeType, base64 }], model, revisedPrompt? }`. 409 when `draw` is off |
| POST | `/api/media/describe` | The Vision lane describes an image: `{ image (base64, ≤ 10 MB), mimeType?, question? }` → `{ description, model }`. 409 when nothing can see |

## Skill Topic Assignments

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/skills/topics` | List skill-topic bindings |
| POST | `/api/skills/topics` | Create assignment |
| DELETE | `/api/skills/topics/:id` | Delete assignment |

## Metrics

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/metrics` | System metrics (uptime, requests, etc.) |

## Logs

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/logs/recent` | Get recent logs |

## Memory

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/memory` | The facts remembered about you, of all your workspaces. `workspaceId` is the workspace a fact is used in; `null` means it is used in every one |
| DELETE | `/api/memory/:id` | Delete memory entry |

## Search

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/search` | Global search: the caller's own sessions and hooks, models, skills, tools, and the caller's knowledge |

## Workspace

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/workspace` | Get workspace info |
| PUT | `/api/workspace` | Update workspace |

## Settings

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/settings` | All settings, grouped by category (secrets masked) |
| GET | `/api/settings/registry` | Registry metadata for UI rendering |
| GET | `/api/settings/:key` | One setting by key (secrets masked) |
| PUT | `/api/settings/:key` | Update one setting |
| PUT | `/api/settings/batch` | Update several settings |
| POST | `/api/settings/:key/reset` | Reset one setting to its default |

## Group Channels

Group chats enrolled from inside the channel ([CHANNELS.md](CHANNELS.md)).
Owner-only, admins included (the admin routes above are the audited
override); another user's enrolment answers 404.

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/me/group-channels` | My enrolled group channels |
| PATCH | `/api/me/group-channels/:id` | Set mode (`mention`/`listen`/`proactive`), quiet hours, timezone, rate limits and `listenIn` (messages posted in a thread while a turn runs there reach it as context; default `true`, see [CHANNELS.md](CHANNELS.md#steering-and-listening-in-a-group-thread)) |
| DELETE | `/api/me/group-channels/:id` | Remove the enrolment |
| POST | `/api/me/group-channels/:id/bind` | Bind the channel to a space I own: `{workspaceId, acknowledged: true, roomId?}`. `roomId` becomes the main thread; other threads get a room on first use. Audited ([SPACES.md → Group channels bound to a space](SPACES.md#group-channels-bound-to-a-space)) |
| DELETE | `/api/me/group-channels/:id/bind` | Unbind it (the channel's owner, or an owner of the space) |

## Channel Bindings

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/auth/channel-bindings` | List channel bindings |
| POST | `/api/auth/channel-bindings/redeem` | Redeem a channel binding code |
| DELETE | `/api/auth/channel-bindings/:channelType/:externalId` | Remove channel binding |

## Devices

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/devices` | List devices |
| POST | `/api/devices/pair/generate` | Generate device pairing code (valid 5 minutes; stored only as its SHA-256) |
| POST | `/api/devices/pair/redeem` | Redeem a pairing code for a mobile session (unauthenticated; each code redeems once) |
| DELETE | `/api/devices/:sessionId` | Revoke device session |

## API Tokens

Tokens are shown once at creation; revoke and create a replacement to rotate.
An empty scope list is full access. Restrict automation tokens to the scopes
required by their routes; choose from `api:chat`, `api:read`, `api:write` and `api:admin`. See [the token routes](../rust/crates/octipus-api/src/routes/auth_rest.rs) for validation.

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/auth/api-tokens` | List API tokens |
| POST | `/api/auth/api-tokens` | Create token |
| DELETE | `/api/auth/api-tokens/:id` | Revoke token |

## OAuth

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/auth/oauth/:provider/status` | Get provider connection status |
| GET | `/api/auth/oauth/:provider/authorize` | Initiate OAuth flow |
| GET | `/api/auth/oauth/:provider/callback` | OAuth callback |
| GET | `/api/auth/oauth/mcp_:service/client.json` | Octipus as an OAuth client, for the sign-in services of MCP servers (public) |
| POST | `/api/auth/oauth/:provider/disconnect` | Disconnect OAuth provider; optional `{ account }` disconnects that account only |
| GET | `/api/auth/oauth/:provider/authorize?addAccount=true` | Connect a further account of the provider |
| GET | `/api/auth/oauth/:provider/accounts` | The caller's connected accounts of the provider, default first |
| POST | `/api/auth/oauth/:provider/accounts/default` | `{ account }`: make it the default (agents and the heartbeat use it) |

The built-in OAuth connector framework (`/api/connectors`, the space
connectors, `connector_list_tools` / `connector_call_tool`) was removed; a
[plugin package](PLUGIN-PACKAGES.md) brings its own tools, network hosts and
secrets instead.

## Plugin host API

Called only by a plugin package's own tool calls, through its egress proxy,
with the per-call token (`Bearer ocph_…`); a session or API token gives
nothing here ([PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md#host-api)).

| Method | Endpoint | Scope |
|--------|----------|-------|
| GET | `/api/plugin-host/whoami` | — |
| GET / POST | `/api/plugin-host/notes` | `notes:read` / `notes:write` |
| GET / POST | `/api/plugin-host/tasks` | `tasks:read` / `tasks:write` |
| GET | `/api/plugin-host/documents/:id` | `documents:read` |
| POST | `/api/plugin-host/documents` | `documents:write` (create a text document) |
| PUT | `/api/plugin-host/documents/:id` | `documents:write` (update one the package created) |
| POST | `/api/plugin-host/notify` | `notify` |
| POST | `/api/plugin-host/web/read` | `web:read` |
| POST | `/api/plugin-host/model/complete` | `model:complete` |
| POST | `/api/plugin-host/agent/runs` | `agent:run` (start a background run; `202 { id }`) |
| GET | `/api/plugin-host/agent/runs/:id` | `agent:run` (a run's status and result) |

## Plugins

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/plugins` | List plugins |
| POST | `/api/plugins/:name/reload` | Reload installed plugin from disk |
| GET | `/api/plugins/:name` | Get loaded plugin details |

## Webhooks

Outgoing webhook delivery is configured as a hook action; there is no separate
outgoing-webhook CRUD API. See [Hooks](HOOKS.md) and [Webhooks](WEBHOOKS.md).
`POST /api/webhooks/:path` receives configured webhook triggers.

## Webhook Incoming

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/hooks/incoming/:hookId` | Receive inbound webhook (hook-configured authentication/signature checks) |

## Teams Webhook (Channel Integration)

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/channels/teams/webhook` | Teams webhook receiver |

## WhatsApp Webhook (Channel Integration)

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/channels/whatsapp/webhook` | WhatsApp webhook receiver |

## Evaluations

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/evaluations/eval/runs` | List evaluator runs |
| POST | `/api/evaluations/eval/run` | Start evaluator run |
| GET | `/api/evaluations/eval/runs/:id` | Get evaluator run results |

## Eval

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/eval/run` | Run YAML eval scenarios |

## Artifacts

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/artifacts/_meta` | Get artifact host mode (subdomain or DNS-less) |
| GET | `/api/artifacts` | List artifacts in workspace |
| POST | `/api/artifacts` | Create new artifact |
| GET | `/api/artifacts/spec/:slugOrId` | Get full artifact spec for validation |
| GET | `/api/artifacts/:id` | Get artifact details |
| PUT | `/api/artifacts/:id` | Update artifact |
| DELETE | `/api/artifacts/:id` | Delete artifact |
| GET | `/api/artifacts/:id/versions` | List artifact versions |
| POST | `/api/artifacts/:id/versions/:versionId/restore` | Restore artifact to previous version |
| GET | `/api/artifacts/:id/data-sources` | List artifact data sources |
| POST | `/api/artifacts/:id/data-sources` | Add data source |
| DELETE | `/api/artifacts/:id/data-sources/:sourceId` | Remove data source |
| POST | `/api/artifacts/:id/refresh` | Refresh artifact data |
| GET | `/api/artifacts/:id/agent-refresh` | Owner only: the refresh instruction, schedule and last attempt ([agent refresh](ARTIFACTS.md#agent-refresh)) |
| PUT | `/api/artifacts/:id/agent-refresh` | Owner only: set the instruction and/or `intervalMinutes` (60–10080, or null for manual only) |
| POST | `/api/artifacts/:id/agent-refresh/run` | Owner only: start an agent refresh (202; 409 while one runs; 429 at the server's limit; 422 when refused) |
| GET | `/api/artifacts/:id/data/:sourceName` | Get data from source |
| POST | `/api/artifacts/:id/share-links` | Create share link |
| GET | `/api/artifacts/:id/share-links` | List share links |
| DELETE | `/api/artifacts/:id/share-links/:linkId` | Delete share link |
| GET | `/api/artifacts/:id/feed.rss` | Get RSS feed |

## Artifact Pages

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/a/:slug` | Serve hosted artifact page; DNS-less deployments also expose /__artifacts__/a/:slug |

## Gateway WebSocket

Connect to `/gateway` for real-time communication. All messages are JSON, Zod-validated.

### Authentication

First message must be `auth` within 5 seconds:
```json
{
  "type": "auth",
  "method": "session_token",
  "credentials": { "token": "<jwt>" },
  "clientType": "webchat"
}
```

Auth methods:

- `session_token` — `credentials.token`: a login session token (web, TUI after
  `/login`).
- `api_key` — `credentials.key`: a personal API token (`octi_…`, Settings →
  API Tokens).
- `artifact_token` — `credentials.artifactId` and `credentials.token`: the
  short-lived token an artifact embed page is served with. The connection is a
  viewer of that one artifact, not a user: it may only `ping` and
  (un)subscribe `artifact:<id>`. At most 50 viewer connections per artifact;
  each closes when its token expires (code 4001), and all close when the
  artifact is deleted or its visibility changes (code 4003; reload the page
  for a new token).

A user holds at most `gateway.maxConnectionsPerUser` (default 20) signed-in
connections; the one over the cap gets `auth_error` `Too many connections`.
A client frame larger than `gateway.maxFrameBytes` (default 262144 bytes,
echoed in `auth_ok.maxFrameBytes`) closes the socket with code 1009.

Every authenticated connection has `user` trust; there is no `local` trust and
no loopback exemption. Admin rights come from the user's `isAdmin` flag in the
database. A connection whose user is deactivated or whose admin flag changes is
closed (codes 4001 and 4004) and must re-authenticate.

### Client → Gateway Messages

| Type | Description |
|------|-------------|
| `auth` | Authentication handshake |
| `chat.send` | Send chat message (requires `sessionId`, `content`; optional `workspaceId` — a personal workspace of yours, else an `error` frame `SESSION_NOT_STARTED` — for a session the server has not seen yet, `projectPath` — as for `POST /api/chat`; refused with an `error` frame, `PROJECT_UNAVAILABLE` or `PROJECT_CONFLICT`; `SESSION_ERROR` when the check itself failed, so send it again —, `fileRefs`, `outputMode`, `attachments`, `mode`, `replaces`, `notify`, `turnId` — echoed on the turn's `chat.response` / `chat.error` payloads, its `chat.delivery` and the `error` frames that answer it, with `sessionId`). `mode`: `auto` (default — a text message sent while a turn of that session runs steers it, `chat.message` with `injected: true`, when the running agent takes input mid-turn; otherwise it queues. One with `fileRefs` steers only an agent that takes files mid-turn, the native loop or Claude Code: its files are read as for a turn, and its images are shown. Otherwise, and with `attachments`, it queues), `queue`, `steer` (refused when nothing running takes it; sent while your own turn is still starting, it is kept and joins that turn like `auto`, answered `queued` with `parked: true`; if it cannot join, it runs as its own turn) or `restart` (stop the running turn, run this next). `replaces`: the id of one of your own messages in this chat; it and everything after it leave the conversation and this message is answered in their place, always as `restart` ([Edit and resend](CHAT-CONTINUITY.md#edit-and-resend)). `notify`: push to your phones when the turn ended ([Told on the phone](CHAT-CONTINUITY.md#told-on-the-phone)). Answered with `chat.delivery` `{ outcome: steered \| queued \| restarted \| refused, ahead?, reason? }` |
| `chat.steer` | Inject a message into the running turn of one of your sessions (with `mode` `auto`, a normal `chat.send` when nothing running takes it; `mode: 'steer'` refuses instead, unless your own turn is still starting: then it is kept and joins it, as on `chat.send`) |
| `chat.queue.list` / `.edit` / `.cancel` / `.reorder` / `.promote` | Your own queued messages of a session: list them, hold and edit one (`action: hold \| save \| release`), cancel, reorder (`ids`) or steer one into the running turn now. Answered with `chat.queue.result` `{ op, result: done \| dispatched \| missing \| refused, ... }`; see [Queued messages](architecture/gateway.md#queued-messages) |
| `chat.steer.restart` | `{ sessionId, turnId }`: Stop & send for your steer the running turn has not read yet. The turn stops, and the steer runs next as its own message. Answered with `chat.queue.result` (`op: chat.steer.restart`, `turnId`); see [Queued messages](architecture/gateway.md#queued-messages) |
| `chat.interject` | A side question answered alongside a running turn. With `aside: true` nothing is stored, and only the asking connection gets `chat.aside` `{sessionId, question, answer}` |
| `command` | Execute gateway command (`name`, optional `args`) |
| `subscribe` | `patterns`: event-type patterns over the connection's own events (e.g., `["agent.*"]`); `resources`: resources to receive events of (e.g., `["artifact:<id>"]`), each access-checked and answered with `subscribed` or a `FORBIDDEN` error |
| `unsubscribe` | Remove event patterns and/or resources |
| `permission.respond` | Approve/deny permission request |
| `approval.respond` | Approve/deny pipeline approval |
| `agent.stop` | Stop one of the connection's own user's running agents (an admin included; another user's agent is `AGENT_NOT_FOUND`). Stopping the session's running root drops your messages queued behind it (`agent.stopped` payload `droppedQueued`; envelope `sessionId`, payload `root`) |
| `session.stop` | `{ sessionId }` — stop your turn in one of your sessions only: your queued messages in it, then your running agents in it. Another user's session is `SESSION_NOT_FOUND`. Answered with `session.stopped` `{ stopped, droppedQueued, rootAgentId? }` |
| `voice.set` | `{ sessionId, on }` — voice mode for one of your sessions on this connection: lifecycle narration arrives as `voice.speak` events; cleared when the connection closes. Another user's session is `SESSION_NOT_FOUND` |
| `replay` | `{ sessionId, afterEventId? }` — the buffered events of one of your existing sessions after `afterEventId`. Another user's or an unknown session is `SESSION_NOT_FOUND` |
| `ping` | Heartbeat. Optional `viewing`: the id of the chat on this client's screen, which needs no push about its answer; without it, none is ([Told on the phone](CHAT-CONTINUITY.md#told-on-the-phone)) |

### Gateway → Client Messages

| Type | Description |
|------|-------------|
| `auth_ok` | Auth success (includes `connectionId`, `capabilities`, `serverTime`, `maxFrameBytes`) |
| `auth_error` | Auth failure |
| `event` | Gateway event (agent lifecycle, chat response, etc.); only the connection's own user's events, plus those of subscribed resources |
| `subscribed` | Resources of a `subscribe` that passed the access check |
| `command.result` | Result of a command |
| `error` | Error with `code` and `message` |
| `pong` | Heartbeat response with server time |
| `permission.pending` | `{ requests, approvals }`: your open permission requests and root-agent approvals, after every `subscribe` with patterns (events raised while it is read follow it) and after a `permission.respond` that found the request already answered |
| `replay` | `{ sessionId, events, gap }`: answer to `replay`; `gap` means the events cannot bridge what was missed — reload from REST |
| `chat.delivery` | `{ sessionId, mode, outcome, ahead?, reason?, control? }`: what became of a `chat.send` / `chat.steer` — `steered`, `queued` (`ahead` turns first), `restarted` or `refused`. A queued message carries `followupId`; one that `/stop` drops ends with a `chat.error` with `cancelled: true`. `control: true` marks a command that is answered at once, beside a running turn. `parked: true`: an `auto` message sent while your own turn was still starting; it joins that turn once its agent runs (an `injected` `chat.message` with `promoted: true`) or else runs as its own turn. `unparked: true`: a second `queued` for it when the running agent refused it after all (`reason`) |
| `chat.queue.result` | Answer to a `chat.queue.*` frame |

Events of note for clients (`event.type`): `chat.response`, `chat.delta`,
`chat.error` (a turn dropped before it ran, or your room message that failed,
to every connection of the user; a chat turn that fails ends with
`chat.response` and its `outcome`; `control: true` on `chat.response` marks the
answer to a command such as `/status`, which ends no turn, and `oneShot: true`
the end of a program's turn, which needs no notification;
`response.messageId` is the stored message),
`chat.message` (`injected` steer, `sideChannel` answer, or `proactive` in-app
delivery to `webchat:<your id>`), `chat.sent` (`{messageId, turnId}`: the message
of a `chat.send` or `POST /api/chat` with a `turnId` is stored), `chat.rewound`
(`{messageId, turnId?}`: that message and everything after it left the
conversation), `permission.request` (a tool waits for your answer) /
`permission.resolved` (`status` is `approved`, `denied` or `expired`; a question
expires when its call is stopped or its record is deleted), each once per request
and in this order,
`agent.approval_required` / `approval.resolved`, `document.*`,
`model.install_progress`, `voice.speak`, `swarm.*`, `agent.*`,
`tasks.changed` (one of your personal to-dos changed: `{taskId}`). Permission
requests and approvals carry the `workspaceId` and `workspaceName` of their
session, also in `permission.pending`, over REST and in the data of a push
message. Both are left out when you can no longer open that workspace. A refused
`approval.respond` answers `error` `APPROVAL_NOT_FOUND` (unknown, someone
else's, or already answered) or `APPROVAL_EXPIRED`.

### Gateway Commands

Available via `{ "type": "command", "name": "<cmd>" }`:

| Command | Description |
|---------|-------------|
| `/help` | List available commands |
| `/status` | Session status and running agents |
| `/abort` | Cancel all your running agents, in every workspace |
| `/clear` | Clear conversation |
| `/compact` | Compact session context |
| `/think [level]` | Set thinking depth (off/low/medium/high) |
| `/verbose [on\|off]` | Toggle verbose output |
| `/usage [mode]` | Usage display (off/tokens/full) |

### Gateway REST API

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/gateway/status` | Hub status (connections, events) |
| GET | `/api/gateway/connections` | Active connections (admin) |
| GET | `/api/gateway/events/stats` | Event bus metrics |
| GET | `/api/gateway/adapters` | Channel adapter status |
| GET | `/api/health/time` | Server time and timezone |

### Retired sockets

`/ws` and `/ws/permissions` were removed (coworking S0d); the web app uses
`/gateway`. The browser extension's `/ws/browser-bridge` and the voice
sockets (`/voice`, `/voice/media/:provider`) remain.

## OpenAI-compatible API (`/v1`)

Octipus exposes an OpenAI-compatible surface at `/v1` so off-the-shelf OpenAI
SDKs can talk to it. Authenticate with a personal access token
(`Authorization: Bearer octi_…`) exactly like `/api`. The `api:chat` scope is
enforced on completions (unscoped tokens are full-access — see
[token scopes](#api-tokens)).

### Endpoints

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/v1/models` | List available models: `octipus/agent` + every registry model. |
| POST | `/v1/chat/completions` | Chat completion (streaming and non-streaming). On `octipus/agent`, an action set to ASK is refused at once: the protocol cannot carry the question. |

### Model modes

- **`octipus/agent`** (default when `model` is omitted) runs the latest
  user message through the full agent turn — the root agent with its tools,
  delegating to specialists when it needs one. The older `octipus/orchestrator` ID remains accepted as a compatibility alias. This
  mode is **session-stateful**: pass a stable `user` field (or an
  `X-Octipus-Session` header) to keep a conversation sticky; otherwise each
  call runs in a fresh ephemeral session.
- **A registry model id** (e.g. `gpt-4o`, `llama3.2`, from `GET /v1/models`) is
  a single-turn **passthrough** to that provider — no tools, no session — and
  forwards the supplied text `messages` array. Provider-reported token usage
  is returned. This is a limited text chat-completions surface, not full
  OpenAI API compatibility (no multimodal content arrays or client tool schemas).

### Example — Python SDK

```python
from openai import OpenAI

client = OpenAI(base_url="https://your-host/v1", api_key="octi_…")

# Root agent pipeline
resp = client.chat.completions.create(
    model="octipus/agent",
    messages=[{"role": "user", "content": "Summarize today's open PRs"}],
    user="my-session-id",  # optional: keep the conversation sticky
)
print(resp.choices[0].message.content)

# Passthrough to a specific model, streaming
for chunk in client.chat.completions.create(
    model="gpt-4o",
    messages=[{"role": "user", "content": "Write a haiku about octopuses"}],
    stream=True,
):
    print(chunk.choices[0].delta.content or "", end="")
```

### Example — curl

```bash
curl https://your-host/v1/chat/completions \
  -H "Authorization: Bearer octi_…" \
  -H "Content-Type: application/json" \
  -d '{"model":"octipus/agent","messages":[{"role":"user","content":"hello"}]}'
```

### Notes & limits

- Agent-mode usage has no prompt/completion split: the observed total is
  reported in `completion_tokens` and `total_tokens`, with `prompt_tokens: 0`.
- **Streaming** (`stream: true`) is OpenAI-style SSE: a role chunk, content
  chunks, a chunk with `finish_reason: "stop"`, then `data: [DONE]`, every
  chunk with the request's one `chatcmpl-…` id. For a stream that completes,
  the content chunks concatenate to exactly the `message.content` the same
  model reply is returned as without `stream`.
  - **Passthrough** (a registry model id) streams **token-true** on the
    providers whose streamed text is their completed text, unaltered on both
    paths: OpenAI, OpenRouter, Mistral, Grok, Moonshot, Meta, z.ai, Vertex and
    custom OpenAI-compatible providers. Their content chunks leave as the
    provider produces them, verbatim; tool-call deltas are never sent as text.
    Every other provider (the LiteLLM proxy, Anthropic, Gemini, DeepSeek,
    Ollama, custom Anthropic- and Gemini-compatible providers, CLI providers)
    normalises its streamed and its completed text differently (thinking tags,
    trimming, a leaked JSON thinking wrapper, DeepSeek template recovery), so
    its reply is completed and the finished text chunked, as before: streaming
    it would show text the non-streamed answer filters.
  - An error before the first chunk is answered from that one attempt, as the
    non-streamed path answers it: 429 `rate_limit_exceeded` for a budget or
    quota refusal, 400 `model_not_found` for an unknown model, 500
    `server_error` for anything else (an open circuit, an upstream error); it
    is not retried without streaming. A client that is already gone when the
    provider would be called gets 499 `client_closed` and no call is made. A
    provider that fails midway ends the stream with an OpenAI error frame
    (`data: {"error": …}`) and `[DONE]`, not a finish chunk.
  - A client that disconnects mid-reply aborts the provider call. One that
    disconnects after the reply's text is complete lets the provider's usage
    chunk be read (up to 2 s) so the call is accounted for; a stream cut off
    before its usage is recorded with an estimate (prompt plus output so far,
    `usageEstimated` in `cost_log` metadata; see
    [SPEND-BUDGETS.md](SPEND-BUDGETS.md) for its limits). A client that stays connected
    but stops reading is dropped after `api.streamStallTimeoutMs` (default
    60 s): the provider call and its rate-limit slot are freed and the stream
    ends without `[DONE]`.
  - `agent.streaming: false` turns token-true streaming off (the finished
    reply is chunked). Chunks carry the requested model id; usage is not
    streamed (`stream_options` is not supported).
  - **Agent mode** (`octipus/agent`) chunks the turn's **final** answer once
    the turn ends. The answer is not final while the model writes it: the
    output guard decides on the whole text and may replace it, inline-UI blocks
    become markers, child results are relayed into it, swarm scaffolding is
    stripped, and an empty reply becomes the last status update. SSE cannot
    take sent text back, so nothing is sent before those passes have run.
    Text written before a tool call and sub-agent output are never part of the
    stream. The web chat and the TUI still receive the root agent's live text
    (`chat.delta`) over the gateway, where the final message replaces it.
- `octipus/<role>` model ids (forced single-role) are **not yet wired** and
  return `400 model_not_found`; use `octipus/agent` or a registry model.
- Errors use the OpenAI error envelope (`invalid_request_error`,
  `authentication_error`, `server_error`) so SDK error handling works.

**Last updated 2026-12-29.** Checked the pull request and settle action routes against the Rust handlers and the published contract. API requests were not sent.
