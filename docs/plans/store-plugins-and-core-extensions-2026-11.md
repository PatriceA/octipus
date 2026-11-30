# Store plugins and core extensions from the Hermes plugin catalog (2026-11)

Date: 2026-11-29

**Status:** planned, queued after the backend port to Rust together with the
[ecosystem plan](ecosystem-learnings-2026-11.md)
([roadmap](../../ROADMAP.md#big-break-the-backend-moves-to-rust)). Nothing
here is started.

**References:**
- Host API references point to the Node.js host as of 0.7.0
  (`src/api/routes/plugin-host.ts`, [PLUGIN-PACKAGES.md](../PLUGIN-PACKAGES.md)).
  The port keeps the plugin contract; each plugin is re-tested on the Rust
  host before it is published.
- Research basis: the Hermes Agent plugin catalog
  (`NousResearch/hermes-agent/plugin-catalog`, commit `29bbd2d9`, 2026-11-28,
  2,685 entries) ranked by repository stars, catalog tier and web mentions.
  Summary and the top 50 are in the [appendix](#appendix-the-hermes-top-50).

The plan has two parts:

1. **Store plugins:** ten plugins to build on the Octipus side and then
   publish to the plugin store (`PatriceA/octipus-plugins`).
2. **Core extensions:** host API additions those plugins need, and features
   inspired by Hermes plugins that only core can do, because they touch the
   agent loop, channels or tool results.

## How a store plugin is built

Plugins are built and tested against an Octipus host before they go to the
store.

1. **Start** from `plugins/_template` in the store repository, or
   `src/plugins/templates/guided-connection` for one that needs a connection.
   Follow the example plugins (`plugins/reader`, `plugins/research`): a
   dependency-free MCP server over stdio, a static page, everything through
   the host API.
2. **Check:** `octi plugin validate <dir>` and `octi plugin permissions <dir>`.
   The permissions list is what an admin will approve; keep it minimal.
3. **Install and test** it as a private local plugin on a development host (no
   signing needed). Then run its own tests and the acceptance list in its
   section below.
4. **Re-test on the Rust host** before publishing.
5. **Submit** a pull request to the store repository. Its `check.mjs` and
   `test-plugins.mjs` gate runs; the maintainer signs and publishes.

Rules for every plugin in this plan:
- **The narrowest true effect for each tool.** `read` changes nothing,
  `write` changes Octipus data, `external` acts outside Octipus or spends
  money, and asks first.
- **No self-updating code.**
- **The listing says what leaves the machine and to whom**, in plain words,
  like the "Disclosure" lines of Hermes catalog entries (see E4).
- **Rebuilt from scratch.** No code is copied from the Hermes plugins; several
  are AGPL.
- **A vendor's API key** is the plugin's own secret, set by an admin. A user's
  own account goes through an approved connection, never into plugin settings.

## Part 1: Store plugins

| # | Plugin | Needs from core | Effort |
|---|---|---|---|
| P1 | Home Assistant | E1 (connection writes, path templates) | Medium |
| P2 | Board views | E3 (task graph fields) | Low |
| P3 | Video → notes | — | Low–medium |
| P4 | Composio bridge | — | Medium |
| P5 | SEO / AEO audit | — (v2: E1) | Medium |
| P6 | Audio studio | — (v2: E2) | Low |
| P7 | Search and crawl pack | — | Low–medium |
| P8 | Apify actors | — | Low–medium |
| P9 | Snyk scan | — | Medium |
| P10 | Spotify | E1 | Medium |

### P1. Home Assistant

Seen in: Hermes `homeassistant` (official).

Purpose: device states, history, service calls and change alerts for a home
or office install.

| Tool | Effect | What it does |
|---|---|---|
| `ha_states` | read | Entities and areas, filtered by area, domain or name |
| `ha_history` | read | An entity's history over a window |
| `ha_call_service` | external | Calls an allowed service (`light.turn_on`, `climate.set_temperature`…); asks first, showing the service and its data |

Access and setup:
- **Connection.** Home Assistant usually runs on the LAN, and the plugin's own
  network proxy refuses private addresses. Access goes through an approved
  connection (`connections:read`) whose origin is the Home Assistant URL,
  with the long-lived access token in the vault. This is the same pattern as
  the store's `llama-monitor`.
- **Schedule:** every 5 minutes, polls the watched entities, keeps the last
  states in its store (`store:read`, `store:write`) and sends `notify` on a
  configured change.
- **Page:** rooms and devices with their states (protection level 1).
- **Settings:**
  - watched entities;
  - allowed services, empty by default. Locks, alarms, covers and garage
    doors are never in the default suggestions.

Needs E1:
- `ha_history` needs a path with a timestamp, which an exact-path grant cannot
  hold.
- `ha_call_service` is a POST.

Until E1 ships, a v1 can offer `ha_states` and the schedule only.

Acceptance:
- Against the Home Assistant demo container: states listed, a light switched
  after approval, a refused service, a change notification.
- No request leaves for any origin but the connection's.

### P2. Board views

Seen in: Hermes `kanban-gantt`, `kanban-graph`, `kanban-live-gantt`.

Purpose: see the To-dos board as a timeline and as a dependency graph.
- **Timeline:** when work ran, what is due.
- **Graph:** which blocked chain holds what; the lineage of a task.

| Tool | Effect | What it does |
|---|---|---|
| `board_snapshot` | read | The user's tasks with their graph fields, for the page and for agents ("what blocks the release?") |

Access and setup:
- **Host scopes:** `tasks:read`. No network.
- **Pages:** *Timeline* and *Graph*. Clicking a card opens the task in
  Octipus.
- **Needs E3:** `tasks:read` returns only id, title, notes, status, priority,
  category, due date and creation date today. It has no parent, blockers,
  estimate, role, start, completion or checkout.

Acceptance:
- A blocked chain of three tasks draws as a chain.
- A withheld task (above the package's protection level) is counted, not
  drawn.
- 200 tasks render in under a second.

### P3. Video → notes

Seen in: Hermes `by2kb`.

Purpose: a video link becomes a transcript, an abstract and study notes in
Notes.

| Tool | Effect | What it does |
|---|---|---|
| `video_transcript` | read | The transcript of a video URL, or of a captions file the user supplies |
| `video_notes` | read | Abstract, key points and study notes from a transcript (`model:complete`) |
| `start_video_notes` | write | For a long video: a background run (`agent:run`) that chunks and summarises; returns its id |
| `save_video_notes` | write | Saves the result as a note (`notes:write`) |

Access and setup:
- **Slash command:** `/video <url>`.
- **Transcript source** (a decision when building):
  - a transcript provider's API (its own secret and declared host);
  - or a captions file the user uploads or pastes.

  It never scrapes undocumented site endpoints, and the listing names the
  provider.

Acceptance:
- A 10-minute and a 90-minute video both end as one note.
- A video without captions gives a clear message.

### P4. Composio bridge

Seen in: Hermes `composio-connections`, and Composio's own lists.

Purpose: reach the long tail of SaaS apps through Composio, without one
plugin per app.

| Tool | Effect | What it does |
|---|---|---|
| `composio_find_actions` | read | Search actions by app and intent |
| `composio_connections` | read | The user's connected Composio accounts |
| `composio_run_action` | external | Runs one action; asks first, showing the app, the action and its arguments |

Access and setup:
- **Network:** Composio's API host. **Secret:** the Composio API key.
- **Accounts:** each Octipus user maps to a Composio entity id derived from
  the user id, so users never share accounts.
- **Page:** connect and disconnect accounts through Composio's hosted OAuth
  links, opened in the browser.
- **Disclosure:** action arguments and results pass through Composio.

Acceptance:
- Find, connect and run one read action and one write action.
- A second user does not see the first user's accounts.

### P5. SEO / AEO audit

Seen in: Hermes `canonry`, `hermes-seo`, `digital-marketing-pro`.

Purpose: for business users, audit a site for search engines and for AI
answer engines, monthly.

| Tool | Effect | What it does |
|---|---|---|
| `seo_audit_page` | read | One page: title, meta, headings, structured data, links, readability (`web:read`, `model:complete`) |
| `start_site_audit` | write | A background crawl and audit of up to N pages (`agent:run`); the report goes to Documents |
| `aeo_check` | external | Asks a set of brand questions to the AI providers whose keys the admin set, and counts mentions and cited sources |
| `save_audit` | write | Saves or updates the report (`documents:write`) |

Access and setup:
- **Schedule:** monthly site audit and AEO check, with a comparison to the
  last run.
- **Secrets:** optional provider keys for `aeo_check`, on their declared hosts.
- **v2 (needs E1):** Search Console and GA4 queries are POST requests.

Acceptance:
- A site with known issues gets them reported.
- A second run shows what changed.
- `aeo_check` runs only with keys set.

### P6. Audio studio

Seen in: Hermes `elevenlabs-music`, `elevenlabs-sound-effects` (official),
`fish-audio` (verified).

Purpose: generate music, sound effects and voice-overs.

| Tool | Effect | What it does |
|---|---|---|
| `make_music` | external | A song from a description or lyrics |
| `make_sound_effect` | external | A sound effect from text |
| `make_voiceover` | external | Speech from text with a chosen voice |
| `list_audio` | read | What was generated, with links for the page |

Access and setup:
- **Secrets:** ElevenLabs and Fish Audio keys, on their declared hosts. Every
  call spends credits, hence `external`.
- **Storage:** files in the plugin's data directory, played and downloaded on
  its page.
- **v2 (needs E2):** save them to Documents.
- **Not a speech provider for Octipus voice:** that is core. Octipus already
  accepts any OpenAI-compatible speech server.

Acceptance: each tool produces a playable file; a missing key is named.

### P7. Search and crawl pack

Seen in: Hermes `web-search-plus`, `tavily-plugin`, `brave-search`,
`firecrawl-plugin`.

Purpose: search and crawl tools beyond the core web search (SearXNG and
built-in providers), enabled per provider key.

| Tool | Effect | What it does |
|---|---|---|
| `search_web` | read | Search through the enabled providers (Tavily, Brave, Exa), with provider order and a quality note |
| `extract_page` | read | Structured extraction of one page |
| `map_site` | read | A site's URLs |
| `crawl_site` | external | A crawl job of up to N pages; spends credits, asks first |
| `save_crawl` | write | Saves the crawl as a document |

Access and setup:
- **Secrets:** one key per provider; a provider without a key is hidden.

Acceptance: each enabled provider answers; disabled ones do not appear.

### P8. Apify actors

Seen in: Hermes `apify` (verified).

Purpose: run ready-made scrapers (actors) and use their data.

| Tool | Effect | What it does |
|---|---|---|
| `apify_find_actor` | read | Search actors by task |
| `apify_run_actor` | external | Runs an actor with an input; asks first, showing the actor, input and the price Apify states |
| `apify_dataset` | read | Reads a finished run's dataset |
| `save_dataset` | write | Saves it as CSV or Markdown to Documents, ready for the `data` tool |

Access and setup:
- **Long runs:** the run id is kept in the plugin's store and read in a later
  call.
- **Secret:** the Apify token.

Acceptance: one actor run end to end, with its dataset saved and queried with
the `data` tool.

### P9. Snyk scan

Seen in: Hermes `snyk` (official).

Purpose: dependency scans of a registered repository; findings become to-dos.

| Tool | Effect | What it does |
|---|---|---|
| `snyk_test_repo` | external | Collects dependency manifests read-only (`repos:collect`) and sends them to Snyk's test API |
| `snyk_findings` | read | The last scan's findings by severity |
| `create_fix_tasks` | write | To-dos for the chosen findings (`tasks:write`) |

Access and setup:
- **Secret:** the Snyk token.
- **Disclosure:** manifest files go to Snyk.
- **v2:** code scanning uploads source, so it needs its own disclosure and an
  explicit opt-in per repository.

Acceptance: a repository with a known vulnerable dependency is reported, and
the to-dos link to the finding.

### P10. Spotify

Seen in: Hermes `spotify` (official).

Purpose: playback, queue, search and playlists, for home installs.

| Tool | Effect | What it does |
|---|---|---|
| `now_playing`, `search_music`, `my_playlists` | read | Through the approved connection (GET) |
| `play`, `pause`, `queue_track`, `add_to_playlist` | external | Need E1 (PUT and POST) |

Access and setup:
- **Connection:** the user's own Spotify account through an approved
  connection with OAuth refresh (part of E1 if connections lack it).

Acceptance: read tools work on GET-only grants; control tools appear only
once E1 is available.

### Not plugins: catalog entries and skill packs

- **Hosted MCP servers go into the curated catalog** (ecosystem plan
  [C1/C2](ecosystem-learnings-2026-11.md#c1-oauth-for-remote-mcp-servers)),
  not into plugins:
  - LetsFG (flights and hotels), Patsnap (patents), Meshy and Blender Lab
    (3D);
  - the Tavily, Firecrawl, TinyFish and Apify MCP servers.
- **Skill packs** go through the skill exchange, after a quality review:
  - Obsidian skills;
  - a repository security review (the idea of `hermes-security`);
  - marketing skills, picking the strongest from `digital-marketing-pro`.

## Part 2: Core extensions

### Host API extensions the plugins need

#### E1. Approved connection requests beyond GET, with path templates

Today `connections:read` allows **GET only**, on exact admin-approved paths.

Change:
1. **`connection_grants` gains structured entries:**
   - a method;
   - a path template with typed parameters (`/api/history/period/{timestamp}`,
     `/api/services/{domain}/{service}`, each parameter with a pattern);
   - allowed query parameters;
   - a JSON schema and size cap for a body.

   Exact strings keep working.
2. **A new scope, `connections:write`,** for PUT, POST, PATCH and DELETE:
   - It is usable only from `external` tools.
   - Each call asks the user under the normal approval policy, showing the
     method, the resolved path and the body.
   - Every call is audited.
3. **An admin may mark a POST path as read-only** (Search Console and GA4
   queries); it then counts as `connections:read`.
4. **OAuth refresh** for connections that need it (Spotify), if Connect API
   grants do not do it yet.

Unblocks: P1 history and service calls, P10 control, P5 v2.

#### E2. Binary documents from plugins

Today `documents:write` creates text documents only.

Change: accept a file from the plugin's data directory, or base64 content,
with:
- a MIME allowlist (audio, images, CSV, XLSX, PDF);
- a size cap;
- a protection level.

The document is filed as the user's, created by `plugin:<name>`.

Unblocks: P6 v2, and image or export plugins.

#### E3. Task graph fields in `tasks:read`

Add `parentId`, `blockedBy[]`, `estimate`, the assigned role, `startedAt`,
`completedAt` and the checkout holder with its expiry. Protection filtering is
unchanged.

Unblocks P2, and lets agents reason about blocked chains through plugins.

#### E4. A disclosure line in every listing

Check the marketplace's existing declarations. If they don't cover it, add a
required plain-language disclosure to `marketplace.json`, shown on the
install review screen. It says what data leaves the machine and to which
service, like Hermes catalog entries.

### Core features inspired by Hermes plugins

These touch the agent loop, channels or tool results, so they cannot be
sandboxed plugins.

#### E5. Secretary mode for business channels

Seen in: Hermes Labs `hermes-telegram-business`.

A per-chat or per-channel setting **"draft only"**:
1. A customer's message arrives.
2. The agent drafts a reply.
3. The owner gets the draft in the app and in their linked chat, with
   **Send**, **Edit** and **Discard**.
4. Only Send delivers it.

Details:
- An unanswered draft expires after a set time.
- Nothing is ever sent automatically.
- Every decision is audited.

Starts with Telegram Business and WhatsApp. Fits the
[business OS](business-os.md).

Effort: medium.

#### E6. Compact terminal output before the model reads it

Seen in: Hermes `tokenjuice`.

For successful shell and test runs:
- collapse progress lines and passing-test lists, and de-duplicate repeated
  lines;
- keep errors and the tail verbatim;
- store the full output as an artifact the agent can expand on request.

Measure first on the eval suites (tokens saved, task success unchanged), then
turn it on by default.

Effort: low–medium.

#### E7. Signed, offline-verifiable tool-call receipts

Seen in: Hermes `tracekit`.

Per run, each tool call's permission decision, an argument digest and a
result digest are chained and signed. `octi audit verify <run>` checks a run
offline. Builds on the audit log; part of the enterprise track.

Effort: medium.

#### E8. Record a browser workflow, replay it as a skill

Seen in: Hermes Labs `workflow-record`.

The browser extension records clicks, field values and navigation once, with
password fields redacted. Skill distillation turns the recording into a skill
that replays it with the browser tools, asking before every submit.

Effort: medium.

#### E9. A Langfuse recipe

Seen in: Hermes `langfuse` (official), the most-mentioned plugin on the web.

Docs only: an OBSERVABILITY.md section exporting Octipus's OTLP traces to
Langfuse (endpoint and auth header), verified against a Langfuse container.

Effort: low.

#### E10. Import coding-agent history

Seen in: Hermes `deja-memory`.

An opt-in step of the setup import (ecosystem plan G3): index the local Claude
Code and Codex transcripts into the knowledge base, local only, with a
protection level and a clear list of what was read.

Effort: medium.

#### E11. Live task status in linked chats

Seen in: Hermes `kanban-stream`, `kanban-task-threads`.

For a long task, one message in the linked chat is edited in place:
- progress, the current step and elapsed time;
- then the final state.

It replaces a stream of separate notifications.

Effort: medium.

## Order

1. **Plugins that need nothing new from core:** P3, P7, P8, P6 v1, P4, P9, P5
   v1. Meanwhile E9 (docs).
2. **E3, then P2.**
3. **E1, then P1 and P10, then P5 v2.**
4. **E2, then P6 v2.**
5. **Core features:** E6 (measure first), E5, E11, E8, E7, E10 with G3.

Each plugin goes through the build steps above and the store's pull-request
gate.

## Not doing

- **Memory providers.** They are 17 of the Hermes top 50, but Octipus memory
  is core and sandboxed plugins cannot replace it.
- **Phone control, crypto payments, mesh VPNs, anti-detection browsers:** the
  risk to the user's devices, money and the sites' terms is too high.
- **Model providers that run on consumer subscriptions** (Hermes
  `claude-subscription-directsdk`): they conflict with the Claude login rule
  ([ecosystem F5](ecosystem-learnings-2026-11.md#f5-a-claude-subscription-login-serves-only-its-owner)).
- **Desktop themes and widgets specific to Hermes.**

## Open questions

1. Can store plugins start before the Rust port? They only use the plugin
   contract, and would be re-tested on the Rust host before publishing.
2. P3: which transcript provider, or captions files only?
3. P5: which AI providers does `aeo_check` ask by default?

## Appendix: the Hermes top 50

**How it was ranked.** No install counts exist. The ranking uses:
- GitHub stars of each plugin's repository, found for 2,508 of 2,543
  repositories, with a repository of several plugins counted once;
- the catalog tier: 21 official, 15 verified, the rest community;
- web mentions: hermesatlas.com and two vendor-written "best plugins" lists.

Stars favour vendor repositories, so they are a weak proxy for use.

**What stands out:**
- **17 of the top 50 are memory providers.** Hermes's core memory is small and
  has no vector recall.
- **Many entries are only an MCP server URL plus skills.**
- **The popular ones that change the agent loop** (output compaction,
  tool-call policy, context engines, model providers) are core ideas for
  Octipus, not plugins.

| # | Plugin | ★ | Licence | What it does | For Octipus |
|---|---|---|---|---|---|
| 1 | mem0 | 69,616 | Apache-2.0 | Fact-extraction memory provider | Skip (core memory) |
| 2 | hindsight | 64,092 | MIT | Knowledge-graph memory | Skip |
| 3 | obsidian (verified) | 54,804 | MIT | Official Obsidian skills | Skill pack (Obsidian vault is core) |
| 4 | openviking | 42,999 | AGPL-3.0 | Memory server | Skip |
| 5 | cognee | 33,703 | Apache-2.0 | Sessions → knowledge graph | Skip |
| 6 | agentmemory | 30,665 | Apache-2.0 | Memory server | Skip |
| 7 | honcho | 8,327 | AGPL-3.0 | User and peer modelling memory | Skip |
| 8 | phone-harness | 6,391 | MIT | Drives a real phone, runs model-written Python | Skip |
| 9 | omh | 6,183 | MIT | Workflow skills, routing, DAG runner | Core (roles, pipelines) |
| 10 | autorag | 6,085 | Apache-2.0 | Local hybrid search over files and archives | Core (knowledge base) |
| 11 | nvidia-skills | 4,201 | Apache-2.0 | NVIDIA skill finder | Skill registry |
| 12 | reme | 3,865 | Apache-2.0 | File-native memory | Skip |
| 13 | mnemosyne | 3,718 | MIT | SQLite memory | Skip |
| 14 | sem-weave | 3,468 | Apache-2.0 | Code entity diffs | Skip |
| 15 | memanto | 2,424 | Apache-2.0 | Cloud memory | Skip |
| 16 | letsfg | 2,308 | — | Flights and hotels, hosted MCP | Catalog |
| 17 | hermes-browser-extension | 1,892 | MIT | Browser extension bridge | Core |
| 18 | pay / pay-cli (verified) | 1,810 | MIT | Stablecoin pay-per-request | Skip |
| 19 | deja-memory | 1,695 | MIT | Memory from local coding-agent transcripts | E10 |
| 20 | nostr-vpn | 1,258 | MIT | Mesh VPN | Skip |
| 21 | unbrowse | 951 | Apache-2.0 | Websites as APIs, hosted | Skip |
| 22 | tracekit | 933 | MIT | Tool-call policy and signed run log | E7 |
| 23 | inline-platform | 915 | AGPL-3.0 | Inline chat channel | Skip |
| 24 | hermes-official-plugins (21) | 835 | MIT | Official set: homeassistant, spotify, elevenlabs, snyk, langfuse… | P1, P6, P9, P10, E9; others core or skip |
| 25 | hermes-visual-memory | 761 | MIT | Camera desk memory | Skip |
| 26 | memoria | 631 | Apache-2.0 | Cloud memory | Skip |
| 27 | gadget | 596 | MIT | ESP32 voice devices as a channel | Skip |
| 28 | junie-acp | 580 | — | JetBrains Junie over ACP | Ecosystem F3 |
| 29 | print3d | 576 | MIT | Idea → sliced 3D print project | Skip |
| 30 | hermes-lcm-x | 556 | MIT | Lossless context store | Skip |
| 31 | tokenjuice | 556 | MIT | Compacts terminal output | E6 |
| 32 | claudexor | 530 | MIT | Delegate to other coding agents | Core (CLI agents) |
| 33 | compartment | 472 | Apache-2.0 | Encrypted offline memory | Skip |
| 34 | web-search-plus | 452 | MIT | Multi-provider search | P7 |
| 35 | superlocalmemory | 293 | AGPL-3.0 | Local memory | Skip |
| 36 | kinocut | 290 | Apache-2.0 | Video editing with FFmpeg | Later |
| 37 | fish-audio (verified) | 270 | Apache-2.0 | TTS/STT, voice cloning | P6 |
| 38 | plan-mode | 258 | MIT | Read-only plan mode with approval | Core |
| 39 | atomicmail | 256 | MIT | The agent's own e-mail address | Core (inbound e-mail) |
| 40 | canonry | 219 | MIT | AEO, SEO, Search Console | P5 |
| 41 | hermes-teammates | 213 | MIT | Fixed specialist team | Core (roles) |
| 42 | hermes-talk | 208 | MIT | Realtime voice | Core |
| 43 | mnemos | 198 | Apache-2.0 | Fading agent memories | Skip |
| 44 | hermes-labs-plugins (6) | 188 | MIT | telegram-business, workflow-record, inbox, patsnap… | E5, E8; catalog; core |
| 45 | hermes-speech | 182 | MIT | Guided TTS/STT setup | Core |
| 46 | construct | 181 | Apache-2.0 | Editable 3D objects | Skip |
| 47 | hermes-whatsapp-voice | 170 | MIT | WhatsApp voice calls | Skip |
| 48 | by2kb | 158 | MIT | Video → transcript and study notes | P3 |
| 49 | membase-ai | 144 | MIT | Shared cross-AI memory | Skip |
| 50 | openinvest | 144 | MIT | Investment committee skills | Role pack, low priority |

Named on the web outside the top 50:
- **langfuse** (E9);
- **composio-connections** (P4);
- **tavily-plugin**, **firecrawl-plugin**, **tinyfish** (catalog and P7);
- **apify** (P8);
- the **kanban** view plugins (P2);
- **kanban-stream** (E11);
- **digital-marketing-pro** (skill pack).
