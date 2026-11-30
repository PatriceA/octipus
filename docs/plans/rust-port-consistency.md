# Rust port: cross-process consistency audit

Status: audit for plan item 20a34fbe (2026-11-25), against `rust-port` at `81b5791c`. It applies to every route group that moves native before Phase 6, while `src/` stays frozen as the Node reference.

## 1. Why this audit exists

During phases 2 to 5 the Rust front serves the native route groups and proxies everything else to Node. Both processes share one Postgres. A write served by Rust is visible to Node only through what Node reads back from Postgres: rows, `kv_store` keys, and the NOTIFY channels Node LISTENs on. Node also keeps state that no other process can reach: the gateway event bus, in-memory caches, running agents, and in-process queues. If a Node handler updates that state as a side effect of a write, the same write served by Rust leaves Node stale. Node cannot be changed before Phase 6, so each route group gets one of three verdicts:

| Verdict | Meaning |
|---|---|
| **NATIVE-SAFE** | The group has no Node-visible side effect, or its only side effects travel through Postgres (rows, `kv_store` keys, existing NOTIFY channels). Rust can reproduce those byte for byte. |
| **MOVE-WITH-&lt;group&gt;** | A side effect lands in Node process memory and a Node subsystem consumes it. The group, or the listed operations, flips together with that consumer. In most cases the consumer is the WebSocket gateway (item 3j). |
| **NEEDS-NODE-SWITCH** | Rust can only take the group over if Node changes. That means an upstream patch under `docs/plans/upstream/` and a user decision. |

Unless a row says otherwise, read operations (GET) are NATIVE-SAFE in every group. They change nothing Node holds. The exceptions are reads that report Node's own process state (running agents, the queue drain state, scheduler stats, presence, logs, metrics); those rows say so.

## 2. Shared mechanisms (the evidence the table refers to)

### 2.1 Postgres-carried channels: Rust can reproduce these

| Mechanism | Evidence | What Rust must do on a native write |
|---|---|---|
| Settings change fan-out | `src/config/settings-service.ts:9` (`settings:changed`), `:60-66` (the subscriber updates `localCache` and calls `notifyHandlers`), `:183-188` and `:312-319` (write → `kv_store` `settings:<key>` → publish) | Write the `settings` row, set or delete the `kv_store` key `settings:<key>`, then NOTIFY the `settings:changed` channel with `{key,value,oldValue,updatedBy}`. In Node, every `onChange` handler then runs as if Node had written the row itself: `src/config/hot-reload.ts:8-36` (`refreshConfigKey`, channel and LiteLLM resets), `src/core/agent-manager.ts:1018` (execution-environment recheck), `src/core/capabilities/gates.ts:317`. |
| Channel naming | `src/db/storage/postgres-provider.ts:44-50` (`channelIdentifier`: unsafe characters become `_`; a name that changed is hashed, `settings_changed_<base36 hash>`), `:208-221` (a payload over 7000 bytes is spilled to `kv_store` as `pubsub:spill:*` and `{__spill:key}` is sent instead) | Port `channelIdentifier` and the spill rule exactly, with a unit test against the Node hash. |
| Capability change fan-out | `src/core/capabilities/gates.ts:274` (`capabilities:changed`), `:289` (publish), `:311` (subscriber → `refreshCapabilities`) | NOTIFY after any write to the capabilities table or to a capability-relevant setting. |
| Scheduler task queue | `src/core/scheduler.ts:8` (`tasks:events`), `:233`/`:255` (`kv_queue` push/pop); `postgres-provider.ts:143-152` (`INSERT`, and pop as an atomic `DELETE … RETURNING`) | Enqueueing through the same rows is safe. Pop is atomic, so a second consumer cannot run the same task twice. |
| Background jobs (`background_jobs`) | `src/db/repositories/background-job-repository.ts:72` (`claimNext` with a row lock) | Inserting rows is safe. Consumption: see 2.3. |
| Task wakeups | `src/core/tasks/wakeups.ts:32-44`, `src/core/tasks/wakeup-bridge.ts:193` (`pg_notify('octipus_task_wakeups')`), `:297` (LISTEN) | Node re-emits a relayed wakeup with `remote: true`, and `src/core/heartbeat.ts:1118-1119` ignores remote events. So Rust must itself file the notification rows and run `markRoleHeartbeatDue` (a DB write), as the originating process does, and then NOTIFY. |
| Sessions, rate limits, model registry cache | `src/security/auth/session.ts:96`, `:180-186` (`kv_store` `session:*`, per-user index); `src/security/rate-limiter.ts:23` (`kv_store`); `src/models/model-registry.ts:15`, `:48` (5 min `kv_store` cache, deleted on write) | Use the same `kv_store` keys and JSON encoding. Otherwise sessions, lockout and rate-limit buckets split between the two processes. |
| Audit shadow rows | `src/api/middleware/audit-shadow.ts:1-18`, mounted at `src/api/server.ts:475` | Node's middleware never sees a request that Rust serves natively. Rust must write the same `audit_log` `api_request` row for every native POST/PUT/PATCH/DELETE under `/api/`, with the same skip list. The conformance DB snapshot catches a missing row. |

### 2.2 Node in-process state: Rust cannot reach this before Phase 6

| State | Evidence | Consequence |
|---|---|---|
| Gateway event bus and hub | `src/core/gateway/event-bus.ts:91-120` (in-memory handlers and replay buffer), `src/core/gateway/hub.ts:60`. `hub.ts` has no pubsub, NOTIFY or relay code (`grep -n "pubsub\|notify\|remote" src/core/gateway/hub.ts` finds nothing). | No process outside Node can push a WebSocket event to clients connected to Node. Every write whose Node handler publishes (`publishEvent`, `publishToResource`) is MOVE-WITH-3j. Publishers: `src/core/tasks/live.ts:14-17` (`tasks.changed`), `src/core/tasks/team.ts:66`, `src/core/docs/index.ts:107` (`doc.proposals`), `src/core/rooms/events.ts`, `src/core/artifacts/events.ts`, `src/core/agent/work-plan-store.ts`, `src/plugins/packages/contributions/events.ts`, `src/security/user-lifecycle.ts:172`. |
| Notification push | `src/core/notification-service.ts:22` (`publishStored`, local only), `:78`, `:86-99` (durable channel delivery) | Rust can file the notification row, but the live push to open tabs needs the gateway: MOVE-WITH-3j. |
| Live space-note documents (Yjs) | `src/core/docs/hub.ts:1-40` ("every note writer goes through `applyExternal` while the note is open"), `:293-297` (in-memory `docs` map); `src/core/knowledge/notes.ts:510-523`, `:856`, `:880-892` | A body written to `notes` by Rust while the note is open in Node's hub is not merged into the live Y.Text, and the hub persists its own text over it. The result is data loss. Space-note writes are MOVE-WITH-4e (yrs) and 3j. |
| Running agents and pending approvals | `src/core/agent-manager.ts`, `src/core/agent/service.ts`, `src/security/user-lifecycle.ts:121-131` (deactivation closes sockets and stops the user's agents) | MOVE-WITH-3 (agent runtime) or MOVE-WITH-3j (sockets). |
| Filesystem skill snapshot | `src/skills/registry.ts:60-98` (`external` map; `reloadExternal`) | `POST /api/skills/reload-mounted` must reach Node: MOVE-WITH-3a. |
| Role registry | `src/core/agent/role-registry.ts:256` (`registerRuntimeRole`) | A role created by Rust would not be registered in Node: MOVE-WITH-3a. |
| Telephony provider | `src/voice/telephony/index.ts:103-115` (`cachedProvider`; reset re-probes the `voice` capability) | Vault writes to telephony secrets must reach Node: MOVE-WITH-4d for those names. |
| Group-channel, email, KB-readiness, artifact-settings, plugin, extension caches | `src/channels/group-channels.ts:71-82`, `src/core/email/mailbox.ts:276`, `src/core/rag/health.ts:38`, `:280`, `src/core/artifacts/settings.ts:180`, `src/plugins/loader.ts:283`, `src/plugins/packages/remote.ts:327`, `src/extensions/registry.ts:108` | Each flips with its owning group (4a, 4f-2, 3b, artifacts, P3, 3e). The KB-readiness cache is never invalidated even inside Node (`invalidateKBReadiness` has no caller), so Rust keeps its own. |
| Document queue drain | `src/core/documents/queue.ts:30-46` (rows in `background_jobs`, but the worker drains only after a local `kick`, or `resume` at boot with workers enabled: `src/index.ts:329`; progress events stay in-process) | A document enqueued by Rust waits until Node restarts with workers enabled. MOVE-WITH-4c. |
| Room queue, webhook delivery queue | `src/core/rooms/queue.ts:1-3` ("in memory, one process"), `src/hooks/webhook-delivery.ts:1-11` (bounded in-process queue) | MOVE-WITH-3j/4f-3 and MOVE-WITH-3d. |
| OAuth account-change listeners | `src/security/oauth.ts:235` (`onAccountsChanged`, in-memory listener set), `:240` (`accountsChanged`); publishers: `exchangeCode`→`storeTokens` (`:559`), `setDefaultAccount` (`:662`), `revokeToken` (`:711`), and a refused refresh inside `refreshToken` (`:465`, deletes the vault entry), reached through `tokenOf` from `getValidToken` and from `listAccounts` (`:598`: an entry stored without an account address has its token read, and so possibly refreshed, to ask the provider for the address). Only consumer: `src/core/calendar/calendars.ts:204`, which drops the user's cached calendar list (2 min TTL, `:191-192`) and bumps a per-user change counter so a list read during the change is not kept (`:217-220`). | A Rust-native OAuth callback, accounts read, set-default or disconnect leaves Node's warm calendar list in place for up to 2 minutes; with a changed default the old list's calendar ids are then read with the new default account's token. These four operations are MOVE-WITH-4f-2 (flip together with the calendar). Until then any Rust path that refreshes OAuth tokens must not delete a refused account itself (proxy or leave it to Node). Vault-API deletes of `oauth_token` entries publish nothing in Node either, so a native vault group keeps parity. |
| Notes context-hook index | `src/core/context-hooks/kinds.ts:406-411` (60 s TTL; "nothing clears it when a note is written") | Already eventually consistent within Node. Not a blocker. |
| Login-token sessions | `src/security/credential-token-session.ts:8`, key at `src/security/credential-connections.ts:149` (hash includes the secret) | A changed secret gives a new key, so nothing goes stale. Not a blocker. |

### 2.3 Queue and consumer ownership

The following Node consumers use database claims or leases:

- cron: `claimDueHook`, `src/core/cron-runner.ts:311`
- background jobs: `claimNext`, `background-job-repository.ts:72`
- the `kv_queue` pop: `postgres-provider.ts:151`
- monitor leases: `src/core/monitors/service.ts:46`
- role-turn leases: `src/core/heartbeat.ts:398-400` with `OCTIPUS_INSTANCE_ID`

These mechanisms coordinate ownership while a claim or lease remains valid;
they do not prove exactly-once execution after failures or lease expiry.
Rust must reproduce their claim and lease semantics. Process-local exclusion
is separate: manual folder scans and cron sweeps share only an in-memory Set
(`src/core/scan-folders/sweep.ts:210-220`), so they must retain a single owner.
No Phase 2 group consumes a queue, so Phase 2 needs no consumer switch.

From item 3d on, Rust owns consumers, and Node must stop consuming the same topics. Otherwise work lands at random in the reference implementation and parity is unprovable.

### 2.4 Can Node run with its scheduler and queue consumers disabled?

**Yes.** `OCTIPUS_BACKGROUND_WORKERS=off` disables the background consumers in `src/index.ts`. The helper at `:44-46` trims whitespace and ignores case; unset, empty and other values preserve the default worker startup. The following consumers are guarded:

- `startIndexBacklogCatchUp()` inside the guard at `:158`
- `recoverBackgroundJobs()`, `getDocumentQueue().resume()`, `startLearningQueue()` and `startLearningMaintenance()` at `:324-335`
- `clearStaleRoleTurnLeases()`, `startCronLoop()`, `startMonitors()`, `startCompanion()` and `startRoleHeartbeatWakeups()` at `:499-515`
- `getScheduler().start()` and `startDeferredPipelineWakeups()` at `:529-534`

HTTP, WebSocket, channels and the task wakeup relay remain active. The unconditional `Cron scheduler started` message at `src/index.ts:524` is misleading in off mode; actual cron startup logs `Starting cron loop` only when enabled.

With workers enabled, `recoverBackgroundJobs()` marks stale `running` jobs `interrupted` at boot. A reference Node process sharing Rust's database must therefore use off mode to avoid recovering Rust-owned work.

The upstream change is included in `33606e92`, merged locally as `68bab266` for item 45. Historical patch: `docs/plans/upstream/node-background-workers-switch.patch`. Decision D8 remains unchanged. Item 3d can use the merged switch; QA changes no Node reference source and takes no outward Git action.

## 3. Per-tag table (all 75 OpenAPI tags)

Columns:

- **Pub:** in-process publishes (WS = gateway event bus, NTF = notification push, AG = agent runtime).
- **Caches:** Node caches that still-proxied code reads.
- **Queues:** topics or queues touched.

Evidence is `file:line`. Paths are relative to `src/`, and route files are in `api/routes/`. "Scan" means an import-graph reachability scan from the route file (depth 2, method in §5): it shows which modules the route can reach, not necessarily what a write calls. Rows marked *re-verify* must be confirmed by reading the handlers when the group's own item runs; the verdict is then upgraded or downgraded there, never silently.

| Tag | Ops | Route file(s) | Pub | Caches | Queues | Verdict | Evidence |
|---|---:|---|---|---|---|---|---|
| `__artifacts__` | 4 | artifact-pages.ts | WS (viewer access) | artifact settings | scheduler (artifact cleanup) | MOVE-WITH-3j | artifact-pages.ts:37 → core/artifacts/viewer-access.ts:47; artifact-pages.ts:42; :41 → core/artifacts/scheduler.ts:13 |
| `a` | 4 | artifact-pages.ts | as `__artifacts__` | as `__artifacts__` | as `__artifacts__` | MOVE-WITH-3j | artifact-pages.ts:486-489 |
| `octipus-artifact-client.js` | 1 | artifact-pages.ts | none | none | none | NATIVE-SAFE (static script) | artifact-pages.ts:485 |
| `admin` | 41 | admin.ts, admin-approvals.ts, federation-admin.ts, orgs.ts (`/admin/orgs`) | WS, AG (deactivation closes sockets and stops agents), NTF (budgets) | group channels, user change marks | none | GET `/admin/audit`: NATIVE-SAFE. Writes: MOVE-WITH-3j; approvals: MOVE-WITH-3a | admin.ts:831; security/user-lifecycle.ts:121-131, :172; security/user-change-marks.ts:17-29; admin.ts:439; admin-approvals.ts:138-169 (`getAgentService().getPendingApprovals`) |
| `agents` | 14 | agents.ts | AG | none | none | MOVE-WITH-3k | agents.ts:130, :265, :376 (`getAgentManager()`) |
| `artifacts` | 21 | artifacts.ts | WS, NTF | artifact settings | scheduler (`kv_queue`, shared) | MOVE-WITH-3j | artifacts.ts:18 → core/artifacts/refresh.ts:15; :30 → core/artifacts/agent-refresh.ts:31, :88 |
| `auth` | 30 | auth.ts, api-tokens.ts, channel-bindings.ts, oauth.ts | OAuth account-change listeners (in-process, §2.2) from `GET /auth/oauth/:provider/callback`, `GET /auth/oauth/:provider/accounts` (refused refresh during legacy-account address discovery), `POST /auth/oauth/:provider/accounts/default`, `POST /auth/oauth/:provider/disconnect` | sessions and rate limits in `kv_store` (shared); calendar list cache invalidated by those four OAuth operations | none | Split. Sessions, login, API tokens, channel bindings, OAuth authorize and status: NATIVE-SAFE (2a: same `kv_store` keys; status reads only what is stored). OAuth callback, accounts read, set-default and disconnect: MOVE-WITH-4f-2 (they publish `accountsChanged`, which Node's calendar cache consumes; the accounts read through a refused token refresh) | security/auth/session.ts:96, :180-186; security/rate-limiter.ts:23; oauth.ts:65, :120, :148, :182; security/oauth.ts:235, :240, :465, :559, :598, :662, :711, :729; core/calendar/calendars.ts:204 |
| `backups` | 3 | backups.ts | NTF | none | none | MOVE-WITH-5b | backups.ts:6 → core/backup/service.ts:28 |
| `calendar` | 9 | calendar.ts | none | calendar list (2 min TTL, local invalidation) | none | MOVE-WITH-4f-2 (calendar/OAuth cache ownership; *re-verify* per operation) | calendar.ts:3; core/calendar/calendars.ts:167-174, :191-207, :212-224 |
| `capabilities` | 4 | capabilities.ts | none | capabilities (NOTIFY-synced) | none | NATIVE-SAFE (with `capabilities:changed` NOTIFY) | core/capabilities/gates.ts:274, :289, :311 |
| `cases` | 9 | cases.ts | none | none (reads settings) | none | NATIVE-SAFE | cases.ts:1 → core/modules/registry.ts:12 (read) |
| `contacts` | 5 | cases.ts | none | none | none | NATIVE-SAFE | cases.ts:323 (contactRoutes), :465 (scoped delete) |
| `channels` | 8 | teams-webhook.ts, whatsapp-webhook.ts, group-channels.ts | AG (inbound turn) | group channels | documents (attachments), rooms | MOVE-WITH-4a | teams-webhook.ts:11 → channels/index.ts:1105, :752, :384; group-channels.ts:52 |
| `chat` | 4 | chat.ts | WS, AG | none | task wakeups | MOVE-WITH-3k | chat.ts:135-136 (`getGatewayHub().publishEvent`), :228, :250 |
| `code-index` | 4 | code-index.ts | none | capability gate (read) | none | NATIVE-SAFE (scan; *re-verify* index runs) | code-index.ts:8 → api/capability-guard.ts:1 |
| `companion` | 19 | companion.ts | AG | none | companion dispatcher | MOVE-WITH-3d | companion.ts:4 → core/companion/service.ts:76; index.ts:509 |
| `context-hooks` | 7 | context-hooks.ts | none | notes index (60 s TTL) | none | NATIVE-SAFE | context-hooks.ts:1; core/context-hooks/kinds.ts:406-411 |
| `devices` | 6 | devices.ts | none | none | none | NATIVE-SAFE (also resolves the pairing-URL deviation) | devices.ts:6 (settings read); plan "Accepted and open deviations" |
| `digest` | 1 | digest.ts | AG (reads agent state) | none | none | MOVE-WITH-3a | digest.ts:3 → core/digest/away.ts:66 |
| `documents` | 6 | documents.ts | WS (queue events) | none | documents (`background_jobs`, local kick) | MOVE-WITH-4c | documents.ts:108, :202, :237; core/documents/queue.ts:30-46 |
| `email` | 41 | email*.ts (5 files) | none | email cache | none | MOVE-WITH-4f-2 | email.ts:32; core/email/mailbox.ts:276 |
| `eval` | 5 | eval.ts | AG (eval runs) | running evals (in-process) | none | MOVE-WITH-3a (*re-verify*) | eval.ts:166 (run), :256 (runningEvals), :263 (status) |
| `evaluations` | 10 | evaluations.ts | none | model registry (`kv_store`) | none | NATIVE-SAFE (delete the same `kv_store` keys) | evaluations.ts:12 → models/model-registry.ts:48 |
| `gateway` | 4 | gateway.ts | WS (hub state) | hub | none | MOVE-WITH-3j | gateway.ts:14, :23, :46 (`getGatewayHub()`) |
| `graph` | 2 | graph.ts | none (scoped repo reachable, task writes not called) | none | none | NATIVE-SAFE | graph.ts:2 → db/repositories/scoped.ts:38 (publish only in task writes :1527/:1536/:1700/:2011) |
| `health` | 11 | health.ts | none | reports Node process state | scheduler stats | MOVE-WITH-6b (reports Node internals); top-level `/health` is already native | health.ts:114-115 (`getScheduler().getStats()`); :6 → core/gateway.ts:9 |
| `heartbeat` | 2 | heartbeat.ts | NTF | heartbeat settings (NOTIFY-synced) | wakeups | MOVE-WITH-3d | heartbeat.ts:7 → core/heartbeat.ts:21, :1290 |
| `hooks` | 13 | hooks.ts | AG and WS for test or run actions | none | channel delivery, wakeups | MOVE-WITH-3d (hook CRUD alone would be NATIVE-SAFE: cron reads rows each tick) | hooks.ts:15 → hooks/actions.ts:8, :248; core/cron-runner.ts:311, :731 |
| `knowledge` | 9 | knowledge.ts | none | KB readiness (per process) | none | Reads: NATIVE-SAFE (search needs 2c embeddings). `/index`, `/cleanup`, `DELETE`: MOVE-WITH-4c | knowledge.ts:80-256 (reads), :285, :314, :380-459; core/rag/health.ts:38, :280 |
| `local-engine` | 3 | local-engine.ts | none | install access, capabilities | engine process | MOVE-WITH-4f-1 (owns a child process) | local-engine.ts:22; capabilities/local-engine/engine-process.ts:290 |
| `logs` | 3 | logs.ts | none | Node's log stream | none | MOVE-WITH-6b | logs.ts:66 (streams this process's logs) |
| `mail` | 17 | mail.ts, mail-client.ts | none | IMAP sessions (*re-verify*) | mail sync | MOVE-WITH-4f-2 (IMAP sessions; *re-verify*) | mail.ts:17, :149-155 (syncAccount); mail-client.ts:25 |
| `mcp` | 15 | mcp.ts | none | MCP bridge connections | none | MOVE-WITH-4b | mcp.ts:7 → mcp/bridge.ts:9; index.ts:298 |
| `media` | 3 | media.ts | NTF (budget) | session protection level | none | MOVE-WITH-3a | media.ts:122 → security/spend-budgets.ts:326; :107 → core/protection/routing.ts:15 |
| `memory` | 4 | memory.ts | none | none | none | NATIVE-SAFE (writes need 2c embeddings) | memory.ts:2 → db/repositories/scoped.ts (no task write) |
| `metrics` | 1 | metrics.ts | none | Node prom registry | none | MOVE-WITH-6b (top-level `/metrics` native already) | metrics.ts:2 (renderMetrics), :30-40 (probes and rendering) |
| `models` | 36 | models.ts, me-models.ts | none | model registry (`kv_store`), circuit breakers (in-process) | none | NATIVE-SAFE for CRUD (same `kv_store` deletes). Circuit-breaker and CLI-quota ops: MOVE-WITH-2c/3a (*re-verify*) | models/model-registry.ts:15, :48; models/circuit-breaker.ts:289; services/model-service.ts:408 |
| `modules` | 3 | modules.ts | none | modules setting (NOTIFY-synced) | none | NATIVE-SAFE (with `settings:changed` NOTIFY) | modules.ts:4 → core/modules/registry.ts:12 |
| `notes` | 22 | notes.ts | WS (`doc.proposals`), live Yjs doc | DocHub (space notes), notes index TTL | reindex (in-process timer) | Personal-note ops: NATIVE-SAFE once 2c embeddings exist. Space-note writes, merge, archive, proposals: MOVE-WITH-4e+3j | core/knowledge/notes.ts:4, :510-523, :856, :880-892, :406-414; core/docs/hub.ts:1-40, :293-297; core/docs/index.ts:107 |
| `notifications` | 3 | notifications.ts | none | none | none | NATIVE-SAFE (mark-read only; notification creation is separate) | notifications.ts:24, :57 (markRead), :73 (markAllRead) |
| `onboarding` | 4 | onboarding.ts | none | settings (NOTIFY-synced) | none | NATIVE-SAFE | onboarding.ts:3 → core/onboarding/state.ts:13 |
| `openai-compat` | 1 | openai-compat.ts | AG | none | none | MOVE-WITH-3k | openai-compat.ts:212 (`getAgentService().handleMessage`) |
| `orgs` | 1 | orgs.ts | none | none | none | NATIVE-SAFE (scan) | orgs.ts:268 |
| `permissions` | 2 | permission-requests.ts | AG (resolves an in-process waiter) | pending permission map | none | MOVE-WITH-3a | permission-requests.ts:11; core/gateway/event-bridge.ts:20-28 (`getPermissionManager`) |
| `persona` | 10 | persona.ts | none | preset registry (static YAML) | none | NATIVE-SAFE | persona.ts:4-7; core/personas/registry.ts:11; core/personas/resolver.ts:31 (DB read per call; consumers core/agent/service.ts:674-675) |
| `pipelines` | 22 | pipelines.ts | AG | none | none | MOVE-WITH-3k | pipelines.ts:258, :354 (`getAgentService()`); :484 `PATCH /:id/settings` writes `max_parallel_items` and a `lane` run event (upstream 8d5b391c) |
| `plugin-host` | 35 | plugin-host.ts | NTF, AG | session level | channel delivery | MOVE-WITH-P3 | plugin-host.ts:901-902, :568 → plugins/packages/host-agent.ts:200 |
| `plugin-packages` | 42 | plugin-packages.ts, plugin-setup.ts, plugin-protection.ts, plugin-ui.ts | AG | plugin registry cache | none | MOVE-WITH-P3 | plugin-packages.ts:252 (`clearRegistryCache()`), :441 |
| `plugins` | 5 | plugins.ts, plugin-protection.ts | none | loaded plugins | none | MOVE-WITH-P3 | plugins.ts:84 (`reloadPlugin`) |
| `protection` | 1 | protection.ts | none | none (scoped level writes) | none | NATIVE-SAFE (*re-verify* session-level cache core/protection/session-level.ts:76) | protection.ts:21; core/protection/levels.ts:49-55, :66 |
| `records` | 15 | records.ts | none | none | none | NATIVE-SAFE (scan) | records.ts:53 (types), :243 (records), :346 (scoped delete) |
| `recurring-tasks` | 6 | recurring-tasks.ts | none on CRUD | none | none (cron reads hook rows each tick) | NATIVE-SAFE | recurring-tasks.ts:19-138 (hook CRUD through `scopedRepos(principal).hooks`); core/cron-runner.ts:311, :731 |
| `roles` | 4 | roles.ts | none | role registry | none | MOVE-WITH-3a | roles.ts:168, :269, :446; core/agent/role-registry.ts:256 |
| `rooms` | 15 | rooms.ts | WS | none | room queue (in-memory) | MOVE-WITH-3j+4f-3 | rooms.ts:3 → core/gateway/room-handlers.ts:100, :115; core/rooms/queue.ts:1-3 |
| `runs` | 2 | runs.ts | none | none | none | NATIVE-SAFE | runs.ts:8 → scoped.ts (reads) |
| `saml` | 3 | saml.ts | none | sessions (`kv_store`) | none | NATIVE-SAFE (2a; whole group flips at once) | saml.ts:42 (session manager), :205 (ACS), :300 (session cookie) |
| `scan-folders` | 5 | scan-folders.ts | none | running folder scans (in-process Set) | document ingestion; cron sweep | CRUD: NATIVE-SAFE. Manual scan: MOVE-WITH-3d+4c (single scan owner) | scan-folders.ts:4, :135; core/scan-folders/sweep.ts:170 (ingestDocument), :210-220 (local exclusion), :225 (cron sweep) |
| `scim` | 6 | scim.ts | WS, AG (deprovisioning) | user change marks | none | MOVE-WITH-3j | scim.ts:31 → security/user-lifecycle.ts:121-131, :172 |
| `search` | 1 | search.ts | none | none | none | NATIVE-SAFE (needs 2c embeddings) | search.ts:5 → core/rag/embeddings.ts:9 |
| `sessions` | 31 | sessions.ts, inline-ui.ts | WS, AG | group channels | learning jobs (`background_jobs`) | MOVE-WITH-3k | sessions.ts:93, :113-136; inline-ui.ts:19 → core/artifacts/version-writer.ts:19 |
| `settings` | 21 | settings.ts | none in-process (fan-out via NOTIFY) | settings `localCache` (NOTIFY-synced), artifact settings (reset by the hot-reload handler) | none | NATIVE-SAFE (with §2.1 settings fan-out) | settings.ts:74, :91, :115, :153, :392-402, :512; config/settings-service.ts:9, :60-66, :183-188, :312-319; config/hot-reload.ts:36 |
| `skills` | 26 | skills.ts, skill-proposals.ts, skill-topic-assignments.ts | none | fs skill snapshot, remote index (TTL, per process) | none | NATIVE-SAFE except `POST /skills/reload-mounted` (MOVE-WITH-3a, stays proxied) | skills.ts:47-51; skills/registry.ts:60-98; skills/registries.ts:125 |
| `spaces` | 47 | spaces.ts, remote-spaces.ts | NTF, AG (funding), WS (federation) | group channels | none | MOVE-WITH-4f-3 | spaces.ts:206, :16 → core/spaces/funding.ts:194, :17 → core/spaces/purge.ts:163; remote-spaces.ts:44 → core/federation/visitor-ops.ts:612 |
| `spend-budgets` | 1 | spend-budgets.ts | NTF | budget pause (reaches running agents) | none | MOVE-WITH-3a | spend-budgets.ts:25 → security/spend-budgets.ts:326, :814 |
| `swarm` | 3 | swarm.ts | AG, WS | none | none | MOVE-WITH-3k | swarm.ts:167 (`getAgentManager()`) |
| `tasks` | 21 | tasks.ts, me-work.ts | WS (`tasks.changed`), NTF (wakeups) | none | task wakeups (NOTIFY, remote ignored) | Reads: NATIVE-SAFE. Writes: MOVE-WITH-3j | db/repositories/scoped.ts:1527, :1536, :1700, :2011; core/tasks/live.ts:14-17; core/tasks/team.ts:66; core/tasks/wakeups.ts:32-44; core/heartbeat.ts:1118-1119 |
| `tools` | 9 | tools.ts | AG (tool execution) | extension registry | none | MOVE-WITH-3e | tools.ts:86 (`getExtensionRegistry().reload()`) |
| `topics` | 4 | topics.ts | none | model registry (`kv_store`) | none | NATIVE-SAFE | topics.ts:3 → models/model-registry.ts:48 |
| `trajectories` | 2 | trajectories.ts | none | none | none | NATIVE-SAFE | trajectories.ts:3 → scoped.ts (reads) |
| `vault` | 8 | vault.ts | none | telephony provider (telephony secret names only) | none | NATIVE-SAFE except writes to the ten `TELEPHONY_SECRET_NAMES` (forward to Node until 4d) | vault.ts:11-23, :180, :199, :268, :346; voice/telephony/index.ts:103-115; security/credential-connections.ts:149 |
| `verification` | 1 | verification.ts | none | none | none | NATIVE-SAFE (scan) | verification.ts:4 → scoped.ts (reads) |
| `voice` | 19 | voice.ts | WS, AG | telephony provider | rooms | MOVE-WITH-4d | voice.ts:86, :121 → voice/telephony/assistant.ts:313 |
| `webhooks` | 2 | webhooks.ts, webhook-incoming.ts | AG | delivery-id dedupe | webhook queue (in-process) | MOVE-WITH-3d | webhooks.ts:11; hooks/webhook-delivery.ts:1-11 |
| `workspace` | 9 | workspace.ts | none | settings (NOTIFY-synced) | none | NATIVE-SAFE (with `settings:changed` NOTIFY; *re-verify* repo registry) | workspace.ts:140, :9 → core/repos/registry-service.ts:11 |
| `workspaces` | 6 | orgs.ts (`/me/workspaces`) | none | none | none | NATIVE-SAFE (scan) | orgs.ts:80 |

## 4. Phase 2 groups: verdicts and what the group item must do

| Group (plan item) | Verdict | Required in the group item |
|---|---|---|
| settings (2-g1) | NATIVE-SAFE | Port `channelIdentifier` and the spill rule. On every write, write the row, set or delete `kv_store` `settings:<key>`, then NOTIFY `{key,value,oldValue,updatedBy}`. Secret settings write the vault first (settings.ts:392-402). Cross-group case: write a hot-reloaded key natively, then read through a still-proxied consumer. |
| persona (2-g2) | NATIVE-SAFE | None beyond rows. Presets are static files. |
| notes (2-g3) | Split. Personal-note CRUD, reads and search: NATIVE-SAFE, after 2c provides embeddings for reindex. Space-note body writes, merge, archive and edit proposals: MOVE-WITH-4e+3j. | Flip personal and read operations only. Route space-scope writes to Node (proxy on scope) until 4e. Record this as a deviation of the 2-g3 scope. |
| tasks + recurring-tasks (2-g4) | Tasks reads and recurring-tasks CRUD: NATIVE-SAFE. Task writes: MOVE-WITH-3j (`tasks.changed` and notification push need the gateway). | Flip task reads and recurring-tasks only. Task writes move into 3j/3k. If Rust writes tasks before then, it must also file notifications, run `markRoleHeartbeatDue` and NOTIFY `octipus_task_wakeups` (§2.1). |
| skills (2-g5) | NATIVE-SAFE except `POST /skills/reload-mounted` | Keep `reload-mounted` proxied until 3a, which brings the Rust skill snapshot used by the Rust agent loop. |
| knowledge read (2-g6) | NATIVE-SAFE for reads | `/search` needs 2c embeddings. `/index`, `/cleanup` and `DELETE` stay proxied (4c). |
| audit (2-g7) | NATIVE-SAFE (`GET /api/admin/audit`, admin.ts:831) | Also owns the cross-cutting audit-shadow middleware for every native write (§2.1). It must exist before the first native write group, so the order is 2-g7 before 2-g1, or the middleware lands in 2a-3. |
| vault (2-g8) | NATIVE-SAFE except telephony secret writes | Forward create, update, rotate and delete of the ten names in vault.ts:11-16 to Node (proxy on predicate) until 4d. Login-token sessions need nothing (the key includes the secret). |

Auth (2a, not a §4 CRUD group): OAuth callback, accounts read, set-default and disconnect stay proxied until 4f-2 (§2.2 OAuth account-change listeners); the regression guard is `conformance/test/consistency-audit.test.ts`.

OAuth token refresh (3g-2c, `rust/crates/octipus-api/src/oauth.rs`): the Rust `OAuthManager` behind the `microsoft365` and `google-workspace` tool groups keeps an entry whose refresh the provider refuses and answers no token, where Node deactivates the entry and publishes `accountsChanged`. The calendar list cache therefore never sees a Rust-side removal. The deviation is applied explicitly, and checked to still hold in Node, by `deviation()` in `rust/crates/octipus-api/tests/oauth_parity.rs`; it ends when 4f-2 moves the calendar and the four OAuth operations native.

Cross-cutting, before any native write group: audit-shadow rows, the `kv_store` session, rate-limit and model-cache key compatibility (2a/2b), and the `channelIdentifier` port (2b).

## 5. Method and limits

- Tag-to-file mapping: Elysia `prefix:` values in `src/api/routes/*.ts`, plus tags set explicitly in route details (for example `rooms`, `workspaces`, `permissions`), checked against `contract/openapi.json`. All 75 tags are mapped.
- Sinks: the modules in §2.2 plus the publishers of `getGatewayHub().publishEvent` (found by grep across `src/`, tests excluded).
- Reachability: a breadth-first search over static and dynamic `import` edges from each route file, depth 2. A hit means the route can reach the sink module, not that a write calls it. That is why each Phase 2 verdict was confirmed by reading the handlers and the service code cited above.
- Ceiling: a depth-2 scan misses deeper chains, and rows marked *re-verify* rely on the scan. Each group item re-checks its row before flipping (step 2 of the per-group protocol) and records any change in its handoff.

## 6. Cross-group conformance scenario template

`conformance/src/cross-group.ts` (`crossGroupSuite`) writes through the group going native, polls a read through a still-proxied dependant until Node shows the write (polling runs with recording paused by `unrecorded()` in `src/recorder.ts`), then records exactly one final read. Recordings therefore stay deterministic however long the NOTIFY round trip takes. Against Node both sides are Node; with `CONFORMANCE_TARGET=rust` the write is Rust and the read is Node. Usage, in a group's scenario:

```ts
import { crossGroupSuite } from './cross-group.ts';

{ name: 'settings-x-artifacts', load: async () => [crossGroupSuite({
  name: 'settings write reaches the proxied artifacts host config',
  write: { method: 'PUT', path: '/settings/<key>', body: { value: '<v>' }, expectStatus: 200 },
  read: { method: 'GET', path: '/<proxied dependant>' },
  observed: (status, data) => status === 200 && /* data reflects <v> */ true,
})] }
```

Its tests, `conformance/test/cross-group.test.ts`, cover polling without recording, timeout and write-status errors, predicate failure, a regressed final read, nested recorder restoration, valid timing boundaries and invalid timing inputs before any write. Timing values must be finite, nonnegative and at most 2147483647 ms (Node's timer limit). The polling deadline does not cancel an in-flight `APIClient` request or its retries. Pauses cannot run concurrently with other scenarios (see `unrecorded()`); each group registers concrete cases in `src/scenarios.ts` and re-records the baseline additively.

QA also checks the table against `contract/openapi.json`: exactly 75 unique tags, per-tag operation counts, populated side-effect columns, a verdict and existing nonblank `file:line` evidence for every row. This verifies inventory and reference integrity; semantic confirmation remains required before each group flips (§5). QA corrected scan-only evidence gaps and found two ownership constraints: the calendar's per-process list/account-change caches, and the scan-folder sweep's per-process exclusion Set. Manual scans must move with their cron owner and document ingestion. Phase 2 verdicts are unchanged. Audit-shadow middleware is assigned to 2a-3 before native writes; plan items 4c and 4f-2 carry the additional ownership constraints.
