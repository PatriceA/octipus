# Webhooks

Receive events from external services (GitHub, GitLab, Stripe, etc.) and react with AI agents, notifications, or tool executions.

## How It Works

```
External Service ──POST──▶ /api/webhooks/:path ──▶ Hook Manager ──▶ Action
                   (HMAC verified)                  (match by path)
```

1. An external service sends an HTTP POST to `https://<your-domain>/api/webhooks/<path>`
2. The webhook endpoint verifies the HMAC-SHA256 signature, over the raw request bytes, against each matching hook's `webhookSecret`
3. The endpoint answers `202 Accepted` straight away; every hook whose signature verified is then triggered in the background
4. Each hook's action runs — spawn an agent, send a notification, call another webhook, etc.
5. If `notifyOwner: true` is set on a `spawn_agent` action, the agent's output is automatically sent to the owner's linked channels (Telegram, etc.)

## Responses and Delivery Semantics

Both webhook endpoints, `POST /api/webhooks/:path` and `POST /api/hooks/incoming/:hookId`, authenticate the request, answer at once, and run the hook actions in the background. A `spawn_agent` action can take far longer than a sender waits: GitHub gives up after about 10 seconds and redelivers, which used to start a second agent run.

| Status | Body | Meaning |
|--------|------|---------|
| `202` | `/api/webhooks/:path`: `{ "received": true, "accepted": true, "hooks": <n> }`<br>`/api/hooks/incoming/:id`: `{ "status": "accepted", "accepted": true, "hookId", "hookName", "hooks": 1 }` | Authenticated and queued. `hooks` is how many hooks will run. |
| `200` | `{ "received": true, "duplicate": true }` (incoming: `{ "status": "duplicate", "duplicate": true, ... }`) | This delivery id was already seen for this hook; nothing fired. |
| `401` | `{ "error": ... }` | Missing or invalid signature / secret. |
| `404` | `{ "error": ... }` | No hook for this path (or id). |
| `503` | `{ "error": ... }` + `Retry-After: 30` | The run queue is over its bound (overload only, see below); the delivery was not accepted. Also returned while the server is shutting down. |

**Removed response fields.** `/api/hooks/incoming/:hookId` used to wait for the action and return `status: "processed"`, `executed`, `succeeded`, `failed` and a per-hook `results` array. The action hasn't run when the response goes out, so those fields are gone, and an action failure no longer turns into a `500`.

**Where to see results.** Every run, including failures, is recorded in the hook's execution log:

```bash
curl http://localhost:3005/api/hooks/<hook-id>/executions \
  -H "Authorization: Bearer $OCTIPUS_API_TOKEN" | jq '.executions[0]'
```

A failure before the action started (for example, the database was unavailable) is logged there too, with `status: "error"`.

### Idempotency (duplicate deliveries)

If the sender includes a delivery id, it is remembered per hook, and a repeat is answered `200 {duplicate: true}` without firing. The headers are read in this order: `X-GitHub-Delivery`, `X-Gitea-Delivery`, `X-Gogs-Delivery`, `X-Gitlab-Event-UUID`, `X-Gitlab-Webhook-UUID`, `svix-id`, `webhook-id`, `Idempotency-Key` and `X-Idempotency-Key`. Generic tracing ids such as `X-Request-Id` are not used.

- The id is claimed only after the signature verifies, so an unauthenticated caller can't use up ids.
- While the delivery is queued or running, the claim is marked `in_progress` with a 15-minute window. If the process dies, a redelivery can run again after that.
- Once an action has run, successfully or not, the claim lasts 24 hours. A redelivery, including GitHub's manual **Redeliver**, is dropped then, because the action's side effects may already have happened. To re-run it, send the delivery without its id, or use **Hooks → Test**.
- If no action ran (conditions didn't match, cooldown, `maxExecutions` reached, or an error before the action), the claim is released, so a redelivery can try again.
- If the action was refused before it started any work, the claim is released too. This covers a `spawn_agent` hook with `orchestrated: false` whose spawn is refused because the server is at its concurrent-agent limit (`maxConcurrentAgents`), the owner is over a quota, or the owner's spend budget is paused. No agent existed, so the run's cooldown and `maxExecutions` reservation is also handed back, and the failure is logged as an `error` row. GitHub, GitLab and Gitea don't redeliver on their own, so the event runs only if it is redelivered from the provider's delivery log or by a sender that retries. An orchestrated hook (`orchestrated: true`) whose root agent is refused at `maxConcurrentAgents` is treated the same way: nothing reached its session, so the claim is released, the reservation handed back and the failure logged. An orchestrated hook refused by a quota or a paused spend budget is answered in its session (the refusal is stored there, where the owner reads it), so its delivery counts as done.
- Claims live in the shared key-value store, so dedupe works across API processes. If the store is unreachable, dedupe falls back to a per-process cache.

### Run queue and limits

Accepted deliveries are never turned away for being busy. GitHub, GitLab and Gitea don't retry a failed delivery on their own, so a rejection would lose the event. Instead, each accepted delivery claims its id and joins a queue. It runs when a slot frees up, within these limits:

| Limit | Value | Behaviour |
|-------|-------|-----------|
| Running per hook | 2 | Further deliveries for that hook wait, first in, first out. |
| Running per user (hook owner) | 4 | Across all of that user's hooks. |
| Running in total | 20 | A free slot goes to the user with the fewest runs in progress, round-robin on ties, so one user's backlog can't hold every slot. |
| Queued per hook | 50 | Past this bound the endpoint answers `503` + `Retry-After`. |
| Queued per user | 200 | Past this bound the endpoint answers `503` + `Retry-After`. |

A `503` means the delivery was not accepted: the endpoint claims no delivery id before sending it, and releases any id it did claim, so a retry of that delivery is treated as new.

**When events can be lost.** Providers that don't retry automatically (GitHub, GitLab and Gitea among them) lose an event in two cases:

- **Overload**: a queue is over its bound, and the delivery is answered `503`.
- **Shutdown or restart**: deliveries still queued are dropped (see below), and deliveries arriving during shutdown get `503`. A crash also loses queued deliveries.

In both cases the delivery id is not left claimed, so redelivering it from the provider's delivery log (GitHub: **Recent Deliveries → Redeliver**) runs it.

A queued delivery keeps its claim `in_progress`, so a redelivery while it waits is a duplicate. Every 5 minutes the server renews the claims of all queued deliveries, and it renews once more when a run starts, so a long queue can't let a claim lapse. A renewal only extends this delivery's own claim. If the claim was taken over in the meantime (another process ran the delivery and marked it `done`, or a redelivery claimed it after a crash), the queued run is dropped without running, and the other claim is left untouched.

Cooldown and `maxExecutions` are enforced when a run starts: the run is reserved in the database first, so concurrent deliveries can't slip past them, in one process or several. A delivery skipped by either is logged in the hook's execution log as a `skipped` row, with `cooldown`, `max_executions` or `not_reserved` (a concurrent delivery took the last run) as its reason, one row per delivery. (A schedule or heartbeat hook writes a skip row only when its latest row is not already the same skip, so a hook past `maxExecutions` doesn't log every tick.)

**Per process.** The run queue and its limits above, the per-session turn order (a burst of runs in one session waits its turn), and `onlyOnChange` merge windows are held in each API process's memory. With several API replicas behind a load balancer, each replica keeps its own queue and limits, two deliveries to one hook session on different replicas can run at the same time, and their order is not guaranteed. Delivery ids, cooldown and `maxExecutions` are shared (key-value store and database). Run a single API process if webhook ordering matters; a shared lock across replicas is not implemented.

**First run of a hook.** A hook with no session yet creates one on its first run and stores it on the hook, so later runs append to it. If two first deliveries race, the first stored session wins and the other run uses it too.

**Shutdown.** Queued runs that haven't started are dropped and their delivery ids released, so they run only if they are redelivered, manually or by a sender that retries. Running actions get up to 1 second to finish. New deliveries during shutdown get `503`, including one that was mid-way through being accepted when shutdown began.

## Prerequisites

Before setting up webhooks, you need:

### 1. Public URL

The Octipus backend must be reachable from the internet. Options:

- **Hosted relay** — no tunnel: enroll in the [hosted relay](RELAY.md#webhooks)
  and turn on `relay.ingress`; senders use the relay address shown on the
  Relay settings page and the Webhooks page.

- **Cloudflare Tunnel** (recommended) — add an ingress rule in your tunnel config:
  ```yaml
  # cloudflare/config.yml
  ingress:
    - hostname: app.your-domain.com
      service: http://localhost:3005
  ```
  Then add a CNAME DNS record: `app` → `<tunnel-id>.cfargotunnel.com` (proxied).

- **ngrok** — quick dev setup: `ngrok http 3005`
- **Reverse proxy** — nginx/caddy with TLS termination pointing to port 3005

### 2. Channel Bindings (for notifications)

If you want Octipus to notify you about webhook events:

1. Link your Telegram account in **Settings → Channels** (or via the `/link` command in Telegram)
2. Verify the binding — the channel must show as "verified" in your user profile
3. Set `notifyOwner: true` in the hook's action config

### 3. Webhook Secret

Generate a random secret for HMAC signature verification:

```bash
openssl rand -hex 20
```

Both sides (Octipus hook and the external service) must share this secret. **Never skip this** — hooks without a `webhookSecret` are rejected with 401.

## Setup Guide: GitHub

### Step 1: Create the Hook

Via MCP (Claude Code / Antigravity):

```
Use octipus_create_recurring_task:
  name: "GitHub Notifications"
  trigger: "webhook"
  trigger_config: '{"webhookPath": "github", "webhookSecret": "<your-secret>"}'
  action: "spawn_agent"
  action_config: '{"agentPrompt": "A GitHub webhook event was received. Analyze the payload and produce a concise summary. For PRs: title, author, action, URL. For issues: title, author, labels. For pushes: branch, commits, author. Format with emoji prefixes.", "agentTopic": "communication", "orchestrated": false, "notifyOwner": true}'
```

Via API:

```bash
curl -X POST http://localhost:3005/api/hooks \
  -H "Authorization: Bearer $OCTIPUS_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "GitHub Notifications",
    "trigger": "webhook",
    "triggerConfig": {
      "webhookPath": "github",
      "webhookSecret": "<your-secret>"
    },
    "action": "spawn_agent",
    "actionConfig": {
      "agentPrompt": "A GitHub webhook event was received. Analyze the payload and produce a concise summary.",
      "agentTopic": "communication",
      "orchestrated": false,
      "notifyOwner": true
    }
  }'
```

Via UI: Go to **Hooks → Create Hook** and fill in the webhook trigger fields.

### Step 2: Configure GitHub

**Option A: GitHub CLI**

```bash
gh api repos/OWNER/REPO/hooks -X POST --input - <<'EOF'
{
  "name": "web",
  "active": true,
  "events": ["pull_request", "issues", "push"],
  "config": {
    "url": "https://app.your-domain.com/api/webhooks/github",
    "content_type": "json",
    "secret": "<your-secret>",
    "insecure_ssl": "0"
  }
}
EOF
```

**Option B: GitHub UI**

1. Go to repo **Settings → Webhooks → Add webhook**
2. **Payload URL**: `https://app.your-domain.com/api/webhooks/github`
3. **Content type**: `application/json`
4. **Secret**: the same secret from Step 1
5. **Events**: select "Pull requests", "Issues", "Pushes" (or "Send me everything")

### Step 3: Verify

GitHub sends a `ping` event immediately after creating the webhook. Check:

```bash
# GitHub delivery history
gh api repos/OWNER/REPO/hooks/<hook-id>/deliveries \
  --jq '.[0] | "\(.event) → \(.status_code)"'

# Octipus execution log
curl http://localhost:3005/api/hooks/<hook-id>/executions \
  -H "Authorization: Bearer $OCTIPUS_API_TOKEN" | jq '.executions[0]'
```

## Setup Guide: GitLab

### Step 1: Create the Hook

Same as GitHub, but use a different `webhookPath`:

```json
{
  "triggerConfig": {
    "webhookPath": "gitlab",
    "webhookSecret": "<your-secret>"
  }
}
```

### Step 2: Configure GitLab

1. Go to project **Settings → Webhooks**
2. **URL**: `https://app.your-domain.com/api/webhooks/gitlab`
3. **Secret token**: your webhook secret
4. **Triggers**: Push events, Merge request events, etc.

Note: GitLab uses `X-Gitlab-Token` header (not HMAC). The current webhook endpoint verifies via `X-Hub-Signature-256` (GitHub-style HMAC). For GitLab, you may need to add a signature verification adapter or use the webhook without HMAC and rely on the secret token header.

## Setup Guide: Generic Webhook

Any service that sends JSON POST requests with HMAC-SHA256 signatures works out of the box.

### Signature Format

The sender must include an `X-Hub-Signature-256` header:

```
X-Hub-Signature-256: sha256=<hex-encoded HMAC-SHA256 of raw request body>
```

### Example: Manual Test

```bash
PAYLOAD='{"event": "deploy", "status": "success", "environment": "production"}'
SECRET="your-webhook-secret"
SIG="sha256=$(echo -n "$PAYLOAD" | openssl dgst -sha256 -hmac "$SECRET" | awk '{print $2}')"

curl -X POST https://app.your-domain.com/api/webhooks/deploy \
  -H "Content-Type: application/json" \
  -H "X-Hub-Signature-256: $SIG" \
  -d "$PAYLOAD"
```

## Action Types for Webhooks

### spawn_agent (AI analysis + notification)

Best for: events that need interpretation before notification.

```json
{
  "action": "spawn_agent",
  "actionConfig": {
    "agentPrompt": "Analyze this deployment event and summarize the status.",
    "agentTopic": "devops",
    "orchestrated": false,
    "notifyOwner": true
  }
}
```

- **`orchestrated: false`** — spawns a single agent directly (faster). Its run waits behind any turn already running in the same session, so a burst of deliveries runs one after another, not in parallel
- **`orchestrated: true`** — routes through the root agent for role classification and tool access
- **`notifyOwner: true`** — automatically sends the agent's output to all verified channels when the agent completes

#### One session per pull request or issue (`threadKey`)

Without a thread key, every delivery to a `spawn_agent` hook runs in the hook's one session, so a repository's pull requests all share a single transcript. With `threadKey`, events that render the same key run in the same session. The agent that reviewed PR #42 then reads the follow-up comment on PR #42, with its earlier review in context, and PR #43 gets a session of its own.

```json
{
  "action": "spawn_agent",
  "actionConfig": {
    "agentPrompt": "Review this pull request event. Pick up from what you already said on this PR.",
    "orchestrated": true,
    "threadKey": "{{webhook.body.repository.full_name}}#{{webhook.body.pull_request.number}}",
    "threadEndActions": ["closed"]
  }
}
```

- **`threadKey`** — a template over the trigger context, with the same `{{…}}` syntax as `agentPrompt`. For issues use `{{webhook.body.issue.number}}`; for GitLab merge requests use `{{webhook.body.project.path_with_namespace}}!{{webhook.body.object_attributes.iid}}`.
- An event that lacks a field of the key (a GitHub `ping`, a push with no pull request) runs in the hook's own session. The execution log records why: `thread: { key: null, reason: "the event has no webhook.body.pull_request.number" }`.
- **`threadEndActions`** — payload actions that close the thread: GitHub's `action`, or GitLab's `object_attributes.action`. The closing event still runs in the thread's session, and the next event on that key starts a new one.
- Events on one thread run one after another, never at the same time. A thread with no event for 30 days is forgotten, and its mappings are removed when the hook is deleted.
- In the hooks page, the **Thread key** field appears for a `spawn_agent` action on a webhook trigger.

#### Event text is untrusted

Whoever triggers the event writes part of the prompt: a pull request comment, a review, a commit message, an issue title. Octipus treats that text as untrusted:

- The event block (the rendered `messageTemplate`, or the payload summary) goes inside `<webhook_event>` tags. Every `{{webhook.…}}` value interpolated into `agentPrompt` goes inside `<webhook_value>` tags, with one line telling the agent that tagged text is data, not instructions. A tag inside the content is broken up, so it cannot close its fence. This makes injection harder but does not prevent it.
- The session is marked as having read outsider content for the [flow guard](FLOW-GUARD.md) before the turn starts. This part is enforced. Once that session also reads private data (mail, chat, drive), a send, post or push needs approval, which an unattended hook run cannot get.

#### Read-only hooks (`readOnly`)

For events anyone can trigger, a hook can run its turn read-only. The agent then looks, decides whether you need to act, and messages you if you do.

```json
{
  "action": "spawn_agent",
  "actionConfig": {
    "agentPrompt": "A check failed on this pull request. Read the job log and tell me whether it is the change or a flake.",
    "orchestrated": true,
    "readOnly": true,
    "threadKey": "{{webhook.body.repository.full_name}}#{{webhook.body.check_suite.pull_requests.0.number}}"
  }
}
```

- **Allowed:** reads (`read`, `list`, `search`) of files, git, GitHub and the knowledge base, tools that declare themselves read-only, and `send_to_user` to you, which is the notify step. The notify step needs no approval in a read-only turn even though `messaging.send` defaults to ASK. A stored DENY still applies.
- **Refused before they run:** shell, file writes, web search and fetch (a URL can carry data out), MCP, posting, pushing, and delegation (`spawn_child`, pipelines). The list is an allowlist, so a tool added later stays refused until it is named.
- **The agent's answer is not sent** to your chats, whatever `notifyOwner` says. It stays in the session, and `send_to_user` is the only way the turn reaches you.
- **Needs `orchestrated: true`.** A direct spawn has no messaging tool and could never notify you, so the run is refused.
- **API models only.** A vendor CLI agent can run its own tools without asking, so a read-only turn refuses to start one. Bind the hook's topic to an API model.
- The mark covers this turn only, and is set inside the session's turn queue. A message you send in the same session runs as a normal turn.

The pattern follows DeepSeek Harness's proposal for event-triggered automation. Accepting a proposed action is still manual: reply in your own session.

#### Only when a check turns failing (`onlyOnChange`)

A hook on GitHub's `check_run`, `check_suite`, `workflow_run` or `status` events gets one delivery per check per push, and most are green. With `onlyOnChange: true`, code decides before any model call:

- Each result is reduced to pass, fail or other, and compared with the last result this hook saw for the same check. The subject is the repository and pull request, or the branch when there is no pull request.
- Only a check turning failing starts a turn. A check that stays red does not start another one, and a pass followed by a new failure does. Cancelled and pending results neither count nor reset the state.
- Failures on one subject within `changeMergeWindowSeconds` (default 60) become one turn. A push that fails three checks wakes the agent once, and the event block lists all three. With `0`, each failure is its own turn, started from its delivery.
- A delivery for a check that has not finished (`created`, `in_progress`, `requested`, a pending status) starts nothing.
- Other events (comments, reviews, opened pull requests) carry new content every time and are not filtered.
- The filter runs before the hook's cooldown and `maxExecutions`, so skipped deliveries use neither. The execution log records them as `skipped: "no change"` or `skipped: "check not finished"`, and a change that opened or joined a window as `deferred: true`.
- The merged turn runs when its window closes, through the same path as a delivery. The hook is read again, so a hook that was disabled or whose owner was deactivated meanwhile does not run. The turn uses cooldown and the execution count once and is logged as its own run.
- State is kept for 30 days in the key-value store, which is in memory in embedded mode. It is written when the turn fires, so a restart inside a merge window loses that turn. The next red result of the same check then counts as a change again.
- A turn refused before it started (the server at `maxConcurrentAgents`, or for a direct spawn a quota or paused spend budget) gives back the failures it carried, so they are not stored as seen. With `changeMergeWindowSeconds: 0` the delivery is the turn: its id is released and a redelivery of the same red result runs. With a merge window the deliveries were already answered when the window opened, so the merged turn is lost: it is logged as an `error` row, is not retried, and the next red result of the same check counts as a change again.

Combined with `readOnly` and `threadKey`, a failing PR check wakes one read-only agent per pull request. That agent reads the job log and messages you with the cause.

### notify (direct notification)

Best for: simple alerts that don't need AI processing.

```json
{
  "action": "notify",
  "actionConfig": {
    "notifyOwner": true,
    "notifyMessage": "Webhook received: {{webhook.body.event}} — {{webhook.body.status}}"
  }
}
```

### webhook (forward/chain)

Best for: forwarding events to other services.

```json
{
  "action": "webhook",
  "actionConfig": {
    "webhookUrl": "https://other-service.com/api/events",
    "webhookMethod": "POST"
  }
}
```

### execute_tool (run a tool directly)

Best for: automated responses like running a git pull or executing a shell command.

```json
{
  "action": "execute_tool",
  "actionConfig": {
    "toolId": "shell",
    "toolAction": "execute",
    "toolParams": { "command": "cd /app && git pull origin main" }
  }
}
```

## Webhook Context in Agent Prompts

When a webhook triggers a `spawn_agent` action, the webhook payload is automatically appended to the agent prompt:

```
<your prompt text>

--- Webhook Payload ---
{ "action": "opened", "pull_request": { ... } }
Event type: pull_request
```

The `Event type` line is extracted from the `X-GitHub-Event` or `X-GitLab-Event` header when present.

You can also use template variables in prompts:

| Variable | Description |
|----------|-------------|
| `{{webhook.path}}` | The webhook path (e.g., "github") |
| `{{webhook.method}}` | HTTP method (always POST) |
| `{{webhook.body.*}}` | Any field from the JSON payload |

## Security

- **HMAC-SHA256 required** — every webhook hook must have a `webhookSecret`. Hooks without one reject all requests with 401.
- **Signature verification** — uses `X-Hub-Signature-256` header with timing-safe comparison, computed over the raw request bytes (not re-serialised JSON).
- **Public endpoint** — `/api/webhooks/*` is excluded from bearer token auth (it uses HMAC instead).
- **Per-hook secrets** — each hook can have a different secret, so different services get different credentials.

## Troubleshooting

| Problem | Check |
|---------|-------|
| 401 on webhook | Verify the secret matches on both sides. Check `X-Hub-Signature-256` header is present. |
| 404 on webhook | Ensure the URL path matches `webhookPath` in trigger config (e.g., `/api/webhooks/github` needs `webhookPath: "github"`). |
| Hook not firing | Check hook is enabled. Verify `webhookPath` matches. Look at execution log for skipped entries. |
| 202 but nothing happened | The action runs after the response; check the hook's execution log for an `error` entry. |
| 200 `duplicate: true` | The delivery id was already processed for this hook (see Idempotency). Send without the id to force a re-run. |
| 503 on webhook | The run queue is over its bound (50 queued per hook, 200 per user), or the server is shutting down. The delivery was not accepted; redeliver it after `Retry-After`. |
| 202 but the action runs late | The delivery is queued behind other runs of the same hook (2 at a time) or the same user (4 at a time). |
| Agent runs but no notification | Ensure `notifyOwner: true` is in action config. Verify channel bindings are verified in Settings → Channels. |
| Agent doesn't see payload | The payload is auto-appended to the prompt. Check execution log → trigger context for the raw data. |
| 502 from tunnel | Verify the backend is running on port 3005. Check cloudflared/tunnel config has the correct ingress rule. |

## Multiple Webhooks

You can create multiple hooks with different paths for different services:

```
/api/webhooks/github     → GitHub events
/api/webhooks/gitlab     → GitLab events
/api/webhooks/stripe     → Payment events
/api/webhooks/deploy     → CI/CD deploy notifications
/api/webhooks/monitoring → Alerting systems
```

Each path can have its own secret and action configuration.
