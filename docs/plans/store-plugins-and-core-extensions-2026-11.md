# Store plugins and core extensions from the Hermes plugin catalog (2026-11)

Date: 2026-11-29, updated 2026-12-23

**Status:** next in line now that the Rust backend is on `main` (PR #634).
Checked against `main` at `095edf6` on 2026-12-23: **no item is started**.
Only `runtime: wasm` manifest support (#626) arrived meanwhile.

**What the port changed for this plan:**
- **Plugins are Rust crates compiled to WebAssembly** (`wasm32-wasip2`) and run
  under Wasmtime. The examples are `rust/plugins/reader` and
  `rust/plugins/research`; the top-level `plugins/` folder keeps their Node
  versions as the test reference.
- **The CLI is `octipus plugin …`.**
- **The plugin store cannot run on the Rust host yet**
  ([P0](#p0-bring-the-plugin-store-onto-the-rust-host)). Its tooling now
  runs on the Rust CLI and accepts WASM (store #12); the three listed plugins
  are ported to WebAssembly on a branch of the store (2026-12-23) and wait for
  review, signing and publishing.
- **Video → notes moved to core** ([E13](#e13-video-and-podcast-notes)) for
  local files, direct media links and podcast feeds: plugins cannot
  transcribe, and core already does. Video platforms such as YouTube stay out
  of core (decided 2026-12-23). An optional store plugin can bring their
  transcripts ([P3](#p3-video-platform-transcripts-optional)).
- **The SEO/AEO audit is parked as a possible plugin**
  ([P5](#p5-seo--aeo-audit-parked)), decided 2026-12-23.
- **OTLP tracing was lost in the port and is restored**
  ([E14](#e14-restore-opentelemetry-export)), so the Langfuse recipe (E9) can
  go ahead.

Host API references point to `rust/crates/octipus-api/src/routes/plugin_host.rs`
and `routes/plugin_host/*.rs`; the contract is [PLUGIN-PACKAGES.md](../PLUGIN-PACKAGES.md).

**Research basis:** the Hermes Agent plugin catalog
(`NousResearch/hermes-agent/plugin-catalog`, commit `29bbd2d9`, 2026-11-28,
2,685 entries), ranked by repository stars, catalog tier and web mentions. The
summary and the top 50 are in the [appendix](#appendix-the-hermes-top-50).

The plan has two parts:

1. **Store plugins:** plugins to build on the Octipus side, then publish to the
   plugin store (`PatriceA/octipus-plugins`).
2. **Core extensions:** host API additions those plugins need, and features
   inspired by Hermes plugins that only core can do, because they touch the
   agent loop, channels, tool results or the media pipeline.

## How a store plugin is built (Rust backend)

1. **Scaffold:** `octipus plugin new <name>` generates a crate from the SDK
   template (`rust/crates/octipus-plugin-sdk/template`, `runtime: "wasm"`).
   Follow `rust/plugins/reader` (work inside one call) and
   `rust/plugins/research` (background work through `agent:run`).
2. **Build and test:**
   - `octipus plugin build --check` builds `wasm32-wasip2` reproducibly.
   - `octipus plugin test` runs its tests.
   - `octipus plugin permissions` shows what an admin will approve; keep it
     minimal.
3. **Validate.** `octipus plugin validate` checks only the name, version,
   runtime, entry and file tree, not the host scopes or contributions. The real
   check is an install.
4. **Install and test locally:**
   - Pack it with `octipus plugin pack`.
   - Install it unsigned (allowed while `plugins.requireSignature` is off, the
     default) through **Admin → Plugin packages**, or
     `POST /api/plugin-packages {"path": …}`.
   - Run the acceptance list in its section below.
5. **Submit** a pull request to the store repository, once P0 is done.

What a WASM plugin can and cannot do (`rust/crates/octipus-plugins/src/wasm.rs`):

| | |
|---|---|
| Network | No sockets, no DNS. Outbound HTTP only through `wasi:http`: to the host API and to declared **public** hosts, pinned to the vetted address. Private and LAN addresses are refused |
| LAN services | Only through an approved connection (`connections:read`) whose network policy is `operator`, the way `llama-monitor` reaches local engines |
| State | A fresh instance per MCP exchange, with no warm state. The package directory is mounted read-only at `/plugin` and its data directory read-write at `/data`; the per-user store (`store:read`/`store:write`) holds 64 KiB per value and 10,000 entries |
| Limits | 2 minutes, 256 MB memory, about 30 s of compute, 16 MB output per exchange; the host token lives 30 s, so longer work goes through `agent:run` or a stored run id |
| Settings and secrets | As environment variables |
| Pages, schedules | Allowed. No route serves the data directory to a page |

Host scopes the plugins rely on, as implemented in Rust:

| Scope | Behaviour today |
|---|---|
| `connections:read` | GET only, on exact connection + path pairs from the `connection_grants` setting; 10 s, 1 MiB |
| `tasks:read` | The user's own tasks with id, title, notes, status, priority, category, due date and creation date, plus a `withheld` count. No parent, blockers, estimate or assignee, although the columns exist (`migrations/0093_task_structure.sql`) |
| `documents:write` | Create and update; `text/markdown` or `text/plain` only, up to 500,000 characters |
| `notify` | Stores a notification row only: no live push, no channel delivery |
| `web:read` | HTML or XML pages; 5 MB raw, 100k characters out, 15 s |
| `agent:run` | Up to 2 runs in flight, 100k characters of output |
| `repos:collect`, `model:complete`, `notes:write`, `mail:*`, `calendar:*`, `store:*` | As documented |

Rules for every plugin in this plan:
- **The narrowest true effect for each tool.** `read` changes nothing,
  `write` changes Octipus data, `external` acts outside Octipus or spends
  money, and asks first.
- **No self-updating code.**
- **The listing says what leaves the machine and to whom** (E4).
- **Rebuilt from scratch:** no code is copied from Hermes plugins, several of
  which are AGPL.
- **A vendor's API key** is the plugin's own secret, set by an admin. A user's
  own account goes through an approved connection, never into plugin settings.

## Part 1: Store plugins

| # | Plugin | Needs from core | Effort |
|---|---|---|---|
| P0 | Bring the plugin store onto the Rust host | — (tooling done; the three plugins are ported, not yet published) | Medium |
| P1 | Home Assistant | E1, E12 | Medium |
| P2 | Board views | E3 | Low |
| P3 | Video platform transcripts (optional) | E13 for the notes | Low–medium |
| P4 | Composio bridge | — | Medium |
| P5 | SEO / AEO audit | parked: a possible plugin later | — |
| P6 | Audio studio | — (v2: E2) | Low |
| P7 | Search and crawl pack | — | Low–medium |
| P8 | Apify actors | — (real CSV files: E2) | Low–medium |
| P9 | Snyk scan | — | Medium |
| P10 | Spotify | E1 | Medium |

### P0. Bring the plugin store onto the Rust host

**Status (store repository checked at `c621fb9`, 2026-12-23):** the tooling
is ported. The three plugins are ported to WebAssembly on a branch and wait for
review, signing and publishing.

Done, in store #11 and #12:
- **The tooling.** The store tool runs only the Rust `octipus plugin` CLI
  (`$OCTIPUS_CLI`, or the binary built at `OCTIPUS_REF`). The tsx path and
  `scripts/` are gone.
- **The pin.** `OCTIPUS_REF` is `6a4706b` (Octipus #642, after the port), for
  `sign-keys` and `pack --prebuilt`.
- **CI** builds `octipus` with the `wasm32-wasip2` toolchain.
- **WASM plugins are accepted.** Tests, builds and packs run `octipus plugin
  build --check` (a sandboxed, offline rebuild that must be byte-identical),
  then `pack --prebuilt`. `tests/wasm_e2e.rs` takes a WASM fixture from
  submission to the signed index.
- **A Rust starting point:** `plugins/_template-rust`.
- **A local build** for checks is running (2026-12-23).

Still open:
1. **Port the three plugins to WASM.** `llama-monitor`, `release-reconcile`
   and `text-toolkit` still start with `node server.mjs`, so they cannot run
   on a Node-free host (D14). `llama-monitor` keeps its approved connection.
2. **Retire the Node `plugins/_template`,** in favour of `_template-rust`.

Acceptance: all three plugins install and run on a Node-free Rust host, and
the store's gate passes for each.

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
- **Connection.** Home Assistant usually runs on the LAN. It is reached
  through an approved connection with the `operator` network policy and the
  long-lived access token in the vault.
- **Schedule:** every 5 minutes, polls the watched entities and keeps the last
  states in the store. A configured change raises an alert, which reaches the
  user only once E12 makes `notify` deliver.
- **Page:** rooms and devices with their states (protection level 1).
- **Settings:** watched entities; allowed services, empty by default. Locks,
  alarms, covers and garage doors are never suggested by default.

Needs E1:
- `ha_history` needs a timestamp in the path, which an exact-path grant
  cannot hold.
- `ha_call_service` is a POST.

A v1 can ship `ha_states` and the page without E1.

Acceptance:
- Against the Home Assistant demo container: states listed, a light switched
  after approval, a refused service, an alert delivered.
- No request leaves for any origin but the connection's.

### P2. Board views

Seen in: Hermes `kanban-gantt`, `kanban-graph`, `kanban-live-gantt`.

Purpose: the To-dos board as a timeline and as a dependency graph.

| Tool | Effect | What it does |
|---|---|---|
| `board_snapshot` | read | The user's tasks with their graph fields, for the pages and for agents ("what blocks the release?") |

Access and setup:
- **Host scopes:** `tasks:read`. No network.
- **Pages:** *Timeline* and *Graph*; clicking a card opens the task in
  Octipus.
- **Needs E3:** the task graph fields in `tasks:read`.

Acceptance:
- A blocked chain of three tasks draws as a chain.
- A withheld task is counted, not drawn.
- 200 tasks render in under a second.

### P3. Video platform transcripts (optional)

Decided 2026-12-23: core does not download from video platforms such as
YouTube. The terms of those platforms forbid downloading, and their official
APIs do not hand out other people's captions. A user who wants it installs
this plugin; the core part, notes from a transcript, is
[E13](#e13-video-and-podcast-notes).

Purpose: get a video's transcript from a platform link and save it, so core
can turn it into notes.

| Tool | Effect | What it does |
|---|---|---|
| `video_transcript` | external | The timestamped transcript of a video link, from a transcript provider's API; it sends the link to that provider |
| `save_transcript` | write | Saves it as a Markdown document with timestamps and the source link (`documents:write`), for E13's notes |

Access and setup:
- **How it gets the transcript.** A WASM plugin cannot run a downloader:
  there are no subprocesses and no sockets. So it calls a transcript
  provider's public API, which is its declared host. The provider's key is the
  plugin's secret, set by an admin.
- **Which provider** is chosen when the plugin is built.
- **Disclosure and information bubble:**
  - the video link goes to the provider;
  - whether the provider's access fits the platform's terms is between the
    provider, the platform and the user;
  - the listing quotes the platform's terms, as for subscription logins
    (ecosystem F7).
- **Not done here:** downloading the video or its audio. A plugin that did
  would need the external `package` runtime with the OS sandbox, which is a
  store decision, not part of this plan.

Acceptance:
- A link with captions gives a timestamped transcript document, and E13 turns
  it into a note.
- A link without captions, or with an unsupported platform, gives a clear
  message.
- No request leaves for any host but the provider's.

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
- **Network:** Composio's public API host. **Secret:** the Composio API key.
- **Accounts:** each Octipus user maps to a Composio entity id derived from
  the user id, so accounts are never shared between users.
- **Page:** connect and disconnect accounts through Composio's hosted OAuth
  links, opened in the browser.
- **Disclosure:** action arguments and results pass through Composio.

Acceptance:
- Find, connect and run one read action and one write action.
- A second user does not see the first user's accounts.

### P5. SEO / AEO audit (parked)

Decided 2026-12-23: parked. If it is built, it is a store plugin, not core.

**What it is.**
- **SEO** (search engine optimisation): how well a website is found in
  Google, through titles and descriptions, page structure, structured data,
  speed, mobile layout, broken links and, for local businesses, the Google
  Business Profile and reviews.
- **AEO / GEO** (answer or generative engine optimisation): whether AI
  assistants (ChatGPT, Perplexity, Gemini, Google's AI Overviews) mention and
  cite a business when people ask them questions. Tracking tools ask a fixed
  set of customer questions regularly and count mentions, citations and
  which sources the answers cite.

**Why it is parked.**
- **It serves marketing, which no Octipus user has asked for yet.**
- **The AI-visibility numbers are rough.** Answers vary from run to run, and
  answers through an API differ from what a consumer app with browsing and
  personalisation shows.
- **The metrics are vendor-defined** and not standardised.

**If a business user asks** (for example under the [business OS](business-os.md)),
the useful minimum is a monthly **visibility check** of the user's own
business:
1. A website check with `web:read`: titles, descriptions, structure, broken
   links, the local business details.
2. An AI-visibility check: ten customer questions the owner writes ("ambulant
   care in <city>"), asked to the providers whose keys an admin set, with web
   search on. It records whether the business is mentioned or cited, and the
   trend.
3. A report to Documents, and to-dos for the fixes.

Search Console and GA4 would need E1, since their queries are POST requests.

### P6. Audio studio

Seen in: Hermes `elevenlabs-music`, `elevenlabs-sound-effects` (official),
`fish-audio` (verified).

Purpose: generate music, sound effects and voice-overs.

| Tool | Effect | What it does |
|---|---|---|
| `make_music` | external | A song from a description or lyrics |
| `make_sound_effect` | external | A sound effect from text |
| `make_voiceover` | external | Speech from text with a chosen voice |
| `list_audio`, `get_audio` | read | What was generated; one file as base64 for the page |

Access and setup:
- **Secrets:** ElevenLabs and Fish Audio keys, on their declared hosts. Every
  call spends credits, hence `external`.
- **v1 storage:** files in `/data`. The page plays one through its own
  `get_audio` tool (base64, within the 16 MB output cap), because no route
  serves data files to pages.
- **v2 (needs E2):** saved to Documents.
- **Not a speech provider for Octipus voice:** that is core, and Octipus
  already accepts any OpenAI-compatible speech server.

Acceptance: each tool produces a playable file; a missing key is named.

### P7. Search and crawl pack

Seen in: Hermes `web-search-plus`, `tavily-plugin`, `brave-search`,
`firecrawl-plugin`.

Purpose: search and crawl tools beyond the core web search, enabled per
provider key.

| Tool | Effect | What it does |
|---|---|---|
| `search_web` | read | Search through the enabled providers (Tavily, Brave, Exa), with provider order and a quality note |
| `extract_page` | read | Structured extraction of one page |
| `map_site` | read | A site's URLs |
| `crawl_site` | external | A crawl job of up to N pages; spends credits, asks first; a long one keeps its job id in the store |
| `save_crawl` | write | Saves the crawl as a Markdown document |

Secrets: one key per provider; a provider without a key is hidden.

Acceptance: each enabled provider answers; disabled ones do not appear.

### P8. Apify actors

Seen in: Hermes `apify` (verified).

Purpose: run ready-made scrapers (actors) and use their data.

| Tool | Effect | What it does |
|---|---|---|
| `apify_find_actor` | read | Search actors by task |
| `apify_run_actor` | external | Runs an actor with an input; asks first, showing the actor, input and the price Apify states |
| `apify_dataset` | read | Reads a finished run's dataset |
| `save_dataset` | write | Saves it to Documents as Markdown or CSV text (`text/plain`) |

Access and setup:
- **Long runs:** the run id is kept in the store and read in a later call.
- **Secret:** the Apify token.
- **A real `.csv` file** for the `data` tool needs E2.

Acceptance: one actor run end to end, with its dataset saved.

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

Connection: the user's own Spotify account through an approved connection
with OAuth refresh (part of E1 if connections lack it).

Acceptance: read tools work on GET-only grants; control tools appear only
once E1 is available.

### Not plugins: catalog entries and skill packs

- **Hosted MCP servers go into the curated catalog** (ecosystem plan
  [C1/C2](ecosystem-learnings-2026-11.md#c1-oauth-for-remote-mcp-servers)):
  LetsFG, Patsnap, Meshy, Blender Lab, and the Tavily, Firecrawl, TinyFish and
  Apify MCP servers.
- **Skill packs** go through the skill exchange, after a quality review:
  Obsidian skills, a repository security review, marketing skills.

## Part 2: Core extensions

None is implemented (checked 2026-12-23).

### Host API extensions the plugins need

#### E1. Approved connection requests beyond GET, with path templates

Today `connections:read` allows GET only, on exact admin-approved paths
(`credential_connections.rs:1498`, `connections.rs:34,239`).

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
4. **OAuth refresh** for connections that need it (Spotify), if they lack it.

Unblocks: P1 history and service calls, and P10 control.

#### E2. Binary documents and data files for plugins

Today `documents:write` accepts `text/markdown` and `text/plain` only
(`plugin_host/validate.rs:107-117`), and no route serves a plugin's data
files to its pages.

Change:
1. `documents:write` accepts a file from `/data` or base64 content, with a
   MIME allowlist (audio, images, CSV, XLSX, PDF), a size cap and a
   protection level.
2. Pages may read their own package's data files through a host route bound
   to the package and the user.

Unblocks: P6 v2, real CSV files from P8, and image or export plugins.

#### E3. Task graph fields in `tasks:read`

Add `parentId`, `blockedBy[]`, `estimate`, the assigned role, `startedAt`,
`completedAt` and the checkout holder with its expiry. The columns exist
(`migrations/0093_task_structure.sql`); the handler is
`plugin_host/tasks.rs:180-208`. Protection filtering is unchanged.

Unblocks P2.

#### E4. A disclosure line in every listing

The store's `marketplace.schema.json` requires title, summary, category,
license and author, and nothing on data flows. Add a required plain-language
disclosure (what leaves the machine, to which service), shown on the install
review screen.

#### E12. `notify` reaches the user

Today `notify` stores a notification row only (`plugin_host/handlers.rs:214-217`).
It should go through the regular notification service: the bell, live in open
tabs, and linked chats when the user enabled chat notices, with quiet hours
respected.

Unblocks P1 alerts, and any plugin schedule that reports.

### Core features inspired by Hermes plugins

These touch the agent loop, channels, tool results or the media pipeline, so
they cannot be sandboxed plugins.

#### E5. Secretary mode for business channels

Seen in: Hermes Labs `hermes-telegram-business`.

A per-chat or per-channel setting, **"draft only"**:
1. A customer's message arrives.
2. The agent drafts a reply.
3. The owner gets the draft in the app and in their linked chat, with Send,
   Edit and Discard.
4. Only Send delivers it.

Drafts expire after a set time, nothing is sent automatically, and every
decision is audited. It starts with Telegram Business and WhatsApp, and fits
the [business OS](business-os.md).

Effort: medium.

#### E6. Compact terminal output before the model reads it

Seen in: Hermes `tokenjuice`.

Today there is only context-level trimming
(`octipus-agent/src/compaction.rs:23`, `TOOL_OUTPUT_COMPACTION_FILL`) and a
1 MB shell output cap (`shell/exec.rs:36`).

For successful shell and test runs:
- collapse progress lines and passing-test lists;
- keep errors and the tail verbatim;
- store the full output as an artifact the agent can expand.

Measure on the eval suites first.

Effort: low–medium.

#### E7. Signed, offline-verifiable tool-call receipts

Seen in: Hermes `tracekit`.

Per run, each tool call's permission decision, an argument digest and a
result digest are chained and signed; `octipus audit verify <run>` checks a
run offline. It builds on the audit log and belongs to the enterprise track.

Effort: medium.

#### E8. Record a browser workflow, replay it as a skill

Seen in: Hermes Labs `workflow-record`.

1. The browser extension records clicks, field values and navigation once,
   with password fields redacted.
2. Skill distillation turns the recording into a skill that replays it with
   the browser tools, asking before every submit.

Effort: medium.

#### E9. A Langfuse recipe (after E14)

Seen in: Hermes `langfuse`, the most-mentioned plugin on the web.

An OBSERVABILITY.md section that exports Octipus traces to Langfuse (endpoint
and auth header), verified against a Langfuse container. E14 is done: the Rust
backend exports OTLP again.

Effort: low.

#### E10. Import coding-agent history

Seen in: Hermes `deja-memory`.

An opt-in step of the setup import (ecosystem plan G3). It indexes the local
Claude Code and Codex transcripts into the knowledge base:
- local only;
- with a protection level;
- with a clear list of what was read.

Effort: medium.

#### E11. Live task status in linked chats

Seen in: Hermes `kanban-stream`, `kanban-task-threads`.

For a long task, one message in the linked chat is edited in place, showing
progress, the current step, elapsed time and the final state. Nothing in the
channels edits a sent message today.

Effort: medium.

#### E13. Video and podcast notes

Replaces P3. Seen in: Hermes `by2kb`.

**What exists.** The `audio` tool's `transcribe_audio` already takes audio
**and video** files. It converts them with ffmpeg into ten-minute 16 kHz
parts and transcribes them in order through the Transcription lane, within
the session's protection level, with the cost recorded per audio minute
([MEDIA.md](../MEDIA.md)). The engines ([VOICE.md](../VOICE.md)):

| Engine | Where | Notes |
|---|---|---|
| faster-whisper (`large-v3-turbo`, `distil-large-v3`, `small`…) | Local | GPU through CUDA only (CTranslate2); on CPU, large models run several times slower than the recording, so use `small` or `distil` there |
| whisper.cpp | Local | No Python; GPU builds beyond CUDA exist (HIP, Vulkan). Check for an AMD GPU such as the MI50 |
| Voxtral, OpenAI `gpt-4o-transcribe` | Cloud | Fast, cost per minute; the audio leaves the machine |
| Any OpenAI-compatible speech server | Local or hosted | Speaches, vLLM, LocalAI, Groq… |

Whisper-family models transcribe clear speech in many languages well. They do
not tell speakers apart. One rough, unverified estimate for large-v3: about
7 minutes of compute per hour of audio on a high-end NVIDIA GPU, and over two
hours on a CPU. Measure on the target machine.

**What is missing:**

1. **Getting the media from a link.** A `fetch_media(url)` tool:
   - Direct media URLs and podcast feeds: RSS and Atom enclosures are MP3
     files published to be downloaded.
   - It checks size, content type and duration, and goes through the SSRF
     guard.
   - It saves the media in the workspace for `transcribe_audio`.
2. **Video platforms such as YouTube are not in core** (decided
   2026-12-23):
   - The official YouTube Data API cannot fetch captions of other people's
     videos: `captions.download` needs edit permission on the video.
   - YouTube's terms forbid downloading content unless YouTube offers it.
   - Core has no downloader. A platform link gets a message pointing to the
     optional plugin (P3), which saves a transcript document.
3. **From transcript to notes.** A `video-notes` skill and a background run
   for long media. Input is a transcribed file, or a transcript document such
   as P3's:
   - a transcript document with timestamps;
   - a note with an abstract, chapters with timestamps, key points, and
     optional action items as to-dos;
   - long transcripts summarised in parts, then merged.
4. **Entry points:**
   - `/video <url or file>` in chat;
   - a file or a voice or video note dropped into a channel;
   - a podcast feed as a schedule (new episode → notes).

Acceptance:
- A 10-minute and a 90-minute local video each end as one note with a
  timestamped transcript.
- A podcast feed's newest episode becomes notes on a schedule.
- A YouTube link without P3 gives a clear message that names the plugin.
- A transcript document from P3 becomes the same kind of note.
- Protection levels follow the source.

Effort: medium.

#### E14. Restore OpenTelemetry export

**Done (2026-12-25).** Node 0.8.0 exported OTLP traces
(`docs/OBSERVABILITY.md` at `v0.8.0`, "Tracing (OpenTelemetry)"); the Rust
port had lost them. Now:

1. The spans are `tracing` spans on their own target, built by typed
   constructors in `octipus-core/src/telemetry.rs` against Node's closed
   attribute list, and exported over OTLP/HTTP JSON by
   `octipus-api/src/telemetry.rs` under the same `OTEL_*` and
   `OCTIPUS_TRACE_*` settings. The log layers never see them.
2. The docs section is back, written for the Rust code.
3. Tests: the settings parser; one request through every span kind with
   marked content (names, kinds, parents, attribute list, inbound and
   outbound propagation, nothing marked in a span); and a real export to a
   local collector, with a bounded shutdown when the collector never answers.

Not ported: `octipus.llm.request_type`, which the Rust model request does not
carry.

## Order

1. **P0** (the store on the Rust host) and **E14** (OTLP, a port regression;
   done).
2. **Plugins that need nothing new from core:** P7, P8, P6 v1, P4, P9.
3. **E13** (video and podcast notes) and **E12** (`notify` delivers), then
   P3 (video platform transcripts).
4. **E3, then P2.**
5. **E1, then P1 and P10.**
6. **E2, then P6 v2.**
7. **Core features:** E9 after E14, E6 (measure first), E5, E11, E8, E7, E10
   with G3.

P5 stays parked; if wanted, it becomes a store plugin.

## Not doing

- **Memory providers.** They are 17 of the Hermes top 50, but Octipus memory
  is core and plugins cannot replace it.
- **Phone control, crypto payments, mesh VPNs, anti-detection browsers.**
- **Model providers that run on consumer subscriptions**
  ([ecosystem F5](ecosystem-learnings-2026-11.md#f5-one-subscription-login-used-by-several-people-warn-dont-block)).
- **Desktop themes and widgets specific to Hermes.**

## Open questions

1. **E13:** which transcription engine is the default on the target hardware?
   Measure faster-whisper and whisper.cpp on it.
2. **P3:** which transcript provider?

Decided 2026-12-23:
- **No video-platform downloader in core;** an optional plugin instead (P3).
- **SEO/AEO stays parked,** as a possible plugin (P5).
- **The store tooling port (P0) is merged** (store #12); the plugins follow.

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
| 40 | canonry | 219 | MIT | AEO, SEO, Search Console | P5 (parked) |
| 41 | hermes-teammates | 213 | MIT | Fixed specialist team | Core (roles) |
| 42 | hermes-talk | 208 | MIT | Realtime voice | Core |
| 43 | mnemos | 198 | Apache-2.0 | Fading agent memories | Skip |
| 44 | hermes-labs-plugins (6) | 188 | MIT | telegram-business, workflow-record, inbox, patsnap… | E5, E8; catalog; core |
| 45 | hermes-speech | 182 | MIT | Guided TTS/STT setup | Core |
| 46 | construct | 181 | Apache-2.0 | Editable 3D objects | Skip |
| 47 | hermes-whatsapp-voice | 170 | MIT | WhatsApp voice calls | Skip |
| 48 | by2kb | 158 | MIT | Video → transcript and study notes | E13 (core) and P3 (plugin) |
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
