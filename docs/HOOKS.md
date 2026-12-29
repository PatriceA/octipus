# Hooks & Tasks

Unified automation system. Hooks react to events (messages, agent completions, webhooks) or run on cron schedules (tasks). Both are stored in the same `hooks` table — a "task" is simply a hook with a `schedule` trigger.

## Hooks

### Concepts

A hook has three parts:
1. **Trigger** — what event fires the hook
2. **Conditions** (optional) — filter rules that must match
3. **Action** — what to do when triggered

### Triggers

| Trigger | Fires when | Config fields |
|---------|-----------|---------------|
| `message_received` | New message on any channel | `channelTypes[]`, `messagePatterns[]` (regex), `sessionFilter` |
| `agent_started` | Agent begins work | `sessionFilter.topics[]`, `sessionFilter.userIds[]` |
| `agent_completed` | Agent finishes successfully | same as above |
| `agent_failed` | Agent errors out | same as above |
| `tool_executed` | A tool runs | `toolIds[]`, `toolNames[]` |
| `permission_requested` | Tool needs user approval | — |
| `schedule` | Cron timer fires | `cronExpression`, `timezone` |
| `webhook` | Inbound HTTP POST to `/api/hooks/incoming/:hookId` | `webhookSecret`, `messageTemplate` |

### Actions

| Action | What it does | Config fields |
|--------|-------------|---------------|
| `notify` | Send message to channel(s) | `notifyChannels[]`, `notifyMessage`, `channelType`, `channelId` |
| `spawn_agent` | Start an AI agent | `agentPrompt`, `agentTopic`, `agentModel`, `orchestrated`, `projectPath` |
| `webhook` | Send outgoing HTTP request | `webhookUrl`, `webhookMethod`, `webhookHeaders`, `webhookBody` |
| `n8n_workflow` | Trigger N8N workflow | `workflowId`, `workflowData` |
| `execute_tool` | Run a registered tool | `toolId`, `toolAction`, `toolParams` |

### Agent Action — Project Folder

For an agent action, **Project folder** in the create/edit form selects an
absolute folder on its execution environment. It is owner configuration, not a
webhook template. Before each run it becomes the project folder of the hook's
session, including new per-thread sessions, and direct workers use it too.
The run uses the session's execution environment, else the one whose folders
cover the path, else your default environment. With an environment, its folders
bound the path, after links are followed. Without one, the path must be inside the workspace files or a configured
[additional path](MULTI-REPO.md#project-folder-of-a-chat). A refused or missing
folder fails the run with the reason instead of running in a different project.
A run that waits for an earlier turn of the session takes its folder when its own
turn starts. Leave it empty to retain the session's existing project or use the
environment default.

A run does not start while the session is busy in another folder: with a running
agent, or with a pipeline that is running, waiting, paused, or stopped or failed
with a checkpoint to resume from. It is logged with the reason and does not use
up the cooldown or max executions. A one-time schedule tries again later, a
recurring one at its next time.

### Notify Action — Channel Format

`notifyChannels` uses format `type:channelId`:

```
telegram:123456789        # Telegram chat ID
slack:C0123ABCDEF         # Slack channel ID
webchat:<your-user-id>    # Your own web chat (all your open web chat connections)
teams:channel-id          # Microsoft Teams conversation
```

The type is split on the first colon, so Teams ids that contain colons work as-is. `actionConfig.notifyOwner: true` ("Notify me") sends to every external chat linked to the hook owner instead of naming targets.

To find your Telegram chat ID: send any message to the bot and check backend logs (`~/.octipus/backend.log`).

Not every chat id is accepted: see [Who a hook may notify](#who-a-hook-may-notify).

### Who a hook may notify

Hooks, scheduled tasks, monitors, notifications and agent tools send on behalf of a user, so the bot only messages chats that user may notify. The rule lives in `rust/crates/octipus-api/src/routes/channels/delivery.rs` and is applied to every outbound send: a notify hook's `notifyChannels` / `channelType` + `channelId`, a notification's `deliverTo`, a monitor's reply, and the `messaging` tool.

A target (`channelType`, `channelId`) is allowed when it is one of:

- **Your own linked chat, always.** A chat verified to your account (see [Account Linking](CHANNELS.md#account-linking)), or your 1:1 conversation with the bot on that identity: a Teams personal chat or a Slack DM (`D…`) whose user is you. In Discord and Mattermost the target is your user ID (`discord:<user id>`, `mattermost:<user id>`).
- **An admin-approved shared destination.** Shared channels and groups (a Slack `#alerts` channel, a Telegram group, a Teams channel or group chat) are allowed only when an admin has listed them under **Admin → Notification destinations**, either for everyone or for an org you are a member of.

Anything else is refused with: `<type>:<id> is not linked to you and not an approved shared destination; ask an admin to add it under Admin → Notification destinations`. Only `telegram`, `slack`, `discord`, `mattermost`, `teams` and `whatsapp` have outbound chat ids; any other channel type (apart from `webchat` / `api`, below) is never a target.

**When targets are checked.**

- On save: `POST /api/hooks`, `PATCH /api/hooks/:id`, applying a hook suggestion, and `POST /api/recurring-tasks` return `400` naming each rejected target. An edit only checks targets that are new compared with the stored config, so a hook already holding a now-invalid target stays editable.
- On send: a notify hook skips each target that is not allowed and logs a warning with the hook id; the other targets still receive the message. If no target is left, the execution fails with the refusal message. Removing a destination in the admin page therefore makes hooks that target it stop sending there.

**Existing hooks with targets that are no longer allowed** (saved before this check, or whose chat was unlinked or whose destination was removed):

- `GET /api/hooks` and `GET /api/hooks/:id` return `invalidTargets`, a list of `type:id` strings. The hooks page shows it as an "N invalid target(s)" badge; its tooltip lists the targets that are skipped when the hook runs.
- At startup the server logs one warning with, per user, the number of affected hooks and targets (`Hooks with notification targets their owner may no longer send to ...`). Only `notify` and `execute_tool` hooks are scanned.

To fix a flagged hook, replace the target with one of your own linked chats, or ask an admin to approve it.

**Web chat and API targets.** `webchat` and `api` address the in-app surfaces. The only valid target is your own user id, `webchat:<your-user-id>`, which is delivered to all of your live web chat connections. Raw web chat connection ids and any other user's id are refused. Migration `0117_hook_inapp_targets` rewrote stored `webchat:<connection id>` and `api:<anything>` targets (in `notifyChannels` and in `channelType` + `channelId`) to `webchat:<owner id>`.

**Teams.** A proactive Teams send needs a conversation reference, which Teams only provides when a message arrives from that conversation. References are persisted (`kv_store`, key `teams:convref:<id>`) and reloaded after a restart. A Teams target the bot has never seen resolves as "unresolved" rather than "not linked": `the Teams conversation cannot be resolved yet; the user must message the bot in Teams once`. Your own Teams identity (the id stored when you linked Teams) is delivered to your 1:1 conversation(s) with the bot. Teams channels and group chats need an approved destination.

**Monitors and sessions.** A monitor replies to its session's chat only if the monitor's owner may notify that chat; otherwise nothing is sent and the delivery fails with the same error. `POST /api/sessions` only creates a session on an external channel (`telegram`, `slack`, `teams`, `whatsapp`) whose chat the caller may notify; other session types are accepted as before. `PATCH /api/sessions/:id` only updates `title`, `status`, `context` and `metadata`, so a session's chat cannot be changed after creation.

#### Adding a shared destination

Admins manage the allowlist at **Admin → Notification destinations** (`/admin/destinations`):

1. **Channel**: `telegram`, `slack`, `teams` or `whatsapp`.
2. **Channel / chat id**: the id exactly as a hook would name it after the colon, e.g. `C0123ALERTS` for `slack:C0123ALERTS`.
3. **Label** (optional): a display name such as `#alerts`.
4. **For**: `everyone` approves the destination for every user on the instance (stored with no org). Choosing an org approves it only for that org's members. The org list appears only when organizations are enabled; otherwise `everyone` is the only choice.

The same (channel, id, org) can be listed once; adding it again returns `409`. The trash icon removes a destination. Additions and removals are recorded in the audit log (`settings_changed`, resource type `notification_destination`).

The page uses these admin-only endpoints (stored in the `notification_destinations` table, migration `0116`):

| Method | Path | Description |
|--------|------|-------------|
| GET | `/api/admin/notification-destinations` | List destinations and the allowed `channelTypes` |
| POST | `/api/admin/notification-destinations` | Add `{ channelType, channelId, label?, orgId? }`; `orgId` omitted or `null` means everyone. `400` for an unknown channel type, `404` for an unknown org, `409` if already listed |
| DELETE | `/api/admin/notification-destinations/:id` | Remove a destination |

#### Messaging tool: `send_message` and `send_to_user`

The same rule applies when an agent (or an `execute_tool` hook or task) uses the `messaging` tool:

- **`send_message`** (`channel`, `target`, `message`): the target must be one of your own linked chats, `webchat:<your-user-id>`, or an approved shared destination. This is enforced on every call, attended or not; approving the tool's permission prompt (or "always allow") does not widen it.
- **`send_to_user`** (`user_id`, `message`, optional `channel`): sends to the recipient's own verified linked chats. You may target only yourself. An admin may target another user only from an attended run that can prompt a human; unattended runs (cron, heartbeat, message hooks, `execute_tool`) may only target the calling user, admin or not.

When an `execute_tool` hook or a recurring task names the messaging tool with literal values, they are checked at save time: a `send_message` `channel` + `target` must pass the rule above, and a `send_to_user` `user_id` must be your own id (`A send_to_user hook can only message you`). Values containing `{{...}}` templates are only known at run time and are checked by the tool when it runs.

### Template Variables

Use `{{path.to.value}}` in `notifyMessage`, `agentPrompt`, and `webhookBody`:

| Variable | Available in triggers |
|----------|---------------------|
| `{{message.content}}` | message_received |
| `{{message.channelType}}` | message_received |
| `{{message.channelId}}` | message_received |
| `{{message.userId}}` | message_received |
| `{{agent.id}}` | agent_started, agent_completed, agent_failed |
| `{{agent.sessionId}}` | agent_started, agent_completed, agent_failed |
| `{{agent.topic}}` | agent_started, agent_completed, agent_failed |
| `{{agent.status}}` | agent_completed, agent_failed |
| `{{tool.name}}` | tool_executed |
| `{{tool.toolId}}` | tool_executed |
| `{{webhook.path}}` | webhook |
| `{{webhook.method}}` | webhook |
| `{{webhook.body.*}}` | webhook (nested fields) |
| `{{schedule.cronExpression}}` | schedule |
| `{{schedule.scheduledTime}}` | schedule |

### Conditions

Optional array of rules that ALL must match for the hook to fire:

```json
{
  "conditions": [
    { "field": "message.content", "operator": "contains", "value": "deploy" },
    { "field": "message.channelType", "operator": "equals", "value": "telegram" }
  ]
}
```

Operators: `equals`, `contains`, `matches` (regex), `gt`, `lt`, `in` (array).

### Execution Control

| Field | Purpose |
|-------|---------|
| `isEnabled` | Toggle hook on/off |
| `priority` | Higher priority hooks run first (default: 0) |
| `maxExecutions` | Stop after N runs (null = unlimited) |
| `cooldownMs` | Minimum ms between executions (default: 0) |

### Example Configurations

**GitHub push handler via inbound webhook:**
```json
{
  "name": "GitHub Push Handler",
  "trigger": "webhook",
  "triggerConfig": {
    "webhookSecret": "my-secret-123",
    "messageTemplate": "New push to {{body.repository.name}} by {{body.pusher.name}}: {{body.head_commit.message}}"
  },
  "action": "notify",
  "actionConfig": {
    "channelType": "telegram",
    "channelId": "123456789"
  }
}
```

**Notify on agent failure:**
```json
{
  "name": "Error alert",
  "trigger": "agent_failed",
  "triggerConfig": {},
  "action": "notify",
  "actionConfig": {
    "notifyChannels": ["telegram:123456789"],
    "notifyMessage": "Agent failed on topic '{{agent.topic}}'"
  }
}
```

**Scheduled daily check:**
```json
{
  "name": "Morning email check",
  "trigger": "schedule",
  "triggerConfig": { "cronExpression": "0 9 * * *", "timezone": "Europe/Berlin" },
  "action": "spawn_agent",
  "actionConfig": {
    "agentPrompt": "Check Gmail for unread emails and summarize.",
    "orchestrated": true
  }
}
```

## Inbound Webhooks

External services can trigger hooks by POSTing to `/api/hooks/incoming/:hookId`. This enables GitHub, Stripe, smart home sensors, n8n, and any HTTP-capable service to drive agent actions.

### Setup

1. Create a hook with `trigger: "webhook"` via the API or UI
2. Set `triggerConfig.webhookSecret` for authentication
3. Optionally set `triggerConfig.messageTemplate` for payload transformation
4. Configure the external service to POST to `https://your-host/api/hooks/incoming/<hook-uuid>`

### Authentication

Every request must include the webhook secret via one of:
- `Authorization: Bearer <secret>` header
- `X-Webhook-Secret: <secret>` header

Requests without valid secrets are rejected with 401.

### Payload Templating

Use Mustache-style `{{path.to.value}}` syntax to transform incoming JSON payloads into agent prompts:

```json
{
  "messageTemplate": "Push to {{body.repository.name}} by {{body.pusher.name}}: {{body.head_commit.message}}"
}
```

If no template is provided, the raw JSON payload is forwarded to the agent.

### Delivery

Results can be routed to a channel via `actionConfig`:
- `channelType` + `channelId` — direct delivery (e.g., `telegram` + `123456789`)
- `notifyChannels[]` — standard multi-channel delivery

Both follow [Who a hook may notify](#who-a-hook-may-notify).

### Example: GitHub → Telegram

```bash
# 1. Create the webhook hook
curl -X POST https://your-host/api/hooks \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "GitHub Push Alert",
    "trigger": "webhook",
    "triggerConfig": {
      "webhookSecret": "gh-secret-123",
      "messageTemplate": "Push to {{body.repository.name}} by {{body.pusher.name}}"
    },
    "action": "notify",
    "actionConfig": { "channelType": "telegram", "channelId": "123456789" }
  }'

# 2. Configure GitHub webhook to POST to:
# https://your-host/api/hooks/incoming/<returned-hook-uuid>
# with secret: gh-secret-123
```

## Scheduled Tasks

A scheduled task is a hook with `trigger: "schedule"`. The cron runner checks every 60 seconds for due hooks and executes them. In the UI, these appear under the "Scheduled Tasks" tab.

### Schedule Types

**Recurring (cron):** Runs on a repeating schedule using cron expressions. The schedule picker offers presets, interval, daily, weekly, and raw cron modes.

**One-time (datetime):** Runs exactly once at a specific date and time, then auto-disables. Set `triggerConfig.scheduledAt` instead of `cronExpression`. In the UI, use the "Date & Time" tab in the schedule picker.

### Calendar View

The **Calendar tab** in the Hooks & Tasks page shows a weekly grid of scheduled tasks:
- **Recurring tasks** appear on their next run day (green)
- **Datetime tasks** appear on their exact scheduled day (blue)
- Navigate weeks with arrow buttons, "Today" resets to current week
- Server timezone is displayed for reference

### Proposed schedules

When you ask for a schedule or reminder, the agent creates it (with your
approval, as the `write` action of the Scheduling tool asks by default). When
you did not ask, but the conversation shows recurring work or something you owe
later, it may only **offer** one with `propose_schedule`. A card above the
message box then shows the reason, the time, the full task or message, where
the result goes and what the job may do:

- **Schedule** switches it on at the time shown. **Change** picks another time.
- **No thanks** deletes it.

Until then the schedule exists switched off, marked **proposed** in Hooks &
Tasks, and never runs. An offer gives the agent no way around `write`:
switching any hook on is that action. Only the agent you talk to can make one, with one open offer per conversation and ten in
total. To get no offers, set **propose** of the Scheduling tool to deny in the
tool permissions.

### Schedule-Specific Fields

| Field | Purpose |
|-------|---------|
| `triggerConfig.cronExpression` | Cron schedule (for recurring tasks) |
| `triggerConfig.scheduledAt` | ISO 8601 datetime (for one-time tasks) |
| `triggerConfig.timezone` | Timezone (default: UTC) |
| `triggerConfig.watch` | Sources the run depends on (see [Watch](#watch)) |
| `triggerConfig.maxRunsPerDay` | At most this many runs in 24 hours (optional; no limit without it) |
| `actionConfig.quietWhenNothingNew` | The agent may end a run without a message (see [How a run ends](#how-a-run-ends)) |
| `nextRunAt` | Computed next execution time |
| `lastError` | Last execution error (null on success) |

### A run asks nobody

A hook's agent run has nobody at a client who could answer. A tool set to ASK is
refused at once, whether it is built in, of an MCP server or of a vendor CLI, and
the agent goes on without it. So is a question of the agent's own, or its request
for a secret, and a pipeline that the run starts does not wait for a budget or
quota answer. Give the run what it needs with a reviewed, scoped
grant or an ALLOW rule. If the conversation has an execution environment whose
background policy is "ask", the question is asked in the web and mobile apps and
the run waits for the answer.

### Continuing a run

A routine's agent runs in its own chat, named `Routine: <name>`. Open it from
the chat icon on the routine's row, or from the chat list, and reply there: the
reply continues from what the runs asked and answered. A routine with a thread
key has one chat per thread; those are only in the chat list.

You can also reply from a linked channel: answer the routine's message with the
app's reply or thread function. See
[Replying to a routine](CHANNELS.md#replying-to-a-routine). A message that is no
reply goes to that channel's own conversation.

### A failed run tells you

When a scheduled hook's action fails — an orchestrated agent turn that
errors, is cancelled or is refused (no model, session budget spent, input
guard), a notify that reached no channel, a webhook that answered with an
error — the cron runner sets `lastError` and posts a `schedule_failed`
notification: `Scheduled task "<name>" failed`, with the first 280
characters of the error. A missing summary never goes unnoticed, and a
schedule that keeps failing does not repeat it: only the failure that sets
`lastError` from empty notifies (one atomic update, so two overlapping runs
cannot both), and the next success clears it. A run the hook's own gates
decline (cooldown, max executions, conditions, deactivated owner) clears
`lastError`, as before. The notification is in-app (and pushed to the web
client); it is not sent to chat channels, where a hook with "send result to
my linked channels" has already delivered the turn's answer. A direct (non-orchestrated) `spawn_agent` run reports success
when the agent starts, so its later failure is reported by the agent's own
`agent_error` notification instead.

A run refused before any agent started — the server at its concurrent-agent
limit (`maxConcurrentAgents`), or, for a direct spawn, a quota or paused spend
budget — is not a failure of the schedule. `lastError` is set to
`Not started: <reason>`. A one-shot is retried (1 minute backing off to 1
hour, for 24 hours after its time) and tells you, with a `schedule_failed`
notification titled `Scheduled task "<name>" did not start`, only if it gives
up. A recurring schedule does not retry that run, so the first refusal of a
streak tells you the same way, and it runs again at its next time. A
`Not started` marker does not count as a failure streak: if a later run
starts and fails, that failure notifies as usual.

### Watch

A recurring schedule whose action is an orchestrated `spawn_agent` turn may
name the sources it depends on in `triggerConfig.watch` (at most 5). Before
each scheduled run the scheduler reads them **without a model call** and
hashes what it read, together with the hook's action config, into a
fingerprint (`rust/crates/octipus-api/src/schedule_watch.rs`). The run is
**skipped** only when

1. every source was read,
2. the fingerprint equals the one the previous run recorded, and
3. that previous run confirmed success (the turn reported `outcome:
   "success"`; a refusal does not).

A skipped run starts no agent and spends no tokens. The execution log records
it as `status: "skipped"` with `result.reason: "unchanged"`; it does not touch
`lastError` and is not a failure.

```json
{
  "trigger": "schedule",
  "triggerConfig": {
    "cronExpression": "*/30 * * * *",
    "watch": [
      { "kind": "url", "url": "https://status.example.com" },
      { "kind": "file", "path": "reports/today.md" },
      { "kind": "tasks" }
    ]
  },
  "action": "spawn_agent",
  "actionConfig": { "orchestrated": true, "agentPrompt": "Tell me what changed and what needs me." }
}
```

| `kind` | Reads |
|--------|-------|
| `url` (`url`) | A public HTML page (5 MB at most): the hash of its title and article text, through the SSRF guard and the egress policy |
| `file` (`path`) | A file or directory in the owner's workspace. A file up to 5 MB by content, a larger one by size and modification time; a directory by its entries' names, sizes and times (not recursive, at most 1000). A missing path is an observation too |
| `command` (`command`) | Its exit code: 0 runs, 1 to 125 skips. See below |
| `tasks` | The owner's personal task board: count and latest update |
| `inbox` | The ids of the inbox mail of the last 3 days (Gmail's bulk tabs excluded); needs the `inbox` module and a connected mailbox |
| `github_prs` | Open pull requests by the token's user whose checks are failing, through the server's `gh`; admins only, and a DENY on `github/read` wins |

In the web editor this is the **Watch** list of a recurring agent schedule:
one source per line (`url https://…`, `file reports/today.md`,
`command test -s inbox.csv`, `tasks`, `inbox`, `github_prs`).

A `command` is a check of its own. It runs before the other sources are read,
through the owner's shell tool: with the owner's permissions and execution
environment, unattended, for at most 60 seconds. If it ends with a code from 1
to 125, the run is skipped and logged with `result.skipped: "precheck"`. With
code 0 the other sources decide; if there are none, the run goes ahead. A
command that is refused, not found or killed says nothing about the task, so
the run goes ahead.

Nobody can answer an approval request at that time. A command that would ask
first, as shell commands do by default, is therefore refused. Allow it first on
the **Tools** page or, for one command and a limited time, under **Permissions**
(tool `shell`, action `execute`, scope **Command pattern**).

**Run now** (the test button) always runs.

- **Unavailable is never unchanged.** A source that fails, takes longer than
  20 seconds, is switched off or is not connected makes the run go ahead, and
  that run leaves no fingerprint to compare the next one with.
- A source that stays unreadable for 10 minutes or more is reported once, as an
  in-app notification. A single blip is not.
- The first run, a run after a failed, refused or interrupted one, a run while
  another is in progress, and a run after an edit of the prompt or the watch
  list always go ahead.
- The fingerprint is read again **after** a successful run, so what the run
  itself wrote to a watched source is no change next time. A change someone
  else made while it ran is absorbed too.
- The hook's own gates (cooldown, max executions, conditions, deactivated
  owner) come first: a hook they decline is not probed.
- A skip is decided on what is watched. A prompt that also depends on something
  else, such as the date or another site, misses those changes.
- A page that builds its content with JavaScript or changes its text on every
  request is read as such; there is no selector.

Validation (`rust/crates/octipus-api/src/routes/hooks/rules.rs`):

- Only recurring, orchestrated `spawn_agent` schedules can watch. A one-shot
  (`scheduledAt`), a schedule that is not routed through the root agent and a
  digest (`awayDigestHours`) are refused with "remove `watch`".
- An invalid list (more than 5 sources, an unknown kind, a missing or
  non-http(s) URL, unknown keys) is refused with the first issue.
- Editing only the action of a hook whose stored watch it can no longer carry
  (turning off "Route through rootAgent", say) is refused; a hook whose stored
  watch was already ineligible stays editable.
- `triggerConfig.watchState` (fingerprint, `running` / `success` / `failed` /
  `unconfirmed`, run id) is written only by the server; the API drops a value
  sent by a client. Of two overlapping runs only the later one records it.

### How a run ends

A scheduled agent run (`spawn_agent` with `orchestrated: true`) is told how to
close its answer. The closing line is removed before the answer is sent or
logged.

- `TASK_FAILED: <why>`: the agent answered but could not do the task. The run
  counts as failed, with the reason in `lastError`, and you are told once per
  streak.
- `NO_UPDATE`: there is nothing new to say, so nothing is sent to your linked
  channels. Only offered with **Send nothing when there is nothing new**
  (`actionConfig.quietWhenNothingNew`), which is off by default.

### Pause after failures

A recurring `spawn_agent` schedule that fails waits before it asks a model
again: 15 minutes after the first failure, then 30 minutes, 1 hour, 2 hours and
at most 4 hours. Schedules that run less often than that do not notice it. A
success or an edit of the action ends the pause, and **Run now** ignores it. The
log shows `result.skipped: "backoff"` with the time it ends.

`triggerConfig.maxRunsPerDay` limits the runs of a recurring schedule in any 24
hours, if you set it. Runs above it are logged as `result.skipped:
"daily_limit"`. Several skips in a row for the same reason make one log entry.

### Cron Expression Format

```
* * * * *
│ │ │ │ │
│ │ │ │ └── Day of week
│ │ │ └──── Month
│ │ └────── Day of month
│ └──────── Hour
└────────── Minute

*/5 * * * *     Every 5 minutes
0 * * * *       Every hour at :00
0 9 * * *       Daily at 9:00 AM
0 */2 * * *     Every 2 hours
0 9 * * 1-5     Weekdays at 9:00 AM
```

Each field takes `*`, a number, a range (`1-5`), a step (`*/15`, `9-17/2`) or a
comma list; months and weekdays also take three-letter names (`JAN`, `MON`), and
both 0 and 7 are Sunday. When the day of the month and the day of the week are
both restricted, a day that matches either one runs. A bare `*` for the minute
means :00, not every minute (write `*/1` for that). Times are in the server's
time zone.

### Away digest in a hook prompt

A `spawn_agent` hook may set `actionConfig.awayDigestHours` (a positive
number). Before the run, the owner's "while you were away" digest for that
many hours (`rust/crates/octipus-api/src/routes/digest.rs`: finished and failed agents, pipelines
finished or waiting, pending approvals, new to-dos, unread count) is rendered
as markdown and prepended to `agentPrompt`. No model call is spent on it, and
a digest that cannot be built is logged and skipped rather than failing the
hook.

### Daily Briefing (seeded)

Every user gets one scheduled hook at registration, **Daily Briefing**: weekdays
at 08:00 (UTC by default), an orchestrated `spawn_agent` turn whose result is
delivered to the user. The prompt is integration-agnostic — it always reads the
to-do list and notifications, and only reads calendar / mail / GitHub when those
tools are connected, finishing with the three actions to take first. It is an
ordinary hook: edit the schedule or timezone, pause it, or delete it on the
Hooks page. It costs one agent turn per weekday.

Users who registered before it existed, or who paused it, can bring it back:

```bash
curl -X POST localhost:3005/api/hooks/briefing -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"timezone":"Europe/Berlin"}'
curl -X DELETE localhost:3005/api/hooks/briefing -H "Authorization: Bearer $TOKEN"   # pause
```

Code: `rust/crates/octipus-api/src/heartbeat.rs`. The heartbeat ([HEARTBEAT.md](./HEARTBEAT.md)) is
the complementary loop — silent unless something is pending, off by default.

### Task Status (derived)

| Status | Condition |
|--------|-----------|
| `active` | `isEnabled` and no `lastError` |
| `paused` | `!isEnabled` |
| `error` | `lastError` is set — check execution log for details |

## Execution Log

Every hook and recurring task execution is recorded in the `hook_executions` table. View logs in the UI under Hooks > Execution Log tab.

Each log entry contains:
- **source**: `hook` or `manual_test`
- **status**: `success` or `error`
- **triggerType / actionType**: what fired and what ran
- **result**: full action output (JSON)
- **error**: error message if failed
- **durationMs**: execution time
- **triggerContext**: sanitized snapshot of what triggered the hook

### Debugging Hooks

1. Go to Hooks page > click the history icon on the hook row
2. Or switch to "Execution Log" tab for all executions
3. Expand an entry to see full result/error and trigger context
4. If no executions appear, verify:
   - Hook is enabled
   - Trigger config matches (channel types, patterns, webhook path)
   - Conditions aren't filtering everything out
   - Cooldown hasn't blocked it
   - Max executions hasn't been reached

## API Endpoints

### Hooks

| Method | Path | Description |
|--------|------|-------------|
| GET | `/api/hooks` | List user's hooks |
| POST | `/api/hooks` | Create hook |
| GET | `/api/hooks/:id` | Get hook |
| PATCH | `/api/hooks/:id` | Update hook |
| DELETE | `/api/hooks/:id` | Delete hook |
| POST | `/api/hooks/:id/toggle` | Enable/disable. A repeating schedule that was off past its time waits for the next one; a one-time job keeps its time |
| POST | `/api/hooks/:id/test` | Trigger manually |
| GET | `/api/hooks/:id/executions` | Execution history for hook |
| GET | `/api/hooks/executions/all` | All user executions |
| GET | `/api/hooks/suggestions` | Suggested hooks |
| POST | `/api/hooks/suggestions/:suggestionId/apply` | Apply suggestion |
| POST | `/api/hooks/briefing` | Ensure (create / re-enable) the seeded Daily Briefing; optional `timezone`, `cronExpression` |
| DELETE | `/api/hooks/briefing` | Pause the Daily Briefing |

### Recurring Tasks (compatibility)

The `/api/recurring-tasks` endpoints still work as a compatibility layer — they map to schedule-triggered hooks internally.

| Method | Path | Description |
|--------|------|-------------|
| GET | `/api/recurring-tasks` | List schedule hooks |
| POST | `/api/recurring-tasks` | Create schedule hook |
| GET | `/api/recurring-tasks/:id` | Get schedule hook |
| PATCH | `/api/recurring-tasks/:id` | Update schedule hook |
| GET | `/api/recurring-tasks/:id/executions` | Execution history |
| DELETE | `/api/recurring-tasks/:id` | Delete schedule hook |

## Swarm Lifecycle Events

The swarm root agent (Root agent → Agent → Subagent) publishes its own gateway event family (`swarm.*`) alongside the older `agent.*` events. These are pure observability signals — they are **not** hook triggers today (the hook system matches on `agent_*` triggers, which still fire for every swarm node because every node is also an agent). If you need to react to swarm-specific state — fan-out breach, cycle blocks, budget warnings — subscribe on the gateway instead of the hook system.

| Event | When it fires |
|-------|---------------|
| `swarm.node_spawned` | A new Root agent / Agent / Subagent is created. Payload includes `rootSessionId`, `nodeId`, `parentNodeId`, `kind`, `depth`, `topicPath`, `role`, `model`, `budgets`, and `taskBriefPreview`. The legacy `expertId` field may still be present for wire compatibility but is currently null after the expert layer was retired. |
| `swarm.node_completed` | Node finished; `ChildResult` is attached (status + output + usedTokens + durationMs). |
| `swarm.budget_warning` | Node crossed its budget warning threshold. |
| `swarm.call_graph_cycle_blocked` | Duplicate / ancestor-chain fingerprint rejected a spawn. |

All `swarm.*` events participate in the gateway replay buffer (`swarm.*` pattern); subscribers can catch up after reconnect.

Wake-gate: a task in the background task queue can carry a `wakeGate` (`command` or `http`), evaluated just before the task runs (`rust/crates/octipus-api/src/task_queue.rs`). A gate that says "not now" defers the task. A gate that cannot be evaluated also defers it and counts as drift; a `tool` gate has no evaluator in the Rust backend and always counts as drift. After too many drift skips the task fails closed. Scheduled hooks do not carry a wake gate.

**Last updated 2026-12-26.** Checked against the Rust source. Examples were reviewed in code without running a live instance.

## Checking a run

In **Schedules & hooks**, choose **Execution Log** or open the execution log beside a schedule. Expand a run to see its recorded result or failure. **Agent started** links to the agent when available. Check there for progress, approvals and output. A successful start alone says nothing about the final report.

Notification counts describe the original attempt. A queued target can receive the message later. Check the destination before sending again. A skipped target may need a new linked chat or administrator approval. **Reload history** only reads the log.

From a schedule’s log, **Manage automation** opens the schedules list. Pause stops future scheduled runs. It cannot recall messages or reverse earlier work. If the change cannot be confirmed, check the current status before trying again.
