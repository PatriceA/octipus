# Configuration

This guide covers bootstrap variables and runtime settings for the Rust
backend. Use `octipus setup --non-interactive` to initialize a local install.
Runtime settings migrate to the database on first boot. See
[Configuration precedence](CONFIGURATION-PRECEDENCE.md).

## Ports

| Service | Default port | Setting |
| --- | --- | --- |
| Native API and built web UI | 3005 | `API_PORT` (or legacy `PORT`) |
| Vite development server | 3007 | `WEB_PORT` |
| Docker web UI and API | 3017 | `OCTIPUS_WEB_PORT` |
| Docker API alias | 3015 | `OCTIPUS_API_PORT` |

Both Docker ports map to container port 3005. Without a configured native
port, the [bootstrap loader](../rust/crates/octipus-core/src/config.rs) falls
back to 3000.

## Environment Variables

```env
# ─── Storage (choose embedded or external) ────────────────────
STORAGE_MODE=external                 # embedded starts the bundled PostgreSQL instance
# DATA_DIR=~/.octipus/data             # embedded database directory
DATABASE_URL=postgres://user:password@localhost:5432/octipus

# Security keys (minimum 32 characters each, use `octipus setup --non-interactive` to generate)
MASTER_KEY=your-master-key-at-least-32-characters
JWT_SECRET=your-jwt-secret-at-least-32-characters
SESSION_SECRET=your-session-secret-at-least-32-chars

# ─── Server ───────────────────────────────────────────────────
API_PORT=3005
API_HOST=127.0.0.1                     # default; 0.0.0.0 to listen on every interface (the Docker image does)
LOG_LEVEL=info
LOG_STDERR=0                           # 1 = write logs to stderr instead of stdout
GATEWAY_STDIO=0                        # 1 = also serve the gateway protocol over this process's stdin/stdout as JSON lines (same as `--stdio`); logs move to stderr
GATEWAY_MAX_CONNECTIONS_PER_USER=20    # signed-in /gateway connections per user; see "Gateway Config" below
GATEWAY_MAX_FRAME_BYTES=262144         # largest frame a gateway client may send, bytes
GATEWAY_REPLAY_MAX_SESSIONS=500        # sessions whose recent events are kept for replay
CORS_ORIGINS=http://localhost:3007   # your web origin; code default is http://localhost:3001
TRUSTED_PROXIES=                       # reverse proxies whose X-Forwarded-For is believed; see "Reverse proxy" below
REGISTRATION_MODE=open                 # who may register: open | invite_only (with a space invite link) | closed; the first account always may (docs/SPACES.md → Guests)
SELF_REGISTERED_INSTALL_MODELS=false   # may self-registered accounts use the install's models? (docs/SPACES.md → Who may use the install's models)

# ─── Models ───────────────────────────────────────────────────
LITELLM_URL=http://localhost:4000      # LiteLLM proxy (optional)
OLLAMA_URL=                            # Ollama URL (optional — set in Settings > Configuration or here)
# Default model is configured in the database via the Models page.
# Provider API keys (OpenAI, Anthropic, Gemini) are stored in the encrypted vault.

# ─── First-boot model bootstrap (consumed once, then ignored) ─
# On first boot, the model bootstrap reads these and seeds a single default
# model_config row, stores the API key in the vault, and stops
# touching .env. Editing these after first boot has no effect —
# use the Models page instead. See CONFIGURATION-PRECEDENCE.md.
BOOTSTRAP_PROVIDER=                    # ollama | litellm | openai | anthropic | gemini | deepseek | mistral | zai | moonshot | meta | openrouter | cli
BOOTSTRAP_MODEL=                       # e.g. llama3.2:3b, gpt-4o-mini, claude-haiku-4-5-20251001
BOOTSTRAP_API_KEY=                     # required for cloud providers
BOOTSTRAP_BASE_URL=                    # for litellm: the proxy URL

# ─── Channels (optional) ─────────────────────────────────────
TELEGRAM_BOT_TOKEN=                    # From @BotFather
SLACK_BOT_TOKEN=                       # xoxb-...
SLACK_APP_TOKEN=                       # xapp-...
SLACK_USER_TOKEN=                      # xoxp-... optional; only channel_search needs it
TEAMS_APP_ID=
TEAMS_APP_PASSWORD=
WHATSAPP_ACCESS_TOKEN=                 # Meta Cloud API token
WHATSAPP_PHONE_NUMBER_ID=             # From Meta dashboard
WHATSAPP_VERIFY_TOKEN=                 # Webhook verify token
WHATSAPP_APP_SECRET=                   # Meta App Secret

# ─── Agent Limits ────────────────────────────────────────────
AGENT_MAX_TOKEN_BUDGET=10000000         # Default daily/user, worker and session cap (0 = unlimited)
AGENT_DEFAULT_TIMEOUT=900000          # Per-agent timeout in ms (default: 15min)
AGENT_MAX_ITERATIONS=50               # Max iterations per agent loop

# ─── Sessions ────────────────────────────────────────────────
SESSION_RETENTION_DAYS=14             # Delete sessions idle this many days (0 = never); "keep"-marked sessions are exempt

# ─── Group channels ──────────────────────────────────────────
GROUP_CHANNELS_UNPROMPTED_ENABLED=false  # Let channels in listen/proactive mode post unprompted (docs/CHANNELS.md)

# ─── Shared spaces (docs/SPACES.md) ──────────────────────────
SPACES_CREATION=any_user              # Who may create a space: any_user | admins
SPACES_MAX_MEMBERS=50                 # Most members per space
SPACES_INVITE_MAX_TTL_HOURS=720       # Longest invite-link lifetime (hours); longer requests are clamped
SPACES_PURGE_AFTER_ARCHIVE_DAYS=7     # Days a space stays archived before its owner can delete it
SPACES_NOTE_MAX_BYTES=114688          # Largest space note (bytes); at most half of GATEWAY_MAX_FRAME_BYTES or startup fails
SPACES_DOC_MAX_UPDATES_PER_SECOND=30  # Live-note edits one tab may send per second
SPACES_DOC_PERSIST_DEBOUNCE_MS=2000   # Idle time before a live note is saved (also saved when the last editor leaves)
SPACES_DOC_REINDEX_MINUTES=10         # Most a live note's links/search index may lag its text
SPACES_DOC_BASE_TTL_MINUTES=30        # How long a read of a live note stays a valid merge base for a write
SPACES_FILE_LEASE_TTL_SECONDS=180     # "Someone is editing" lease on a space file, without renewal
SPACES_MEMORY_MAX_ITEMS=50            # Space-memory entries given to one turn of a space session
ROOMS_MAX_QUEUED_PER_MEMBER=3         # Requests one member may have waiting in a room
ROOMS_APPROVAL_TIMEOUT_MINUTES=30     # A room turn waiting this long on an approval gives up
ROOMS_TRANSCRIPT_WINDOW_CHARS=6000    # Room transcript after the summary before the room is compacted

# ─── Spaces across installs (federation) ─────────────────────
FEDERATION_MODE=off                   # off | visit | host | both (host needs PUBLIC_URL)
FEDERATION_LAN_CIDRS=                 # Ranges a peer link may use over plain ws:// (e.g. 192.168.1.0/24)
FEDERATION_HEARTBEAT_SECONDS=15       # Link ping interval; three missed pings close the link
FEDERATION_MAX_VISITORS_PER_INSTANCE=50     # Live memberships one other install may hold here
FEDERATION_MAX_REMOTE_TURNS_PER_INSTANCE=5  # Host agent turns one other install's members may have queued or running
FEDERATION_AGENT_POSTS_PER_HOUR=20    # Agent-labelled posts from other installs per room per hour
FEDERATION_REMOTE_POSTS_PER_HOUR=120  # All posts from one other install per room per hour

WORKSPACE_PATH=./workspace
# Web search works with these unset. See docs/INTERNET.md.
SEARXNG_URL=                         # Optional JSON search service
SEARXNG_ENGINES=                     # Comma-separated full engine names
OCTIPUS_BRAVE_SEARCH_KEY=            # Optional Brave Search API key
OCTIPUS_SEARCH_FALLBACK=on           # off restricts queries to the primary
OCTIPUS_CHROMIUM_PATH=               # Optional absolute browser path

# ─── Integrations (optional) ─────────────────────────────────
N8N_URL=http://localhost:5678
N8N_API_KEY=
MCP_SERVERS_CONFIG=./mcp-servers.json     # Path to MCP client server config (see MCP-INTEGRATION.md)

# ─── Several server processes on one PostgreSQL (optional) ───
# Task wakeups reach every process over LISTEN/NOTIFY, and a role heartbeat
# runs one turn per hook across all processes (a lease on the hook row that
# lapses after the agent timeout + 10 min if its process died). These only
# decide which leases a process may clear at startup:
# OCTIPUS_INSTANCE_ID=node-a           # Unique per process AND stable across its restarts (e.g. a StatefulSet
#                                      # pod name, never a random or shared value). When set, a restarted process
#                                      # clears the leases its previous boots left. Unset: nothing is cleared at
#                                      # startup and a crashed process's leases lapse by TTL. Two processes must
#                                      # never share one id: each would clear the other's live leases.
# OCTIPUS_SINGLE_PROCESS=0             # 1 = exactly one server process uses this database: clear every lease at
#                                      # startup. Never set it when several processes share the database.
#                                      # (Embedded storage is local to one backend.)

# ─── Migrations ──────────────────────────────────────────────
SKIP_MIGRATIONS=false                  # Use true only if migrations are applied separately before deployment

# ─── Voice (optional) ────────────────────────────────────────
# Speech engines are chosen under Settings → Voice (docs/VOICE.md), not here.
# WHISPER_MODEL_PATH / PIPER_MODEL_PATH are read once, by the migration of an
# older install's voice settings.
KOKORO_MODEL_DIR=                      # Where Kokoro's model files live (default ~/.local/share/kokoro)
OCTIPUS_VOICES_DIR=                    # Voice profiles' reference clips (default ~/.octipus/voices)

# ─── Observability / Opt-outs ────────────────────────────────
TRAJECTORY_LOGGING=true                # Record one JSONL line per handleMessage run (default on)
SKILL_AUTO_EXTENSION=true              # Pattern-detect recurring topic/tool sequences into skill_proposals (default on)
SPINNER_STYLE=classic                  # TUI spinner style: classic | kawaii
```

## Agent Experiments

For measuring changes to the root agent. All are off by default, are read once
when the backend starts, and apply to root turns only, not to child agents.
Unset the variable and restart to go back.

| Variable | Effect |
|---|---|
| `OCTIPUS_EXPERIMENTS` | Comma list. `route-guidance`: tell hosted models how to reach file tools, and that skill tools only serve registered skills. `direct-tools`: offer the six file tools directly, with the same permission checks. `recovery`: check calls before they run, refuse an identical repeat after a permanent failure, retry a safe read once after a transient one, and report what a failed script completed. `slim-prompt`: load notes, scheduling, browser and delegation guidance only when the message needs it. An unknown name is logged as an error and turns all of them off. |
| `OCTIPUS_OPENROUTER_ONLY` | An OpenRouter provider slug such as `cloudflare`. Chat requests go to it alone, with fallback off, whatever `provider` a model's own settings name. Every chat request of the process that uses OpenRouter is affected, including child agents and background work. |

Each run records which of these were active, see [Observability](OBSERVABILITY.md).

## Full Traces

[Full traces](OBSERVABILITY.md#full-traces) keep whole agent conversations for
the training export. Settings, under **Settings → Configuration → Logging**:

| Key | Default | Purpose |
|---|---|---|
| `trajectories.fullTrace` | `false` | Allow full traces. A workspace is traced only when its owner turned them on as well. Set `security.shellSandbox` to `required` too: without a sandbox, shell commands can read every trace. |
| `trajectories.traceRetentionDays` | 30 | Delete traces older than this many days (at least 1). |
| `trajectories.traceMaxMbPerWorkspace` | 512 | Disk space for the traces of one workspace, in MB (at least 1). At the limit tracing pauses. |

## Topic → Model Routing (Authoritative)

Specialist model resolution uses topic bindings through `ModelRegistry.getModelForTopic(role)`, with expert preferences and executor/backup bindings where configured. The general root can use the configured default model. See [Model routing](MODEL-ROUTING.md) for planner/executor selection.

Resolution order inside the swarm spawner (`SwarmSpawner.resolveChildModelAndExpert`):

1. Expert `modelPreference` — if the matched expert has an explicit preference.
2. `ModelRegistry.getModelForTopic(childRole)` — otherwise the model bound to the child's topic.
3. Throw — if neither resolves, with a message pointing at the Models page. No silent fallback.

- Agent and Subagent children resolve their own topic bindings, not the parent's model. The root alone can fall back to the configured default.
- The embedding and vision paths resolve the `embedding` / `vision` topic bindings the same way, or throw.

Bind models to topics via the web UI (**Settings → Models → Edit → Topics**) or the API (`PATCH /api/models/:name`).

## Swarm Config

| Key | Default | Purpose |
|---|---|---|
| `swarm.perUserSpawnsPerMinute` | 30 | Per-user rate limit on `spawn_child` invocations. |
| `swarm.orphanReaperIntervalMs` | 600000 | Interval for the orphan reaper sweep that flips long-running `swarm_nodes` to `cancelled` after process restart. |

Swarm level budgets are configurable under `swarm.levelDefaults.root`, `.agent`, and `.subagent` (`tokens`, `wallMs`, `fanOut`, `maxPendingDetached`). See [swarm defaults](../rust/crates/octipus-core/src/swarm.rs). These are execution bounds, not exact billing limits. `swarm.contractRetries` defaults to `1` (range 0–5) for retryable failed scorer gates.

In **Settings → Configuration → Swarm**, `root.tokens` is the root turn's initial shared pool (`swarm.levelDefaults.root.tokens`, default 2,000,000). It is separate from **Agent → maxTokenBudget** (`agent.maxTokenBudget`), which bounds the worker and is also the default session budget. Raising the general agent budget does not raise the root swarm pool. New root turns snapshot their configured tokens, wall-clock and fan-out limits; their stored token cap is what the swarm tree displays. Existing tree rows retain their recorded caps. The spawn budget calculation can adopt a higher live parent pool for subsequent delegation without rewriting historical tree rows.


`swarm.worktreeIsolation` (default `false`, env `SWARM_WORKTREE_ISOLATION`) gives each coding-role child running on a CLI adapter (Claude Code, Codex, or any other CLI model) its own git worktree under `~/.octipus/worktrees/<id>` on a branch `octipus/<id>`. It applies only to dev-mode sessions whose project directory is itself a git repository root (never the per-user sandbox), and only when that project has no uncommitted tracked changes at spawn time: a worktree starts at `HEAD` and would not see them, and its merge would be skipped anyway, so such a child runs on the shared tree. Retries of the same child reuse its worktree. On completion the framework commits any uncommitted work on that branch and reports `{branch, headSha, diffStat, filesChanged, merge}` on the child's receipt. It merges the branch into the project's current branch (`git merge --no-ff`) only when the child finished `ok` from an attempt that ran in the worktree (not a native backup-model attempt, `skipped_other_attempt`), and the project is on a branch, has no uncommitted tracked changes or merge in progress (`skipped_dirty`), and still contains the commit the worktree started from (`skipped_moved`). A conflict is aborted and the branch kept. Unmerged branches are never deleted, and a worktree whose `HEAD` is on no branch (a detached commit) is removed only after that commit is kept by fast-forwarding `octipus/<id>` or by a `octipus/<id>-detached` ref. Every server-side git call runs with repository hooks and fsmonitor disabled. Agents spawned by a worktree child (and their own children) inherit its worktree instead of creating another: a CLI descendant runs there, a native descendant's file and shell tools resolve against it (its `projectPath`), and their evidence gates measure it; their work is captured by the worktree child's own commit and merge. A fresh worktree has no dependencies installed, so when the repo root has `node_modules`, the worktree's `node_modules` is a single symlink to it, and `/node_modules` is added once, with a comment, to the repository's `.git/info/exclude` (git keeps that file in the shared git directory, so the line also applies to the main tree, where it only affects an untracked root `node_modules`). That `node_modules` is shared, not isolated: an install or delete inside a worktree changes the project's real dependencies. `swarm.worktreeLinkNodeModules` (default `true`, env `SWARM_WORKTREE_LINK_NODE_MODULES`) turns the symlink off, leaving worktrees without `node_modules`. While the flag is on, the orphan reaper removes an abandoned worktree only when it is clean and its `HEAD` and branch are merged into the project, and reports the rest; a worktree whose owning process is still alive (`<id>.pid`) is left alone. If a worktree cannot be created, the child runs on the shared tree as before.

The swarm token cap and `agent.maxTokenBudget` are spend limits. The runner tracks billable usage separately from total session tokens, which can include cache reads. See [the runner](../rust/crates/octipus-agent/src/runner.rs) and [usage accounting](../rust/crates/octipus-models/src/cost.rs).

## Pipeline Config

| Key | Default | Purpose |
|---|---|---|
| `agent.pipelineTokenBudget` | 2_000_000 | Token pool for one pipeline RUN, summed over every node visit and checked at each node boundary. `0` disables it. Per-node caps (a template step's `maxTokens`) bound a single visit; this bounds the run, which is the only bound a `foreach` loop respects — plan items can be appended while it runs, so the number of visits is not known when the run starts. Env: `PIPELINE_TOKEN_BUDGET`. |
| `agent.evidenceHooks` | `[]` | Project evidence hooks: `[{"name":"test","command":"npm test","root":"/abs/project","timeoutMs":120000}]`. A hook applies to every pipeline run whose working folder (the folder its stages run commands in) is `root` or contains it, whatever the run changed, and runs in `root`. In a broad working folder (a session outside dev mode works in the whole workspace) the hooks of every project under it run and any of them can block the run, so run project work in a session scoped to that project; a `root` above that folder, or one that resolves elsewhere than when the run started, pauses the run instead. The pipeline runs the hooks before its auditor stage accepts the work, and again before it reports `completed` whenever the work changed or the auditor was skipped. A failing hook sends the work back to the implementing stage, at most 2 times per plan item; still failing, the run fails. Commands are argv only and run like a `verifyCommand`: shell tool policy, the session user's `shell.execute` permission, the shell sandbox, `timeoutMs` 1,000–600,000 (default 120,000), and all hooks' timeouts together at most 1,800,000 (30 minutes). A hook that did not run pauses the run. Not supported yet on remote (SSH) execution environments, where a hook pauses the run with that reason. Results are `pre_verify` rows in `verification_evidence`. See [AGENT-ARCHITECTURE.md](AGENT-ARCHITECTURE.md#qa-retry-loop). No env form. |
| `agent.heavyCommandLimit` | 2 | Builds and test runs (`cargo`, `npm test`, `make`, `docker build`, …) that all agents of the install may have running at once. Further ones wait up to 8 minutes; then the agent is told to try later. `0` = no limit. What counts, and which CLI agents are covered: [CLI-AGENTS.md](CLI-AGENTS.md#builds-and-test-runs). |
| `agent.heavyCommandMinFreeDiskMb` | 2048 | Free disk space in MB below which no build or test run starts; the agent is told why. `0` turns the check off. |
| `agent.heavyCommandMinFreeMemoryMb` | 512 | The same for available memory. Linux only. |
| `multiuser.unattendedDenyActions` | `[]` | Legacy additional deny list for unattended calls; entries name a container (`shell`) or action (`shell__run`). ASK is blocked for unattended calls even when this list is empty. Attended children inherit their session approval surface. Use reviewed, scoped, expiring grants for permitted automation. Env: `UNATTENDED_DENY_ACTIONS` (comma-separated). |

## Compaction Config

| Key | Default | Purpose |
|---|---|---|
| `compaction.minSavingsRatio` | 0.10 | Minimum compression ratio that clears the session stall flag. A compaction pass that saves less than this keeps the stall flag set. |
| `compaction.growthMultiplier` | 2.0 | Trigger compaction when current context grows by this multiple relative to the last compaction baseline. |
| `compaction.hardCeiling` | 1_000_000 | Hard ceiling in tokens — compaction always runs above this threshold regardless of other gates. |

## Learning Config

Session learning checks, skill proposals and lesson notes ([SESSION-LEARNING.md](SESSION-LEARNING.md)). An admin sets them under **Settings → Configuration → Agent & Root agent → Learning**, or with `PUT /api/settings/learning.<name>` (body `{"value": …}`). They apply to the whole install and take effect without a restart; a value outside the bounds below is refused. There is no environment variable for them. The thresholds are defaults chosen when the feature was written, not calibrated against real proposals or lesson notes.

| Key | Default | Purpose |
|---|---|---|
| `learning.reviewEveryToolCalls` | 40 | Tool results a session accumulates, across turns, before the next successful turn queues an automatic check. Min 1. Was 10. |
| `learning.minReviewIntervalMinutes` | 30 | No tool-count check sooner than this after the session's previous check was created. Plan-completion and manual checks are not held back. 0 turns it off. |
| `learning.localIdleMs` | 60000 | With the background model on a local provider, a queued check starts only after that provider has been idle this long, in milliseconds. Min 0. |
| `learning.recurrenceSessions` | 2 | Sessions a learned skill proposal must be seen in before it is shown; until then it waits as a candidate. A user correction, `distill_skill` and patches are shown at once. 1 turns the gate off. |
| `learning.maxSkillProposalsPerDay` | 2 | Learned skill proposals that become pending per user per rolling 24 hours; the rest wait as candidates. 0: none appear on their own. |
| `learning.maxPendingSkillProposals` | 10 | At this many pending non-patch proposals of a user, learned ones wait as candidates. |
| `learning.duplicateSimilarity` | 0.85 | Cosine similarity (0–1) of name and description at or above which two proposals, or a proposal and a live skill, are the same skill. For lesson notes, compared chunk by chunk: two lessons are the same lesson when every chunk of the shorter has a chunk of the other at or above it. |
| `learning.relatedSimilarity` | 0.70 | From here (0–1) up to `duplicateSimilarity`, the merge model decides whether two proposals (or two lesson notes) are one; without a usable model they stay separate. Also the lowest similarity at which a card says "similar to skill X". |
| `learning.candidateTtlDays` | 30 | A candidate not seen again for this many days, and never seen in `recurrenceSessions` sessions or backed by a correction, is deleted by consolidation. One that qualified and only waits for room under a cap is kept. Min 1. |
| `learning.lessonTtlDays` | 90 | A lesson note that is not pinned and was neither updated (edited, pinned or unpinned, merged into, seen again by a review) nor shown to an agent (a search or recall returned one of its chunks) for this many days is archived by the daily consolidation. A later review that sees the lesson again revives it. Min 0; 0 never archives one. |
| `learning.maxLessonsPerReview` | 2 | Lesson notes one learning review may write or merge into. 0 to 2; 0 writes none (the review is told to return none), 1 tells the review to return at most one. |
| `learning.distillNudge` | true | After a complex, successful turn, offer in the web chat to distil it into a skill proposal ([the offer](SESSION-LEARNING.md#offer-to-distil-a-finished-task)). Nothing is distilled until the user accepts; each user can also turn it off under Settings → Profile. |
| `learning.distillNudgeMinToolCalls` | 8 | Tool calls, child agents' included, a turn needs to be offered, unless it delegated (to a child agent or a pipeline). Min 1. |
| `learning.distillNudgeMinDistinctTools` | 3 | Different tools a turn needs to be offered, whether or not it delegated. Min 1. |
| `learning.distillNudgeCooldownHours` | 24 | At most one offer per user in this many hours. Only an offer that is made starts it. 0: no cool-down. |

## Gateway Config

| Key | Default | Purpose |
|---|---|---|
| `gateway.maxConnectionsPerUser` | 20 | Signed-in `/gateway` connections one user may hold (each browser tab holds one, each TUI one). The one over the cap is refused; the web shows "Too many open tabs". Env: `GATEWAY_MAX_CONNECTIONS_PER_USER`. |
| `gateway.maxFrameBytes` | 262144 | Largest frame a gateway client may send, in bytes — the socket's `maxPayload`, read at server start. A bigger frame closes the connection (1009). Raise it for large TUI image attachments. Env: `GATEWAY_MAX_FRAME_BYTES`. |
| `gateway.replayMaxSessions` | 500 | Sessions whose recent events stay in memory so a reconnecting tab can `replay` what it missed; the least recently active is dropped first. Env: `GATEWAY_REPLAY_MAX_SESSIONS`. |

## Spaces, Rooms and Registration Config

Shared spaces are always on; these keys bound them. What each one governs is
described in [SPACES.md → Settings](SPACES.md#settings).

| Key | Default | Purpose |
|---|---|---|
| `security.registration` | `open` | Who may create an account: `open`, `invite_only` (only with a valid space invite, redeemed with the account) or `closed`. The install's first account may always register; SAML, SCIM and admin-created accounts are not affected. Env: `REGISTRATION_MODE`. |
| `security.selfRegisteredInstallModels` | `false` | Whether accounts created on the sign-in page (open registration or a space invite link) may run on the install's models and keys. Off: they use only their own models (Settings → My models) and what a space sponsors, until an admin allows it under Users. Admins, SAML, SCIM and admin-created accounts may always. Env: `SELF_REGISTERED_INSTALL_MODELS`. |
| `spaces.creation` | `any_user` | Who may create a space: `any_user` or `admins`. Env: `SPACES_CREATION`. |
| `spaces.maxMembers` | 50 | Most members per space. Env: `SPACES_MAX_MEMBERS`. |
| `spaces.inviteMaxTtlHours` | 720 | Longest invite lifetime, hours; longer requests are clamped. Env: `SPACES_INVITE_MAX_TTL_HOURS`. |
| `spaces.purgeAfterArchiveDays` | 7 | Days a space stays archived before its owner can delete it. Env: `SPACES_PURGE_AFTER_ARCHIVE_DAYS`. |
| `spaces.noteMaxBytes` | 114688 | Largest space note (112 KiB). Startup fails above half of `gateway.maxFrameBytes`. Env: `SPACES_NOTE_MAX_BYTES`. |
| `spaces.docMaxUpdatesPerSecond` | 30 | Live-note edits one tab may send per second. Env: `SPACES_DOC_MAX_UPDATES_PER_SECOND`. |
| `spaces.docPersistDebounceMs` | 2000 | Quiet time before a live note is saved (it is also saved when the last editor leaves). Env: `SPACES_DOC_PERSIST_DEBOUNCE_MS`. |
| `spaces.docReindexMinutes` | 10 | Most a live note's links and search index may lag its text; billed as install work to the last editor. Env: `SPACES_DOC_REINDEX_MINUTES`. |
| `spaces.docBaseTtlMinutes` | 30 | How long a read of a live note stays a valid merge base for a write. Env: `SPACES_DOC_BASE_TTL_MINUTES`. |
| `spaces.fileLeaseTtlSeconds` | 180 | Lifetime of a lease on a space file without renewal. Env: `SPACES_FILE_LEASE_TTL_SECONDS`. |
| `spaces.memoryMaxItems` | 50 | Space-memory entries given to one turn, newest first. Env: `SPACES_MEMORY_MAX_ITEMS`. |
| `rooms.maxQueuedPerMember` | 3 | Requests one member may have waiting in a room. Env: `ROOMS_MAX_QUEUED_PER_MEMBER`. |
| `rooms.approvalTimeoutMinutes` | 30 | A room turn waiting this long on its requester's approval gives up. Env: `ROOMS_APPROVAL_TIMEOUT_MINUTES`. |
| `rooms.transcriptWindowChars` | 6000 | Room transcript kept verbatim after the summary before the room is compacted. Env: `ROOMS_TRANSCRIPT_WINDOW_CHARS`. |

## Backup Config

| Key | Default | Purpose |
|---|---|---|
| `backup.enabled` | `true` | Run the daily backup of the database and the workspace files. Env: `BACKUP_ENABLED`. |
| `backup.path` | `~/.octipus/backups` | Where backups are written. Env: `BACKUP_PATH`. |
| `backup.hour` | `2` | Hour of the day (server time) the backup runs. Env: `BACKUP_HOUR`. |
| `backup.keep` | `7` | Good backups kept. Env: `BACKUP_KEEP`. |
| `backup.includeFiles` | `true` | Include the workspace files. Env: `BACKUP_INCLUDE_FILES`. |

See [BACKUP.md](BACKUP.md).

## Modules Config

| Key | Default | Purpose |
|---|---|---|
| `modules.enabled` | `[]` | The modules that are on, set in Settings → Modules or by the onboarding. Empty: the core only. Installs from before modules start with every module on. Env: `MODULES_ENABLED` (comma-separated), read only while nothing is stored: an upgraded install, or one where a module was switched, keeps the stored list, and the upgrade that declares a new module stores a list too. Use Settings → Modules rather than the env var. Changed through `/api/modules` only, not the generic settings routes. |
| `protection.remoteAtLevel3` | `false` | Let conversations holding level 3 content (personal data) use external API models after a local model anonymized it ([PROTECTION-LEVELS.md](PROTECTION-LEVELS.md)). CLI agents never get it. Off: level 3 stays on local models, like level 4. Env: `PROTECTION_REMOTE_AT_LEVEL3`. |
| `protection.localModel` | empty | The local model that answers for protected content and anonymizes it, by its name on the Models page. Empty: the default model when it is local, else the first local one. Set in Settings → Modules. Env: `PROTECTION_LOCAL_MODEL`. |
| `plugins.calendarProtectionLevel` | `3` | The protection level (1-4) plugin packages see the connected calendars' events at (host scopes `calendar:read` and `calendar:write`): events carry no level of their own. A plugin reads them only if it may see this level, and writes to them only from a call that holds nothing above it ([PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md#mail-and-calendar)). Settings → System → Advanced configuration → Security. |

See [MODULES.md](MODULES.md).

## Federation Config

Spaces across installs (design: [plans/federation-spec.md](plans/federation-spec.md)).
Off by default. Each install has an Ed25519 identity, created on first use and
kept in the vault as the reserved system secret `federation.identity`, which
the vault API does not list, change or delete: peers pin it. When this install
hosts, other installs dial `/federation` on it; the endpoint is always
registered and refuses every peer (close code 4403) unless `federation.mode`
is `host` or `both`, so a mode change applies without a restart.

| Key | Default | Purpose |
|---|---|---|
| `federation.mode` | `off` | `off`, `visit` (members here join spaces on other installs), `host` (members of other installs join spaces here) or `both`. Hosting needs `PUBLIC_URL`; without it startup logs an error and invites carry no federation part. A change applies at once: turning hosting off closes every inbound link, turning visiting off every outbound one. Env: `FEDERATION_MODE`. |
| `federation.lanCidrs` | `[]` | Addresses or CIDR ranges a peer link may use over plain `ws://`, dialled or accepted. Everything else needs `wss://` to a public address (or, inbound, a trusted proxy that terminated TLS). Loopback, link-local and private addresses are never dialled unless listed here. Env: `FEDERATION_LAN_CIDRS` (comma-separated). |
| `federation.heartbeatSeconds` | 15 | Ping interval on a peer link; three missed pings close it. Env: `FEDERATION_HEARTBEAT_SECONDS`. |
| `federation.maxVisitorsPerInstance` | 50 | Live space memberships the members of one other install may hold here. Env: `FEDERATION_MAX_VISITORS_PER_INSTANCE`. |
| `federation.maxRemoteTurnsPerInstance` | 5 | Host agent turns, queued or running, that one other install's members may have started here. Env: `FEDERATION_MAX_REMOTE_TURNS_PER_INSTANCE`. |
| `federation.agentPostsPerHour` | 20 | Posts labelled as a visitor's agent that one room accepts per hour. Env: `FEDERATION_AGENT_POSTS_PER_HOUR`. |
| `federation.remotePostsPerHour` | 120 | All posts, agent-labelled or not, that one room accepts per hour from the visitors of one install (the label is the visitor's word; this bound is not). Env: `FEDERATION_REMOTE_POSTS_PER_HOUR`. |

## Reverse proxy

Octipus takes a client's address from the TCP connection. The
`X-Forwarded-For` and `X-Real-IP` headers are ignored — anyone can send them —
unless the connection comes from a proxy listed in `security.trustedProxies`
(env `TRUSTED_PROXIES`, comma-separated; addresses or CIDR ranges, IPv4 or
IPv6). The address is used for the per-address REST rate limits, the login
and passkey lockouts, the gateway's cap on unauthenticated connections, and
the audit log. It never grants anything: there is no "local" trust, so a
request from loopback is treated like any other.

One address may make 600 API requests a minute; opening a chat takes about 30.
Set `API_RATE_LIMIT_PER_MINUTE` in the environment and restart to change that, for
example for a team that shares one address. `0` turns this limit off.

Behind nginx, Caddy or a load balancer, list the proxy, or every client
shares the proxy's address for those limits:

```env
# nginx / Caddy on the same host
TRUSTED_PROXIES=127.0.0.1,::1
# a load balancer subnet
TRUSTED_PROXIES=10.0.0.0/8
```

The proxy must set (not append to a client-supplied) `X-Forwarded-For`, or
append the peer address as nginx's `$proxy_add_x_forwarded_for` does: the
header is read right to left, skipping trusted proxies, and the first other
hop is the client. An entry that is not an address or CIDR range is rejected
when the configuration loads.

The Rust backend serves the bundled web UI and API on the same port. With a
reverse proxy in front, list the proxy in `TRUSTED_PROXIES` and have it set
or append the forwarding header as described above.

## Docker services

The checked-in [Compose stack](../docker-compose.yml) runs the Rust backend
and external PostgreSQL with pgvector. See [Docker deployment](DOCKER.md)
for the service names and published ports.

## Artifacts hosting

Live artifacts (`docs/ARTIFACTS.md`) ship hosted HTML pages. Two modes:

### Recommended: subdomain isolation

1. Add a DNS record (A or CNAME) for `artifacts.<your-host>` pointing to
   the same origin as your main app. Cloudflare users: orange-cloud is
   fine; Universal SSL covers it. If you already have `*.<host>` wildcard
   DNS, no new record is needed.
2. Set `ARTIFACTS_HOST=artifacts.<your-host>` in your env, and set
   `PUBLIC_URL` to the address the app itself is used at. The artifact host
   serves no app page or API, so it must never be the app's own address:
   - `ARTIFACTS_HOST` is honoured only while `PUBLIC_URL` (or
     `oauth.publicUrl`) is set to a different host. Without it, or equal to
     it, `ARTIFACTS_HOST` is ignored with an error in the log and artifacts
     are served on the no-DNS fallback below, so a wrong value can never lock
     you out of the app.
   - Settings refuses to save as `artifacts.host` the host you are using the
     app at, or the `PUBLIC_URL` host.
3. Reverse-proxy any `Host: artifacts.<your-host>` traffic to the same
   octipus backend (or to the bundled web server, which forwards `/a/` with
   the `Host` header intact). The proxy must pass the original `Host` header
   through (nginx: `proxy_set_header Host $host;`): the backend compares it,
   exactly and case-insensitively, with `ARTIFACTS_HOST`. `X-Forwarded-Host`
   is not read.

On the artifact host the backend serves the hosted pages (`/a/<slug>`,
`/embed`, `/export/<id>`, `/data/<source>`) and the browser SDK, `GET` and
`HEAD` only. Everything else answers 404 there: `/api/*`, `/v1/*`, sign-in,
CORS preflights and the `/__artifacts__` fallback mount. A session cookie or
token sent to the artifact host is ignored (only public artifacts and
share links open there), no response from it sets a cookie, and of the
WebSocket endpoints only the gateway (`/gateway`) upgrades there, admitting
artifact viewer tokens only; `/voice`, `/ws/browser-bridge` and
`/federation` are refused. In this mode the
root `/a/<slug>` pages are not served on the app's host; the web app's own
frame keeps using `/__artifacts__/a/<slug>/embed` on the app host, sandboxed
as below.

This puts hosted user-influenced HTML on a different origin so it cannot
read app cookies, ride `localStorage`, or hit `/api/*` directly with
session credentials.

### No-DNS fallback

Leave `ARTIFACTS_HOST` unset. Artifacts are served at
`/__artifacts__/a/:slug` on the main host. The iframe uses
`sandbox="allow-scripts"` (no `allow-same-origin`), and the embed response
itself carries `Content-Security-Policy: …; sandbox allow-scripts`, so an
embed URL opened directly as a page also runs with an opaque origin: it
cannot read the app's cookies or storage, and the browser does not attach the
`SameSite=Strict` session cookie to its requests. A browser bug that escapes
the sandbox becomes a same-origin XSS against the app, which the subdomain
mode does not.

Acceptable for single-user / trusted-tenant deploys; **not recommended**
when untrusted users can author artifacts in your workspace.

### Other env vars

| Var                       | Purpose                                                   |
|---------------------------|-----------------------------------------------------------|
| `ARTIFACTS_HOST`          | Subdomain for hosted pages. Empty → path-prefix fallback. |
| `ARTIFACTS_PROTO`         | `https` (default) or `http` for local dev.                |
| `ARTIFACTS_GATEWAY_WSS`   | Gateway WS origin baked into the embed CSP `connect-src`. |
| `ARTIFACT_SDK_SHA256`     | sha256 of `octipus-artifact-client.js` — pinned in CSP.   |
| `ARTIFACT_TOKEN_SECRET`   | HMAC key for artifact-scoped JWT. Falls back to JWT_SECRET HKDF. |
| `ARTIFACT_BUNDLES_DIR`    | Filesystem root for custom JS bundles. Default `data/artifacts/`. |
| `ARTIFACTS_RETENTION_DAYS`| Move artifacts with no edit, no view and no data refresh for this many days to the trash. `0` (default) = never expire. |
| `ARTIFACTS_TRASH_DAYS`    | Days a deleted or expired artifact stays in the trash before it is removed with its versions, data, share links and bundle files. Default `30`, minimum `1`. |

Both retention settings are also in Settings → Artifacts
(`artifacts.retentionDays`, `artifacts.trashDays`) and take effect at the next
hourly cleanup pass; see [ARTIFACTS.md](./ARTIFACTS.md#cleanup-and-retention).

## Backend binary selection

`bin/octi` runs the Rust backend binary. Set `OCTIPUS_BIN` to select an
explicit path. Otherwise the launcher checks the local release build and
PATH. Use [Development](DEVELOPMENT.md#build-and-run) for the build command.

### Default token budgets

A new installation starts with **10,000,000 tokens per user per UTC day**.
This is Octipus's own usage quota, separate from a model provider's allowance.
The daily quota uses billable-token accounting (fresh input, paid cache writes
and output; cache reads excluded). Sessions also have a cumulative token cap;
that session counter includes cached context and is a different limit.

| Budget | Default | Setting |
| --- | ---: | --- |
| Daily user cap and default worker/session cap | 10,000,000 | `agent.maxTokenBudget` |
| Shared root turn, including delegation | 2,000,000 | `swarm.levelDefaults.root.tokens` |
| Agent / subagent | 800,000 / 300,000 | `swarm.levelDefaults.agent.tokens` / `swarm.levelDefaults.subagent.tokens` |
| Whole pipeline run | 10,000,000 | `agent.pipelineTokenBudget` |
| Plugin models and background runs, per user/day | 10,000,000 | `plugins.hostModelDailyTokens` |
| One plugin background run | 1,000,000 | `plugins.hostAgentRunTokens` |

Admins change installation defaults in **Settings → System → Advanced
configuration**, under Agent, Swarm or Security. Per-user quota overrides are
in **Settings → System → Administration → Quotas & budgets** (`/admin/quotas`).
Per-user overrides accept positive values; resetting an override inherits the
default. Global `agent.maxTokenBudget: 0` means unlimited. Plugin budget zero
means **disabled**, not unlimited.

Explicit database settings, environment values, per-user overrides and saved
session/goal/pipeline budgets are preserved on upgrade. Reset a saved setting
only when you intend to inherit the new default. Existing workers may keep
their spawn-time caps. Starting a new chat does not reset daily usage.

Concurrency, API rate limits, model context/output limits and security
boundaries have not been increased by this budget change. Companion already
starts with a 10,000,000-token daily budget and a 1,000,000-token background-turn
budget.

**Last updated 2026-12-21.** Checked bootstrap and port settings against source. Settings were not applied to a running instance.
