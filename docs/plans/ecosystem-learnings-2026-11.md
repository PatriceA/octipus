# What to take from T3 Code, Orca, OpenBot, OpenMausBot and Hermes Agent (2026-11)

Date: 2026-11-25, updated 2026-12-23
Status: next in line now that the Rust backend is on `main` (PR #634; `v0.8.0`
is the last Node.js release). Checked against `main` at `095edf6` on
2026-12-23; see [where it stands](#where-it-stands-on-the-rust-backend-2026-12-23).
File references point to the Rust backend (`rust/crates/...`) and the
clients (`web/`, `src/`).

Decided 2026-11-25:
- Codex moves to the app-server and Antigravity to ACP, through a generic ACP
  adapter.
- Subscription logins get an information bubble and documentation (section F).

Decided 2026-12-23, after re-reading the providers' terms:
- A Claude login that several people use gets the same clear warning as any
  other vendor's. The block planned on 2026-11-25 is dropped (F5).
- Octipus gives honest warnings and does not police its users. That also covers
  pasted Claude tokens (F5) and backup models (F8).

Companion plan: [steering-v2-2026-11.md](steering-v2-2026-11.md).

We read the code of four projects that are close to Octipus, plus their most
reacted issues and public reviews: T3 Code (pingdotgg/t3code), Orca
(stablyai/orca), OpenBot (nightly-labs/openbot) and OpenMausBot
(milind-soni/OpenMausBot). All four drive vendor CLIs on the user's own
subscriptions. This plan keeps only what Octipus lacks or does worse, checked
against the Octipus code on 2026-11-25. Ideas that only one project has rank
lower than ideas several projects converged on. Section G adds Hermes Agent
(NousResearch), checked on 2026-11-28 for product direction and adoption.

## Where it stands on the Rust backend (2026-12-23)

Updated 2026-12-24. The table says per item what is built and what is open.

| Item | Status | Where it stands |
|---|---|---|
| A1 usage-limit wait | Done | A one-shot `time` monitor continues a chat after the reset (`octipus-api/src/limit_wait.rs`, [MONITORS.md](../MONITORS.md#waiting-for-a-usage-limit)). A pipeline pauses until the reset and the deferred-wake worker resumes it without asking (`octipus-agent/src/pipeline_walk.rs`, `quota_paused`) |
| A2 cache-timed compaction | Measuring query ready, waiting for real data | `scripts/measure-cache-expiry.sql`; cache TTLs in `octipus-models/src/prompt_cache.rs:30-50` |
| A3 schedule gates | Done | Watch probing, `command` checks, closing lines, pause after failures, optional daily limit (`octipus-api/src/schedule_watch.rs`, `schedule_guard.rs`; [HOOKS.md](../HOOKS.md#watch)). A per-task wake gate (`command`/`http`) exists in the background task queue (`octipus-api/src/task_queue.rs:114-200`), unused by schedules |
| B1 avatar | Built, within what the artwork allows | Beats, blink, per-state motion, lean toward the pointer and an off-screen pause (`web/components/companion/companion-motion.ts`). Not built: moving eyes (they are part of the pictures, so the whole avatar leans) and a custom picture per state (there is no custom picture to extend). Each avatar has one timer instead of a shared clock. Idle CPU not measured |
| B2 quick-ask panel | Built, tried on Linux only | `web/src-tauri/src/quick_ask.rs`, `web/components/quick-ask/`. Differs from the scope below: the window is opaque, takes the keyboard while you type, and replies are not spoken. Open: a try on Windows and macOS, a configurable shortcut |
| B3 approvals from the tray | Built | Tray submenu and quick-ask card (`web/lib/pending-requests.ts`, `web/lib/tray-requests.ts`, `web/src-tauri/src/companion.rs`). The opt-in desk pet (PR #818, `web/components/desk-pet/`, `web/src-tauri/src/desk_pet.rs`, [DESKTOP.md](../DESKTOP.md#desk-pet)) shows what waits and opens it. Tried on Linux under a virtual display only |
| B4 look-around | Built | `octipus-api/src/companion_supervisor/lookaround.rs`, `web/components/companion/look-around.tsx`. One call with no tools instead of a read-only tool set. Calendar and mail are not read. Not tried with a real model |
| B5 self-changes and salvage | Built | The chat line with View and Undo (`octipus-api/src/self_changes.rs`), the journal line per closed goal and keeping decisions through consolidation |
| B6 Companion improvements | Built; away detection not yet tried on real desktops | Card: `web/components/dashboard/daily-brief.tsx`; estimate: `saved` in `/api/digest/away`; away: `web/src-tauri/src/away.rs`, `web/lib/away.ts` |
| C1 sign-in to remote MCP servers | Built | `octipus-api/src/mcp_oauth.rs`, `web/components/mcp/sign-in.tsx`. One sign-in per server, not per workspace, because servers belong to the install; it is on the MCP page. Not tried with a real vendor yet |
| C2 catalog of hosted MCP servers | Built | `src/shared/mcp-catalog.json` (42 entries), `web/components/mcp/catalog.tsx`, weekly probe in `.github/workflows/mcp-catalog.yml`. It ships with Octipus instead of the marketplace repository: it runs no code, so it needs no signature and no release with the marketplace key, and it works offline |
| C4 packages, G7 trial | Built, without the marketplace | `octipus-api/src/routes/agent_packages.rs`, `web/components/skills/agent-package.tsx`; [AGENT-PACKAGES.md](../AGENT-PACKAGES.md). Open: publishing through the marketplace with signatures, plugin packages in it |
| C3 MCP Apps | Built | `octipus-tools/src/mcp_client/apps.rs`, `web/components/chat/mcp-app.tsx`; [MCP-INTEGRATION.md](../MCP-INTEGRATION.md#mcp-apps-a-page-under-the-answer). Web chat only. A call from a page is judged by the same rules as an agent's, read-only or not. Not tried with a third-party server |
| C7 | Calendar feed built | Settings → Calendar feed, a secret link (`octipus-api/src/routes/calendar_feed.rs`; [CALENDAR.md](../CALENDAR.md#calendar-feed-your-octipus-work-in-another-calendar-app)). Not tried with a real calendar app. Mattermost and Discord channels built; Discord not tried against Discord itself. Importers: see G3 |
| C5 request card, secret references | Built | `request_secret` (`octipus-api/src/secret_requests.rs`, `web/components/secret-request-form.tsx`; [AUTHENTICATED-CONNECTIONS.md](../AUTHENTICATED-CONNECTIONS.md#an-agent-asks-for-a-key)). 1Password and Bitwarden references: `octipus-api/src/secret_refs.rs` ([how to](../AUTHENTICATED-CONNECTIONS.md#keep-the-value-in-1password-or-bitwarden)). The tools `op` and `bws` are not in the Docker image, and no real account was tried yet |
| C6 links and Try skill | Built | `/chat?new=1&prompt=&skill=&role=&workspace=`, `octipus://new` with the same names in the desktop app, a Try skill button that writes the skill's `example-prompt` |
| D1 "Needs you" and lifecycle | Built | One list for Today, the bell and the tray (`GET /api/me/needs-you`, the project home's grouping). Keep, snooze and settle in the session list; idle sessions settle after 7 days. A chat settles once its linked pull request merged (PR #821), and a personal workspace can stop its commands and remove its worktrees then; both settle actions are off by default |
| D3 large pastes | Built | Pasted text of 32 KiB or more becomes a `.txt` attachment, except while a turn runs (`web/components/chat/prompt-input.tsx`) |
| D2 line comments | Built | Comments on the lines of the Changes view's diffs and of text files, added to the message box as one block (`web/components/chat/line-comments.tsx`). Not built: AI against human line attribution |
| D3 plan-usage meters | Built | Claude Code and Codex windows as their runs report them, fullest first, warning from 80 % (`octipus-api/src/routes/models_cli.rs`). Not built: a reading without a run |
| D3 element picker | Built (PR #760) | The extension's Pick button sends the clicked element's HTML (scripts and password or hidden values removed), styles, selector and a cropped screenshot to the user's open web chats, where Add to message puts them in the composer (`browser-extension/background.js`, `octipus-api/src/gateway/bridge.rs`, `web/components/chat/picked-element.tsx`; [BROWSER-EXTENSION.md](../BROWSER-EXTENSION.md)). Not within frames. The extension's own code has no tests beyond a syntax check in CI |
| E2 managed policy | Built | `octipus-api/src/policy.rs`, `octi policy check`; [POLICY.md](../POLICY.md). Locks settings, turns off chat bots and browser tools, caps vendor CLIs' permission mode. No relay switch |
| D3 side question | Built | `/btw` in the web chat, answered beside the conversation and not stored (`web/components/chat/side-question.tsx`). The terminal has no `/btw` |
| E1 hosted relay | Wanted, not started | Owner decision 2026-12-29: the owner builds it in a local session, with their own logins and hosts, runs it themselves first and moves it to outside hosting once traffic needs it |
| E5 trust as positioning | Done 2026-12-29 | Defaults checked and tightened: listen on `127.0.0.1`, a setup code for a remote first account, shell sandbox `auto`, a narrower auto-allow list, prompt dumps off, self-hosted fonts, MIT on every package. Stated in [TRUST.md](../TRUST.md). Egress stays open and Vibe stays `auto-approve`, both stated (owner decision). Open: the text for octipus.cc, whose site is not in this repository |
| E3 guest links | Built 2026-12-28 | `octipus-api/src/routes/guest_links.rs`, `web/app/guest/page.tsx`, `web/components/chat/guest-links.tsx`; [GUEST-LINKS.md](../GUEST-LINKS.md). Personal chats only, below protection level 3. The guest page and the owner's waiting messages poll; no live connection. Setting `sessions.guestLinks`, lockable by policy |
| E4 report a problem | Done | Account menu → draft issue, redacted and editable, submitted by the person on GitHub (`web/components/report-problem.tsx`, `web/lib/problem-report.ts`) |
| D3 element picker | Built | The extension's popup picks an element; the chat offers it with HTML, styles, selector and screenshot (`browser-extension/background.js`, `web/components/chat/picked-element.tsx`). Frames are not entered |
| F2 Codex app-server | Done 2026-12-29 | Steering, interruption, approvals, limits and personal login; `codex exec` removed, one-shot completions included. See [steering S3](steering-v2-2026-11.md#s3-codex-through-the-app-server-fixes-g1-decided-2026-11-25) for live coverage |
| F3 generic ACP adapter | Built, with two agents | `octipus-tools/src/cli_agent/acp.rs`: session, resume, model and effort, tokens, live messages, permission answers. Differs from the scope below: a request for a tool that is not from Octipus is refused, not shown as an approval, because the agents run without native tools. Copilot added 2026-12-25: live messages (`_session/steering`), `session/load`, only Octipus tools; tested against a local model provider, not a subscription. Version check at start built 2026-12-28 (`agentInfo.version` against the flavor's minimum; the binary path was already a setting, `cliModels.*.binaryPath`). Open: Cursor, OpenCode |
| F4 Antigravity on ACP | Default on `agy` 1.6.4+ | Direct ACP probes using an existing Google login verified private MCP discovery, a 185-second tool call, steering and cancellation ([steering S10](steering-v2-2026-11.md#s10-acp-agents-generic-acp-adapter-decided-2026-11-25)). The sign-in picker offers Google account, Gemini API key and Google Cloud. The full in-app acceptance and retirement of stream-json remain open. |
| F5 shared logins | Built, except the optional sign-in per person | `web/lib/subscription-login.ts`, `web/components/models/subscription-login.tsx`, notes in the My models form. The Claude token path with a second account is still untested |
| F6 Claude on the CLI | Done (unchanged) | `claude -p … --output-format stream-json` (`args.rs:628-632`) |
| F9 CLI as Companion model | Built | Every adapter with `octipus_tools_only` (Antigravity, Copilot, Muse Code, Grok Build): `companion_capable` in `octipus-tools/src/cli_agent/worker.rs`, used by the binding (`routes/companion.rs`), the run (`agent_host.rs`) and the web picker (`src/shared/cli-capabilities.ts`). Open: a live run on each CLI |
| F7, F8 | Built | Info button and warning on Models, warning on Users, same-login note on Topics, `docs/CLI-AGENTS.md`. The setup wizard asks for no CLI login, so the link is in `docs/ONBOARDING.md`. Personal rows show the note in the add form only |
| G1 proposed schedules | Done | `propose_schedule` in `octipus-tools/src/scheduling.rs` stores the offer switched off; the card is `web/components/chat/schedule-proposal.tsx`. The tool permission `propose` turns offers off |
| G2 first real task | Done | `src/shared/onboarding/first-tasks.ts`, offered at the end of the guide as chat drafts |
| G4 which way to work | Done, except one status vocabulary (waits for D1) | `docs/WAYS-TO-WORK.md`, also on the Pipelines and Goals pages (`web/components/ui/which-one.tsx`); actions in `web/components/chat/hand-over.tsx` |
| G5 | Built | Assigning to `pm` is triage: its heartbeat splits, hands over or judges, at most three a run. Optional Triage column on the board (`docs/HEARTBEAT.md`). |
| G6 reply to a routine's result | Built in the app | A routine's chat is named after it, linked from its row on the Hooks page, and holds direct runs' exchange too (`schedule_actions.rs`), so a reply there continues it |
| G6 rest | Built | A direct reply in Telegram, Slack, Discord, Mattermost or WhatsApp to a routine's message continues its chat (`routes/channels/continues.rs`). Teams and email are not covered |
| G3 import | Done for Claude Code, Codex, Cursor and OpenClaw | `octipus-api/src/routes/onboarding_import.rs` lists MCP servers and instructions (admins, no credentials); **Import** creates the ticked ones, switched off. OpenClaw skills in its default folders are mounted. Not covered: OpenClaw daily memory notes, channels and schedules, and `octipus setup` in the terminal |

Found in the check and not in the known-issues register:

1. **Schedule `watch` probing was gone** (A3 above). Restored; the `command`
   kind can build on it.
2. **OpenTelemetry export was gone.** Node 0.8.0 exported OTLP traces; the
   Rust port had no OTLP code. Restored on 2026-12-25 with the same spans and
   settings (`docs/OBSERVABILITY.md`, "Tracing (OpenTelemetry)"), which
   unblocks the Langfuse recipe in the
   [store plugins plan](store-plugins-and-core-extensions-2026-11.md).
3. **The plugin store cannot run on the Rust host**
   ([store plugins plan, P0](store-plugins-and-core-extensions-2026-11.md#p0-bring-the-plugin-store-onto-the-rust-host)).

## Licences

| Project | Licence | What we may do |
|---|---|---|
| T3 Code | MIT (plus trademark policy) | Reuse code with attribution |
| Orca | MIT | Reuse code with attribution |
| OpenMausBot | Apache-2.0; `enterprise/` is source-available | Reuse core code with NOTICE; never `enterprise/` |
| OpenBot | PolyForm Noncommercial | **Ideas only.** No code, no plugin catalog data |

## Rules for this plan

- Build on existing foundations (quota tracker, schedule `watch`, Companion
  reports and basis rules, inline UI, marketplace signing, presence reducer).
  No parallel systems.
- Honest status over optimistic status: a feature reports what actually
  happened (DESIGN.md).
- Anything that interrupts the user (overlay, desk pet, sound) is opt-in and
  dismissable.
- Octipus builds nothing that rotates subscription accounts to dodge limits; it
  likely breaks provider terms. What users set up themselves gets a warning,
  not a block.
- Each item lands as its own PR with tests and a review pass.

## Already in Octipus (no work needed)

Multi-repo projects (top request at Orca #1099 and T3 #1453), a headless
server with a web client (Orca #4280, #10687), Telegram/Teams/WhatsApp
channels (Orca users still ask), Tauri instead of Electron (Orca's memory and
GPU leaks #19831, #38108, #42961), Docker execution environments, explicit
and explicit send modes (`auto | queue | steer | restart`). Schedule gates
for url/file/tasks/inbox/github_prs (A3).

---

## A. Cost and continuity

### A1. Wait for a usage-limit reset, then resume

Seen in: T3 `UsageLimitRecoveryWorker.ts`, Orca `bot-item-usage-limit-wait.ts`.

Exists: the quota entry stores `exhausted` and `resetsAt`
(`octipus-api/src/cli_host.rs:1078-1125`); the CLI worker refuses while
exhausted and falls back to another provider when one is bound
(`octipus-tools/src/cli_agent/worker.rs:2148-2160`); a pipeline pauses with
`providerBlock.resetsAt` (`octipus-agent/src/pipeline_walk.rs:4818-4890`).

Change:
1. When a CLI run fails on a usage limit and no backup lane is bound (or the
   user turned fallback off for the session), record the session or Companion
   goal as `waiting_for_reset` with `resetsAt`.
2. Schedule a durable wake at `resetsAt` (+ small jitter) through the existing
   monitor/Companion scheduling; resume the same vendor session.
3. Companion reports "Resumed after the Claude limit reset" once, through the
   normal report gate. Without a known `resetsAt`, probe hourly, at most 24 times.
4. The session header shows "Waiting for the limit to reset at 14:05" with
   Resume now / Cancel.

Acceptance: a fake CLI that fails with a limit error and a reset time; the run
resumes after the reset without a user message; a restart in between keeps the
wait.

Effort: low–medium.

### A2. Compact idle sessions before the prompt cache expires

Seen in: T3 `IdleCompaction.ts`, OpenBot `cache-expiry-compaction.ts`.

Exists: `octipus-tools/src/cli_agent/compaction.rs`,
`octipus-agent/src/session_compaction.rs`; TTLs in
`octipus-models/src/prompt_cache.rs:30-50`.

Change:
1. Measure first: log, per CLI session, idle gaps against the cache TTL
   (5 min API key, 1 h subscription) and context size. Decide from data whether
   it saves money for Octipus usage patterns.
2. If yes: when a session goes idle with context above a threshold (default
   100k tokens), arm a timer at ~90 % of the TTL; compact if still idle.
3. Record the estimated saving in spend budgets; setting per session and
   global (OpenBot #10521, #9309 ask for a per-agent threshold).

Status, 2026-12-23: step 1 is a query, not new logging. `cost_log` and `agents`
already hold every turn's start, end and cache tokens, so
`scripts/measure-cache-expiry.sql` reads up to 90 days back. Only CLI sessions
can profit: Octipus compacts its own chats at 64k tokens at the latest
(`COMPACTION_TRIGGER_MAX_TOKENS`), below the 100k threshold.

Decide with the query's output. Compacting a context of `K` tokens before the
cache expires costs one cached read and a summary, about `0.05 K + 5 S`, counted
in input tokens. It saves `w (K - R)` if the chat is continued after the expiry,
where `R` is what remains, and nothing if it is not. `w` is the cache write
price: 2 for the 1 h cache, 1.25 for 5 min. Claude Code uses the 1 h cache on a
subscription within its plan, and 5 min with an API key or on extra usage
([Claude Code](https://code.claude.com/docs/en/prompt-caching),
[prices](https://platform.claude.com/docs/en/build-with-claude/prompt-caching),
read 2026-12-23; a cached read costs 0.05 on Opus and Sonnet 5.5 and 5.6, 0.1 on
most older models). With `S` = 3k and `R` = 10k:

| Context | 1 h cache: pays if continued more often than | 5 min cache |
|---|---|---|
| 50k | 22 % | 35 % |
| 100k | 11 % | 18 % |
| 200k | 7 % | 11 % |

Build step 2 only if chats writing 100k or more on return are frequent, and
`percent_continued` is clearly above the limit: a compacted chat also loses
detail, which the table does not count.

Effort: low.

### A3. Cheap gates before scheduled AI runs

Seen in: Orca `--precheck`, OpenMausBot proactive routines, OpenBot
`no_update` / `report_failure`.

Exists: the Companion report gate and a once-per-streak `schedule_failed`
notice (`octipus-api/src/schedule_fire.rs:10`). The schedule `watch` sources
(url, file, tasks, inbox, github_prs) skip a run that has nothing new
(`octipus-api/src/schedule_watch.rs`).

Change:
0. *Done.* **Restore watch probing** in `schedule_fire.rs`, so an unchanged source
   skips the run again, as it did in Node 0.8.0, and update `docs/HOOKS.md`
   ("Watch") with it.
As built (2026-12-23): `command` runs through the owner's shell tool instead of the
task queue's bare `sh`, so permissions and the sandbox apply. Step 2 is a closing
line (`TASK_FAILED: …`, `NO_UPDATE`) instead of two tools: it works with every model
and costs no tool definitions. `NO_UPDATE` is opt-in, and so is the daily limit: a
default of 24 would silently stop a half-hourly schedule. Companion keeps its own
report gate.

1. New watch kind `command`. Reuse the task queue's `command` wake gate
   (`octipus-api/src/task_queue.rs`) for the evaluation: runs in the schedule's execution environment,
   non-zero exit records `skipped_precheck`, no tokens spent.
2. Tools for scheduled and Companion background runs: `no_update` (the run ends
   quietly, no unread count, no notification) and `report_failure` (the turn
   succeeded but the task did not; notify once per failure streak).
3. Backoff on consecutive failures (15 min → 4 h) and a per-day cap on model
   runs per schedule (default 24).
4. "A blip is no news": a degraded probe notifies only if it lasts 10 minutes.

Effort: low.

---

## B. Companion

### B1. Animated avatar

Seen in: OpenMausBot `CursorAvatar.tsx`, `mascot-motion.ts`, `mascot-clock.ts`,
vendored engine `packages/phone-protocol/src/open-bot-avatar/` (reported MIT,
verify before use).

Exists: `web/components/companion/companion-avatar.tsx` renders a static
image with a pulse; `data-state` is set; `followPointer` is accepted but unused.

Change:
1. Motion per presence state (working, waiting, done, interrupted, sleeping,
   idle) with spring motion and per-state blink timing.
2. One-shot beats on presence moments (done → celebrate, failed → alert,
   needs input → curious), 1.4 s over the current state.
3. Eyes follow the pointer when `followPointer` is set.
4. One shared animation clock that sleeps until the next blink and skips
   hidden tabs and off-screen avatars. Budget: idle CPU under 1 % (OpenMausBot
   #4116 measured 16 % without it). Respect `prefers-reduced-motion`.
5. Optional custom picture per state, falling back to the main one
   (OpenMausBot #7165, #4793).

Effort: medium.

### B2. Hold-to-talk quick-ask panel

Seen in: OpenMausBot `electron/talk-panel.mjs`, `talk-session.mjs`. Planned
as item 4 of [companion-presence](companion-presence.md).

Change: Tauri `global-shortcut`; a frameless, transparent, non-focusable
400 px window at the bottom centre of the display under the cursor. States:
Listening… → Sending… → Thinking… → reply preview (markdown stripped) /
"needs you · Open chat" / "Still working · Open chat" after 2 min. Hides after
12 s unless hovered; a click opens the conversation. Typed input when voice
is off. Speech uses a spoken register (no file paths read aloud).

Effort: medium.

### B3. Answer approvals from the companion surface, then the desk pet

Planned as items 1 and 6 of companion-presence. Seen in: OpenBot dynamic
island and agent dock, OpenMausBot tray "lending" indicator.

Change:
1. Tray menu lists pending approvals and Companion decisions with Approve /
   Deny / Open.
2. The quick-ask panel (B2) can show one pending approval.
3. Desk pet (opt-in, later): the B1 avatar in an always-on-top window; badge
   when waiting; sleeps in a corner when idle; hidden in full-screen apps; no
   window exists while hidden (OpenMausBot #6959).

Effort: medium.

### B4. Look-around suggestions

Seen in: Orca `bot-look-around-prompt.ts`, `bot-look-around-policy.ts`.

Exists: `octipus-api/src/routes/hooks/suggestions.rs` is a static,
integration-based list.

Change:
1. A read-only Companion sweep (existing `octipus-tools/src/companion.rs` tool policy; read
   tools only, enforced at the tool layer) once or twice a day.
2. Output cards `{title, why, ask, link}`; `ask` is written as the owner's own
   request. Cards appear on Today and, if enabled, in linked chats.
3. Accepting sends `ask` as the owner's message, which satisfies the
   "Because you said" basis rule. Dismissed titles are stored and fed back
   ("never suggest again in any wording"); accepted ones as positive signal.
4. At most five cards per sweep, never posted empty.

Effort: low–medium.

### B5. Visible self-changes with Undo, and decision salvage

Seen in: OpenBot `instructions-changes.ts`, `memory-changes-message.ts`;
Orca `bot-memory-journal.ts`, `bot-memory-salvage.ts`.

Change:
1. When a turn changes memory, standing instructions, a persona or a skill, the
   transcript gets one line ("Remembered: …", "Updated its instructions") with
   View and Undo. Undo refuses if the item changed again since.
2. Code (not a model) writes a journal line for each closed Companion goal.
3. Consolidation never drops owner decisions: lines matching decided /
   approved / rejected that a prune would remove are kept or offered back word
   for word.

Effort: medium.

### B6. Small Companion improvements

- Away detection (Tauri idle and lock state): choose between a toast and the
  "while you were away" digest.
- The daily brief is one card edited in place, never empty, shown on the first
  open of the day or after 3 h away.
- Time-saved estimate per outcome kind (mail read, draft, report), always
  labelled as an estimate.

Effort: low each.

---

## C. Connectors and plugins

### C1. OAuth for remote MCP servers

Seen in: OpenBot (`docs/architecture/integrations.md`), Orca
(`bot-mcp-apps.ts`). OpenBot's biggest pain cluster is here (#8726, #5817,
#13492, #9184).

Exists: OAuth for Google and Microsoft (`octipus-api/src/routes/oauth_rest.rs`,
`octipus-api/src/oauth.rs`); streamable-HTTP MCP with static headers
(`octipus-tools/src/mcp_client/config.rs:140-255`); a definition-driven connector OAuth
path with client registration was built and later removed
(`docs/plans/daily-driver-gaps.md:230`).

Change:
1. MCP authorization: 401 challenge → protected resource metadata (RFC 9728)
   → authorization server metadata (RFC 8414) → dynamic client registration →
   PKCE S256 → tokens encrypted in the vault, with refresh.
2. Manual client ID/secret fallback for servers without dynamic registration
   (OpenBot #6198).
3. Callback that works on localhost, LAN and behind a reverse proxy; clear
   error states ("redirect URI rejected", "registration refused").
4. Per-workspace connection, revocable from the Connections page.

Effort: medium.

### C2. Curated catalog of hosted MCP servers

Change: entries in the marketplace repository (PatriceA/octipus-plugins) with
vendor URL, auth kind, starter prompts and required scopes. A weekly CI job
probes each entry (401 challenge, metadata, registration). Built from vendors'
public documentation, not from OpenBot's catalog. Start with ~30 entries that
match the daily-driver and business-os needs.

Effort: medium (after C1).

### C3. Render MCP Apps in chat

Seen in: T3 `html-renders.md`, OpenBot.

Change: render `ui://` resources from the MCP Apps standard through the
existing inline UI frame. Network denied in the frame; every non-read-only
call from the app goes through the normal permission check.

Effort: medium.

### C4. Agent and team packages

Seen in: Orca `bot-package.ts`, `bot-text-scan.ts`; OpenMausBot team packages;
OpenBot agent templates.

Exists: signed skill bundles, persona YAML, plugin packages, marketplace
signing.

Change:
1. One package format: persona, role, skills, required connectors, schedules
   (shipped paused), and first-chat offers.
2. Export scan: secrets, invisible characters, risky setup commands; no
   memory, no credentials.
3. Install review screen listing every capability; connections start off.
4. Published through the marketplace with the existing signatures.

Effort: medium.

### C5. Secret references and a private request card

Seen in: T3 `packages/secret-provider-*`, `request_secret`.

Change: store `op://…` (1Password) or Bitwarden references instead of values
where the user prefers; a `request_secret` card in the web UI and channels lets
an agent ask for a key without the value entering the transcript.

Effort: medium.

### C6. Deep links and skill example prompts

Change:
1. `octipus://new?prompt=&role=&skill=&workspace=` (desktop) and the matching
   web URL. Never auto-run; strip zero-width and tag characters and say so.
2. Skills may declare `example-prompt:`; a "Try skill" button fills the draft.

Effort: low.

### C7. Smaller connector items

- ICS feed of schedules, goals and Today items (OpenBot routine feed).
- Discord and Mattermost channels (Orca #45757, #46844).
- Importers that run inside the other product and produce a zip (OpenClaw
  first).
- Generic ACP adapter: decided, see F3.

---

## D. UI and UX

### D1. "Needs you" inbox and session lifecycle

Seen in: T3 thread sidebar, Orca work items.

Change: sessions move between Active, Pinned, Snoozed and Settled. Auto-settle
after 7 days idle or when the linked PR merges. Optional settle actions per
project (clean worktrees, stop dev servers). One "Needs you" list (approvals,
questions, failed goals) shared by Today, the tray and the bell.

Effort: medium.

### D2. Review changes line by line

Seen in: Orca annotate-AI-diff.

Change: line comments on `diff-view.tsx` and documents; send them to the agent
as one batch. AI vs human line attribution later.

Effort: medium.

### D3. Smaller UI items

- Browser extension element picker: HTML, styles, selector and a screenshot
  into the chat.
- Claude and Codex plan-usage meters, tightest limit first, warning at 80 %
  (extend `octipus-api/src/routes/models_cli.rs`, today zai and Moonshot only).
- Side chat (`/btw`) that does not enter the main thread's future context.
- Large pastes (32 KiB or more) become attachments.

---

## E. Business

### E1. Optional hosted relay

All four monetize the same layer: hosted pieces a self-hosted app can't do
alone. OpenMausBot Cloud ($15/$49/$99 a month), OpenBot hosted servers, Orca
Cloud connector service, T3 Connect.

Proposal (decided 2026-12-29: wanted; the owner builds it locally with their own
logins and hosts, self-hosts it first and moves it outside when traffic needs it):
1. One shared official Telegram and Slack bot; a chat links with a one-use
   link, no BotFather or Slack app setup.
2. Web push for the PWA and phones.
3. A public webhook ingress for instances behind NAT.

Self-hosting without the relay stays fully functional. The relay sees as little
as possible (routing metadata; message bodies end to end where the platform
allows).

### E2. Team policy and managed policy file

Seen in: Orca team policy flags, T3 managed policy.

Change: an admin policy file that locks settings, caps the permission mode, and
can turn off bots, computer use, community plugins and the relay; `octipus policy
check` validates it. Fits the "Octipus goes enterprise" track.

Effort: low–medium.

### E3. Guest links for sessions

Seen in: T3 guest links.

Change: a read-only link to one session, expiring after 24 h; a guest's
messages wait for the owner to send or dismiss. Useful for consultants and
agencies.

Effort: medium.

### E4. "Report a problem" from inside the app

Seen in: T3 triage, OpenBot feedback.

Change: Companion or a menu item drafts a GitHub issue with version, provider,
recent errors and redacted diagnostics; the user reviews and submits it.

Effort: low.

### E5. Trust as positioning

Complaints at all four: telemetry on by default (T3 #4123), full access by
default (OpenBot, Orca), "open source" claims under a noncommercial licence.
Check Octipus's defaults against each, then say so on octipus.cc.

---

## F. Agent runtimes and credentials (decided 2026-11-25)

Decisions:
- Codex moves to `codex app-server`.
- Antigravity moves to `agy acp`.
- A generic ACP adapter is built.
- Subscription logins: warn honestly, never block (F5, F7, F8; changed
  2026-12-23).

### F1. SDKs give little; the vendors' interactive protocols give the most

What each option offers, from the vendors' docs and source as of 2026-11-25:

| Vendor | Today | Vendor SDK | Interactive protocol | Decision |
|---|---|---|---|---|
| Claude | `claude -p` stream-json | TS/Python Agent SDK, which bundles and spawns the same binary. Adds in-process MCP tools, callbacks and typed `interrupt`/`setModel`/`priority` | stream-json control requests (not formally documented) | Stay on the CLI (F6) |
| Codex | `codex exec` | `@openai/codex-sdk` (TS) spawns `codex exec`; nothing gained | `codex app-server`: `turn/steer`, `turn/interrupt`, approval requests, rate limits, ChatGPT login | App-server (F2) |
| Antigravity | `agy -p` stream-json, buffered | `google-antigravity` (Python, preview): API key or Vertex only, **no Google-account login** | `agy acp`: second `session/prompt` steers (≥1.5.0), `session/cancel`, `session/request_permission`, `oauth-personal` | ACP (F4) |
| Cursor, Copilot, OpenCode, Kimi, Cline, Devin… | not supported | assorted SDKs, mostly API-key auth | ACP | Generic ACP adapter (F3) |

Sources: code.claude.com Agent SDK, headless and legal pages; codex
`sdk/typescript/src/exec.ts`; learn.chatgpt.com app-server docs;
antigravity.google SDK, headless, ACP and FAQ pages; t3code
`AntigravityAcpSupport.ts`; openbot `acp-flavor-antigravity.ts`.

### F2. Codex through the app-server

Implementation lives in the steering plan, S3. This plan decides the
direction only: `codex exec` stays as a fallback until the acceptance
workflows pass, then it is removed (removed 2026-12-29). No Codex SDK: the TypeScript one spawns
`codex exec`, and the backend is Rust.

### F3. Generic ACP adapter

One adapter for agents that speak the Agent Client Protocol. Octipus is the
ACP client; the agent runs as a child process over stdio JSON-RPC.

Scope:
1. **Session lifecycle:**
   - `initialize`: capabilities, auth methods, the agent's `_meta`;
   - `authenticate`;
   - `session/new` with Octipus's scoped MCP server as the only MCP server;
   - `session/load` or `session/resume`;
   - `session/prompt`, `session/cancel`.
2. **Events:** map `session/update` (message chunks, thoughts, tool calls,
   plans, usage) onto the existing worker events. Activity is a structured
   stream, not buffered.
3. **Approvals:** `session/request_permission` enters Octipus approvals,
   like Claude's control requests. Unattended runs deny.
4. **Client capabilities:** Octipus does not offer `fs/*` or `terminal/*` to
   the agent. File and shell work goes through Octipus tools, so the locked
   mode for spaces and personal rows holds.
5. **Flavors.** Per-agent overrides live in a small table: auth methods,
   minimum and recommended versions, steering strategy (steering plan S10),
   compaction support, model listing and quirks. Start with Antigravity
   (F4), then Cursor (`cursor-agent acp`) and Copilot (`copilot --acp`), then
   OpenCode.
6. **Capabilities** are declared through the steering plan's S2 contract
   (`midTurn`, `steerAcceptsImages`, `readReceipts`…), never inferred from the
   agent's name.
7. **Runtime.** The agent's binary path is configurable per adapter, with a
   version check at start. Managed downloads are optional and later.
8. **Tests:** replay fixtures recorded from real agents, plus a fake ACP
   agent for unit tests.
9. **Library.** Use a Rust ACP crate if one exists and its licence fits;
   otherwise write a small JSON-RPC client.

Not in scope: Octipus as an ACP *agent* for editors (separate item if wanted).

Effort: medium–high.

### F4. Antigravity on ACP

Replaces the `agy -p` stream-json adapter.

1. Run `agy acp` with agy ≥1.5 (t3code recommends 1.5.12). Pass Octipus's
   instructions through the system-prompt append Antigravity reads from
   `_meta`.
2. Spike: can the private `octipus-managed` custom agent (no native tools, no
   subagents) still be selected under ACP? If not, deny native tool requests
   at `session/request_permission` and record that limit.
3. Steering: a second `session/prompt` on the running session (≥1.5.0),
   serialised; `midTurn: native` from 1.5.0, `none` below.
4. **Auth: offer both methods.**
   - The sign-in method picker offers the personal Google login
     (`oauth-personal`) and AI Studio or Gemini Enterprise / Vertex keys.
   - The personal login carries the information bubble from F7. Nothing is
     blocked.
   - Google permits this setup (read on 2026-12-23,
     [terms](https://antigravity.google/terms) item 6 and
     [FAQ](https://antigravity.google/docs/faq)): the unmodified CLI in
     headless mode called from another harness, a third-party interface over
     ACP, and configuration through custom agents and MCP servers.
   - Not permitted: using the login's tokens outside `agy`, modifying or
     bypassing its runtime, using it as "a raw model proxy for an external
     agent loop", and sharing a login across users. So `agy` keeps running
     its own agent loop, and Octipus never calls Google with its token.
   - Neither page says whether an agent without native tools is fine. The
     spike in step 2 keeps to documented settings.
5. Keep the current private HOME and settings isolation.
6. Remove the stream-json adapter once ACP passes the live opt-in test
   (`OCTIPUS_LIVE_CLI=antigravity`).

Effort: medium, on top of F3.

### F5. One subscription login used by several people: warn, don't block

Decided 2026-12-23. This replaces the owner-only rule for Claude from
2026-11-25.

**Why.** The machine holds one login per CLI, and a household shares it like
other family services. Whether to accept the risk is up to the person who runs
the install. Octipus says plainly what the terms are and does not police it.

**What the terms say** (read on 2026-12-23). None of the pages mentions family
or household, so there is no exception to point to:

| Provider | Wording |
|---|---|
| Anthropic, [consumer terms](https://www.anthropic.com/legal/consumer-terms) | "You also may not make your Account available to anyone else." |
| Anthropic, [Claude Code legal page](https://code.claude.com/docs/en/legal-and-compliance) | Developers may not "route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users" |
| OpenAI, [terms of use](https://openai.com/policies/terms-of-use/) | "You may not share your account credentials or make your account available to anyone else" |
| Google, [Antigravity FAQ](https://antigravity.google/docs/faq) | "sharing, pooling, or reselling individual entitlements across multiple users is not permitted" |

**How several people reach one login today:**
- the install-models flag is on for their account (the default for accounts an
  admin creates; off for people who sign up themselves);
- `sharedUse` is on, in shared spaces;
- sponsored turns, group chats and the API.

**What Octipus does:**
1. Routing stays as it is. No row is refused, no migration changes a setting.
2. The shared-row warning (F7) appears where an admin opens a login to others.
   It names the provider and says the account can be suspended.
3. An install with one account sees only the plain information bubble.

**Fix with it: the My models form.** For a CLI it asks for a "CLI token" and
explains nothing. A second person cannot add a second ChatGPT or Google
subscription at all.
- Say per CLI what goes in the field: Claude takes a token from
  `claude setup-token` or an API key; Codex takes an API key. No other CLI is
  accepted as a personal model (`check_model_id` in `routes/models_me.rs`
  refuses Antigravity and Vibe).
- Test the Claude token path with a second account. It is unverified.

**Pasted Claude tokens stay** (decided 2026-12-23). Anthropic says developers
may not "collect, store, or intermediate Claude.ai credentials or session
tokens" and that sign-in "must complete through Anthropic's own flow". Whether
that covers a self-hosted install is unclear. The field keeps working. Next to
it the form says: "Octipus stores this token encrypted on this server.
Anthropic's terms say sign-in should go through its own flow. An API key avoids
the question."

**Optional, for convenience only:** start the vendor's own sign-in inside a
person's private CLI home (`users/<id>/cli-home`), so each person can have their
own Codex or Antigravity login on one machine. It would add a way to sign in and
replace none. Needs a trial per CLI on a server without a browser.

Tests: routing is unchanged with and without a warning; the form's text per
CLI.

Effort: low; the optional sign-in is medium.

### F7. Subscription logins: information bubble and documentation

Every vendor subscription login, Claude included, gets an information bubble in
the UI and a section in the documentation. That covers Claude Code, Codex with
a ChatGPT login, Antigravity with a Google login, Grok Build, Muse Code and
Mistral Vibe.

The main concern is one install serving several people, above all an Octipus
hosted for colleagues or a company. An install with one user is the low-risk
case.

**Where the bubble appears:**
1. **On every subscription CLI row** (install and personal), a small ⓘ next
   to the login. One or two sentences plus a link to the docs section.
2. **More visibly when other accounts can use the row:**
   - the install-models flag is on for other accounts;
   - `sharedUse` is on;
   - the row serves a sponsor, a remote turn or a group chat.

   The notice is shown where an admin makes that choice, and on the Users
   page next to the install-models flag.
3. **In Antigravity's sign-in method picker**, next to the personal Google
   login (F4.4).

**Behaviour:**
- Dismissable per user and row; dismissal is remembered.
- It never blocks, never changes routing, and sends nothing anywhere.

Draft texts. These describe the providers' terms; they are not legal advice.
- **Generic:** "This model runs on a personal subscription login. Providers'
  terms usually cover your own use. If other people use this install, check
  the provider's terms first. → Subscription logins and provider terms"
- **Shared row:** "Other accounts on this install can run on this login.
  {Provider}'s terms do not allow making a personal account available to
  others, and mention no exception for families. The provider can suspend the
  account. An API key or a local model avoids this. The choice is yours."
  Only for Anthropic, OpenAI and Google, whose terms were read; the others get
  "Check whether {provider}'s terms allow this."
- **Antigravity personal login:** "Google permits running the unmodified
  Antigravity CLI from other tools. Sharing one login across several people is
  not permitted."

**Documentation:**
- New section "Subscription logins and provider terms" in `docs/CLI-AGENTS.md`.
- Linked from `docs/SPACES.md`, `docs/INSTALLATION.md` and the setup wizard's
  model step.

Contents of the section (written in our own words; OpenBot's page is a model
for structure only, its licence is noncommercial):

1. **Opening statement:** "Octipus does not sell, resell or pay for model
   usage. Each CLI signs in with your own account or key, and your agreement
   with that provider covers all use through Octipus. Octipus does not check
   whether your use fits a provider's terms. It tells you what they say, and
   the choice is yours. A provider can limit or close an account that breaks
   its terms. This page is not legal advice."
2. **Per vendor:**
   - how Octipus runs the CLI (unmodified binary, the vendor's own sign-in
     flow, where the credential stays);
   - what the provider says, quoted, with link and "read on" date;
   - what Octipus warns about.
3. **Risk by use**, one table for all vendors:

   | How the install is used | Risk with a personal subscription | What Octipus does |
   |---|---|---|
   | Only you, on your own machine or server | Low. You sign in to the unmodified CLI through the vendor's page. Google explicitly permits running the unmodified `agy` from another tool | Information bubble only |
   | Private or family install, each person signs in their own account | Low. Each request uses its requester's own plan | Information bubble only |
   | Family on one person's login, private install | Outside the wording of Anthropic's, OpenAI's and Google's terms; no family exception is mentioned. How strictly a household is treated is unknown. The account owner carries the risk | Visible warning, no block (F5) |
   | Automations running for you (Companion, schedules, webhooks, many parallel agents) | Moderate. Plans assume ordinary individual use; heavy unattended use can exceed that | Information bubble; spend and turn limits apply as usual |
   | People outside the household run on one person's login (install models, `sharedUse`, sponsor, group chat) | High. One person's plan serves other people's requests | Visible warning where the admin enables it, no block (F5) |
   | Hosted for colleagues or a company | High with shared logins | Recommend API keys, or each person their own login |
   | Several logins of one vendor to get past usage limits | High. It works around the limit of the plan | Documented; no feature that does it for you (F8) |

4. **Recommended setups:** API key, Bedrock, Vertex or Foundry for Claude; AI
   Studio or Gemini Enterprise keys for Antigravity; each person their own
   login otherwise.
5. **Terms change.** Every quote carries a "read on" date, and re-checking
   the page is part of each release checklist.

Tests: the bubble renders for each case. It is absent for API-key rows,
dismissal persists, and routing is unchanged.

Effort: low.

How the others handle it (checked 2026-11-28 in their repositories):

| App | Approach |
|---|---|
| OpenBot | A dedicated `docs/provider-terms.md`: the "we don't check your use" disclaimer, "not legal advice", Anthropic quoted with a read date, "Anthropic has not confirmed…", a risk-by-use table, an API-key recommendation. Linked before a Claude sign-in on a server. No in-app warning found |
| OpenMausBot | Short in-app wording ("your own Claude subscription… no password sharing"). The self-hosting doc says the bots share the subscription's limits. A failover never rotates to another login of the same subscription (`server/limit-failover.ts`) |
| t3code | FAQ "Will I get banned?": "No… within the TOS of Claude Code, Codex, and Google Antigravity… If it works in T3 Code, you can trust it is safe." Partnerships not verifiable. Refuses an auto-switcher, yet links a subscription-pooling guide ("Early apologies if it gets you banned") |
| Orca | Silent: "bring your own subscription". Offers one-click account hot-swap for Claude, Codex and Antigravity |

We take OpenBot's honesty and structure. We avoid t3code's guarantee, which Octipus cannot give.

### F8. Backup on the same login: say so, don't refuse

Changed 2026-12-23: the refusal planned on 2026-11-28 is dropped.

Seen in: OpenMausBot `server/limit-failover.ts`, whose code comment warns that
rotation breaks the terms and can get accounts closed; t3code builds no
auto-switcher for the same reason. The Anthropic, OpenAI and Google pages read
on 2026-12-23 do not name rotation in so many words; Google's names "pooling".

1. **Octipus builds no account switcher:** nothing that collects several logins
   of one vendor and moves between them at a limit.
2. **A backup the user sets works as configured.** Topics bind install models
   only, and a machine holds one login per CLI. Two models of one CLI therefore
   share a login, and a second login cannot be set there. The Topics page says
   so: "Primary and backup both run on this machine's {CLI} login, so a usage
   limit can stop both."
3. **The risk of a second login** (accounts can be closed) is described in the
   documentation.
4. **At run time** fallback follows the configured backup. Waiting for the
   reset (A1) stays available.

Tests: the note appears for two models on one login and not for an API key or
another vendor; the binding is saved either way.

Effort: low.

### F6. Claude stays on the CLI

The Agent SDK bundles and spawns the same binary under the same terms. Octipus
keeps `claude -p` stream-json (`cli_agent/args.rs:628-632`). The TypeScript
and Python Agent SDKs cannot run in the Rust backend anyway; their docs remain
the reference for the control requests (`interrupt`, `priority`,
`set_model`) that the raw protocol leaves undocumented.

### F9. CLIs with Octipus tools only as the Companion model

Decided 2026-12-25: every CLI adapter that runs with Octipus tools only may be
the Companion model. Today these are Antigravity, Muse Code and Grok Build
(`octipus_tools_only: true` in the adapter table,
`octipus-tools/src/cli_agent/worker.rs`).

**Until now** every CLI model was refused:
- when it is bound: `is_controller_model` required `provider != "cli"`
  (`octipus-api/src/routes/companion.rs`);
- when Companion runs: "The Companion supervisor requires an API or local text
  model" (`octipus-api/src/agent_host.rs`);
- in the web picker: `canSupervise` excluded `provider === 'cli'`
  (`web/components/companion/supervision-settings.tsx`).

The reason holds for the other CLIs. Companion's restricted toolbox can be
enforced only when every tool call goes through Octipus, and Claude Code,
Codex, Vibe, GLM and Kimi bring their own shell and file tools.

**Why these qualify:**
- **Muse Code:** `run.toolset` lists only the bridge tools; Muse's approvals
  are off; its workspace is an empty directory.
- **Antigravity:** the private `octipus-managed` agent has `tools: []` in both
  transports; over ACP a request for a tool that is not from Octipus ends the
  run.
- **Grok Build:** marked the same way in the adapter table.

**The toolbox holds on a CLI as well.** The Companion turn's tool list is
filtered to its controller toolbox before the model sees it
(`octipus-agent/src/service/compose.rs`). The CLI bridge offers exactly that
list, and refuses any other name with `TOOL_NOT_REGISTERED_FOR_AGENT`
(`octipus-tools/src/cli_agent/bridge.rs`). Approvals resolve as on the native
path (`attended` falls back to the root, `octipus-tools/src/middleware.rs`).

**Change:**

1. **One rule, in the shared crate:** a CLI row may be the Companion model when
   its adapter is `octipus_tools_only`. It must also serve text and not be a
   reasoner, but `supports_tools` is not required: it describes API function
   calling, and CLI rows are saved with it off.
2. **Applied in all three places:**
   - the binding check;
   - the run-time check;
   - the web picker, through the model patterns of those adapters in
     `src/shared/cli-capabilities.ts`.

   A Rust test keeps the patterns in step with the adapter table.
3. **Refusals.** Other CLIs are refused with a message naming the CLIs that
   are allowed.
4. **Maintenance stays on API or local models.** It runs in the maintenance
   runtime with host access.
5. **Budgets.** The turn's token budget and iteration limit apply as for any
   Companion turn, and usage reported by the CLI counts toward them.
6. **Picker note.** CLI choices are labelled "runs with Octipus tools only".
   The picker says that background check-ins draw on that CLI's login, which
   is install-wide (see F5).
7. **Docs.** `docs/COMPANION-SUPERVISION.md` says which CLIs qualify and why.

**Acceptance:**
- Binding an Antigravity, Muse Code or Grok Build row succeeds; Claude Code,
  Codex, Vibe, GLM and Kimi rows are refused with the new message.
- A supervisor turn on such a row is offered only the controller toolbox.
- Maintenance on a CLI row is still refused.

Effort: low–medium.

---

## G. From Hermes Agent (checked 2026-11-28)

Source: NousResearch/hermes-agent at `29bbd2d9` (2026-11-28), releases
v0.23.1–v0.23.5, issues. This section covers product direction and adoption.
Architecture and caching are in
[the 11-08 study](../reports/architecture-review-2026-11-08/hermes-agent.md).

**Where Hermes is going:**
- **Consumer desktop first:** onboarding is a scripted chat that ends with a
  real first task. A desktop redesign is announced: one agent sidebar, central
  Routines, one page for skills, plugins and tools.
- **Bots as the unit of value:** a "Bots Market" of templates is announced
  but not yet in the repository.
- **Proactivity only with consent:** #158538 rejects a background scanner.
  Every proactive run is a job the user approved on a card (#158289), and
  results land in an inbox you can reply to (#158555).
- **Hosted and paid:** Hermes Cloud, a shared "Team Gateway" bot, a free tier,
  Portal plans (Free / $20 / $100 / $200).
- **Plugins over core:** 2,686 catalog entries, in tiers Official, Verified
  and Community.

**Kanban vs team:**
- There is no single choice. "Team" is Bot Mode: persistent per-profile
  chats, Routines, group chats of 2–6 bots with round caps. Kanban is a
  separate durable board whose workers are profiles, with Auto/Manual
  decomposition of a Triage column.
- Both are on by default, and their docs never mention each other. A
  community post supplies the missing model: "Bot Mode organizes your agents,
  Kanban organizes their work".
- The seams produce bugs: `message_agent` kills a kanban worker (#144635);
  board notifications can't reach a bot chat (#148321); identity and progress
  are unclear across both (#157641, #157823).
- #81405 proposes a Team entity where the user explicitly picks Quick Chat
  or Managed Work. It is open with no reactions.

Lesson for Octipus: it already has four ways to get work done:
- chat with swarm;
- pipelines;
- to-dos with role agents;
- Companion goals.

The risk is Hermes's: parallel surfaces with no map between them. Don't add a
fifth; connect the four (G4).

### G1. Proposed schedules behind a consent card

Change: when a conversation reveals recurring or owed work ("remind me
before the trip", a reply the user owes), the agent proposes a schedule
through an inline UI card with "Schedule this job?" and the time, the
delivery target and the permissions it would use. Nothing is scheduled
without a click. New schedules start paused until a time is picked, and a
setting turns proposals off. Joins B4 (look-around) and A3 (gates).

Octipus has hooks and schedules, a seeded Daily Briefing and Companion
standing instructions; no proposal card.

Effort: low–medium.

### G2. Onboarding ends with a first real task

Seen in: `session_rules/onboarding_first_tasks.py` (up to 4 picks, gated by
facts of this install, plus "name your own").

Change: the setup guide's last step offers up to four first tasks that fit
what was just set up:
- mailbox connected → "Brief me on today";
- project folder → "Map this repository";
- notes or Obsidian vault → "Turn my notes into a wiki";
- CLI agent → "Fix one open issue".

Each runs as a normal session, so the first thing a user sees is a result, not
an empty chat. Today ONBOARDING.md ends at "Try your first chat".

Effort: medium.

### G3. Import from the agents people already use

Seen in: `hermes setup` detects OpenClaw, Claude Code, Codex, Cursor, Grok
Bot and OpenBot, and asks "Import your setup from …?" with a plan per item and
`--dry-run` (`website/docs/user-guide/import-from-other-agents.md`).

Change: in the setup guide and `octipus setup`, detect:
- `~/.claude` (skills, `CLAUDE.md`, MCP servers);
- `~/.codex` (`config.toml` MCP servers, `AGENTS.md`);
- OpenClaw and Cursor configurations.

Show a plan per item:
- skills go to the skill library;
- MCP servers to the MCP configuration, disabled until reviewed;
- instructions to a persona or note.

Never copy credentials. A dry run comes first. Replaces the "importers" line
in C7.

Effort: medium.

### G4. One map of the ways to get work done, and promote actions

Change:
1. *Done.* A decision table in the docs and in the app's help:

   | You want | Use |
   |---|---|
   | An answer or a bounded change now | Chat (the root delegates if useful) |
   | Fixed stages with approvals | Pipeline |
   | Work picked up later or by a role | To-do with a role agent |
   | An outcome owned until verified, across sessions | Companion goal |

2. Promote actions in a chat: "Make this a to-do", "Make this a goal" and
   "Run as a pipeline". Each carries the conversation's request and evidence.
   No retyping.
3. One status vocabulary across the four, shown in "Needs you" (D1).

Effort: low for the table, medium for the actions.

### G5. Auto or manual breakdown on the board

Seen in: Hermes Kanban `kanban.auto_decompose`, capped per tick.

Change: an optional Triage column on the To-dos board.
- **Auto:** the `pm` role breaks a dropped item into a task graph assigned to
  roles by their descriptions, with at most N items per heartbeat.
- **Manual:** the item waits for the user.

The parent item closes only when its children are done and the `pm` role
judges the result. Octipus already has the `pm` role writing a backlog in one
call.

Effort: low–medium.

### G6. Reply to a routine's result to continue it

Change: a schedule or role-agent result in the inbox or a linked chat can be
answered directly, and the reply continues that run's session with its
context.

Check first what the inbox and away digest already allow.

Effort: medium.

### G7. Role templates with a trial run

Fits C4 (packages). Installing a role or team template offers a sample task
to try it on before anything is scheduled. Its schedules stay off until a
time is picked.

Effort: low on top of C4.

### G8. Hermes plugin catalog

The catalog's top 50, the store plugins to build from it, and the core
extensions they need are in their own plan:
[store plugins and core extensions](store-plugins-and-core-extensions-2026-11.md).

### Not taken from Hermes

- A catalog of thousands of community plugins: curated quality over count.
- Persistent per-role "forever" chats and bot group chats: high effort. Revisit
  with the workroom plan (`docs/plans/workroom-and-swarm-federation.md`).
- Hosted Cloud and a shared team bot: already E1.

---

## Lessons from their bug trackers

- Images stored inline in the database (T3 #26591: 1.4 GB).
- Delete that does not delete (T3 #17845).
- Git checkpoints time out on large repositories (T3 #26227).
- Idle animations burn CPU (OpenMausBot #4116).
- Overlay windows block the screensaver (OpenMausBot #6959).
- Agent-reported token overhead far above the native CLI (T3 #7338): measure
  Octipus against the native CLI for the same task.

## Order

1. **Provider terms:** F7 with F5 (information bubble, shared-login warning,
   documentation, clearer My models form) and F8 (note for a backup on the
   same login).
2. **Quick wins:** A1, A3, E4, C6, G4 (the decision table), then A2 once
   measured.
3. **Adoption:** G2 (first real task), G3 (import), G1 (consent cards), G4
   promote actions.
4. **Runtimes:** F2 (with steering S3), then F3, then F4.
5. **Connectors:** C1, C2, C5.
6. **Companion:** F9 (CLIs with Octipus tools only as the Companion model), B1,
   B2, B4, B5, then B3.
7. **Packages and business:** C4 with G7, E2, E3; E1 in the owner's local
   session.
8. **Later:** C3, D1, D2, D3, B6, C7, G5, G6.

## Not doing

- An account switcher that rotates subscription logins (F8).
- Blocking a user's setup because of a provider's terms (F5, F8).
- Copying OpenBot code or catalog data.
- Star, follow or referral nudges in the app.
- Per-worktree VMs (execution environments cover this).
- A model that decides between queue and steer.

## Open questions

1. Hosted relay: wanted at all, and who runs it? Decided 2026-12-29: wanted;
   the owner runs it, self-hosted first and outside once traffic needs it.
2. Avatar: vendor the OpenMausBot engine (after a licence check) or write our own?
3. Should idle compaction run for sessions the user may not return to?
4. Which 30 hosted MCP servers come first?

Decided 2026-12-23: every subscription login gets information and warnings
only, Claude included (F5, F7, F8). Multi-user installs where each person signs
in their own login are documented, not confirmed with Anthropic in writing.

## Sources

- T3 Code: `apps/server/src/orchestration-v2/`, `docs/user/*.md`,
  `packages/provider-*`; issues #231, #4123, #7338, #26227, #26591, #17845.
- Orca: `src/main/bots/`, `src/shared/bots/`, `docs/site/content/docs/`;
  issues #1099, #19831, #38108, #42961, #45757.
- OpenBot: `docs/architecture/*.md`, `src/backend/agent/`; issues #8726,
  #6198, #10521, #2463.
- OpenMausBot: `src/lib/mascot.ts`, `src/components/mascot-clock.ts`,
  `electron/talk-panel.mjs`, `docs/proactive-routines.md`; issues #4116,
  #6959, #7165.
- Reviews: andrew.ooo (T3 Code, OpenMausBot), openreplay.com (Orca),
  explainx.ai and mindstudio.ai (OpenBot). No substantial Hacker News or
  Reddit threads were found for any of the four.
- Limit: for Orca and OpenMausBot only issue titles and bodies were read, not
  comment threads.
