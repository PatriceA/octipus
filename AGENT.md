# AGENT.md

Guidance for AI coding agents (Claude Code, Cursor, Codex, etc.) working in
this repo. This is the canonical agent-instructions file (the `AGENT.md`
convention) — committed so it travels with the codebase, no per-machine setup.
It replaces the former `CLAUDE.md`; put agent guidance here going forward.
Note: Claude Code auto-loads `CLAUDE.md`, not `AGENT.md` — to auto-inject this
file there, add a one-line `CLAUDE.md` containing `@AGENT.md`.

> Read [DESIGN.md](./DESIGN.md) and [CONTRIBUTING.md](./CONTRIBUTING.md) before
> making non-trivial changes. The principles in those documents override
> anything ambiguous here.

---

## What this repo is

**Octipus** — an open-source, self-hosted AI platform. One root agent answers
the user with its own tools and delegates to a swarm of specialist agents when a
task needs one (3-level: root → Agent → Subagent), all using typed tools, skills,
and roles. There is no separate "root agent" that only routes: the root runs
as the `general` role marked `AgentContext.root` (see `ROOT_ROLE`), and the
routing hop that used to sit in front of it was deleted in Phase 9 of
`docs/plans/rebuild-execution-plan.md`. Multi-channel
(Telegram / Slack / Teams / WhatsApp / Web / TUI / Voice / MCP), multi-provider
(Ollama, OpenAI, Anthropic, Gemini, OpenRouter, …), Postgres + pgvector backed
with a PGlite embedded mode.

Architecture in one line:
`Channels → Gateway (WS) → Root agent → (spawn_child) Agents → Tools/Skills/Roles → Models → DB`

## Stack

- **Runtime:** Node 24.22.1 or newer end-to-end (server, tests, scripts, TUI, web build).
  `npm run build` bundles `dist/index.js`; `npm start` runs that artifact, not
  the source.
- **Backend:** Hono + `ws` behind the application in `src/api/http/` (which
  keeps the route surface the routes were written against), Drizzle ORM,
  Postgres + pgvector (PGlite in embedded mode). Cache, queue and pub/sub are
  Postgres too — `kv_store`, `kv_queue`, `LISTEN`/`NOTIFY`.
- **Web:** Vite + React Router + React 19 + Tailwind in `web/`, served as
  static files by `web/serve.mjs`.
- **Tests:** Vitest, three projects — `unit` at full width, `database` and
  `terminal` each at one worker. See `vitest.config.ts` for why that split is not optional.
- **Validation:** Zod everywhere at boundaries.
- **Lint/format:** Biome (`npm run lint`). Formatter is **off** — don't
  reformat untouched code.
- **TS:** strict mode, `noImplicitOverride`. Path aliases: `@/`, `@db/`,
  `@core/`, `@models/`, `@security/`, `@skills/`, `@channels/`, `@api/`,
  `@utils/`. Use them instead of long relative paths.

## Repo layout

```
src/
  api/            REST routes + WS (`api/http/` is the application layer)
  channels/       Telegram, Slack, Teams, WhatsApp, WebChat (+ discovery, linking)
  config/         Zod-validated config, hot-reload
  core/
    gateway/      WS entry, command registry
    root-agent turn (runner + service), roles, pipelines,
                  meta-tools, classifier (topic hint only), guards
    swarm/        spawn_child, budgets, cancel, error mapping
    rag/          auto-indexer, hybrid search (BM25 + vector)
    errors/       FailoverReason / RecoveryAction / classifyError
    memory/       long-term memory; personas/ persona engine; research/;
                  web-read/ (the fetch behind the plugin host scope web:read)
    artifacts/ documents/ trajectories/ work-stream/  agent output surfaces
    agent-worker.ts, cli-agent-worker.ts, tool-executor.ts, scheduler.ts
  db/             Drizzle schema, repositories, migrations, seeds (seed-*.ts)
  models/         provider clients, ModelRegistry, circuit-breaker, conformance
  security/       auth (JWT/passkeys/TOTP/SAML), vault (AES-256-GCM), permissions
  skills/         skill registry: DB-backed + filesystem (SKILL.md) discovery
  tools/          built-in tools (fs, shell, git, github, browser,
                  docker, docs, knowledge, messaging, m365, google-workspace,
                  websearch, voice, visual, scheduling, tasks, artifacts…)
  mcp/            external MCP client bridge
  extensions/     extension API + loader (host-side plugin runtime)
  plugins/        plugin loader + plugin-as-tool wrapper; packages/ (plugin packages)
  hooks/          event hook manager (triggers, actions, suggestions)
  capabilities/   optional hardware/capability installers (hwfit)
  voice/          speech engines, the conversation pipeline, voice profiles, telephony
  visual/         screenshot capture + analysis
  tui-pi/         terminal chat client (pi-tui)
  tui-editor/     TUI code editor
  services/ shared/ setup/   org services, shared types/diff, setup probes
mcp-server/       standalone MCP server (87 tools across 24 groups; `--toolset compact` offers 3)
plugin-sdk/       versioned plugin manifest contract + validation kit
browser-extension/  companion browser extension
native/           native helpers (windows-sandbox)
tests/            integration, web (Playwright), tui suites + fixtures
web/              Vite + React Router dashboard
bin/              octi launcher CLI (bin/octi start|stop)
personas/         persona YAML definitions
plugins/          the example plugin package only (plugins/reader, plugins/README.md)
eval/             YAML eval scenarios
scripts/          migrate, setup, backup, doctor, e2e, integration, key rotation
docs/             feature & architecture docs (see README Documentation table)
rust/             Rust port of the backend (Cargo workspace; see rust/README.md, docs/plans/rust-port-plan.md)
contract/ conformance/  Node contract capture + differential conformance suite for the Rust port
AGENT.md          canonical contributor guidance for coding agents
```

## Commands

| Task             | Command                          |
| ---------------- | -------------------------------- |
| Install          | `npm install && cd web && npm install && cd ../mcp-server && npm install && cd ..` |
| Install (desktop)| `scripts/install-desktop-deps.sh` (Rust + Tauri system libs; optional) |
| Dev (backend)    | `npm run dev`                    |
| Start backend | `bin/octi start` — add `web`/`tui` for a client (stop: `bin/octi stop`) |
| Type check       | `npm run typecheck`              |
| Lint             | `npm run lint` (fix: `npm run lint:fix`) |
| Unit tests       | `npm run test` (Vitest; `-- --coverage` for the ratchet) |
| Unit tests, pinned env | `npm run test:reference` (POSIX; locale, git/gh config, short TMPDIR, no retries; see `contract/QA.md`) |
| TUI tests        | `npm run test:tui`               |
| Integration      | `npm run test:integration` (Docker Postgres) |
| E2E (API/WS)     | `npm run test:e2e`               |
| Web E2E          | `npm run test:web`               |
| Eval suite       | `npm run eval` (`eval:routing`, `eval:quality`) — needs a live model |
| Model-free evals | `npm run eval:decisions` (compared with a committed baseline) |
| MCP server tests | `cd mcp-server && npm test` (builds first; not part of `npm test`) |
| Architecture catalog | `npm run catalog` (check: `npm run catalog:check`) |
| DB migrate       | `npm run db:migrate`             |
| DB generate      | `npm run db:generate`            |
| DB studio        | `npm run db:studio`              |
| Setup wizard     | `npm run setup`                  |
| TUI client       | `npm run tui` (edit: `npm run tui:edit`) |
| Doctor / preflight | `bin/octi doctor`              |

Default ports: backend `3005`, web `3007`. Use `bin/octi` rather than raw
`npm run` when starting the full stack so channels, web, and workers come up
together.

`catalog:check` runs in CI and fails when `docs/architecture/generated/CATALOG.md`
no longer matches the source. If a route, a module edge, or a gateway event type
changed, run `npm run catalog` and commit the result — the file is generated, so
never hand-edit it.

The integration lane binds Postgres on `5443`. If something else already holds
that port, pass your own: `TEST_POSTGRES_PORT=5453 npm run test:integration`.
(It really does collide — an unrelated local Postgres held 5443 on 2026-08-23.)

## House rules (must follow)

These come from `DESIGN.md`. They are not negotiable on a normal PR — if you
think you need to break one, open an issue first.

1. **Fail loud.** No silent fallbacks. If a tool errors, surface it. No
   `try { … } catch { /* swallow */ }`. If you must catch, log the reason.
2. **No hardcoded models.** Never write `model: 'gpt-4o'` in source. Bind to
   a topic and resolve via `ModelRegistry.getModelForTopic(role)`. Unbound
   topic ⇒ throw at spawn time (fail-loud). Default fallback applies ONLY
   to the root agent, never to worker topics.
3. **One job per role.** A role branching on flags to do five things is five
   roles. Tool allowlists are minimal — no wildcards.
4. **Typed contracts at handoffs.** Every role has an input shape and a
   typed deliverable. Pipeline stages: stage N output = stage N+1 input.
5. **Channels are adapters.** New per-channel logic that can't go through
   the gateway is wrong — fix the gateway. Available channels: Telegram,
   Slack, Teams, WhatsApp, WebChat, TUI, Voice, MCP. NO Discord.
6. **Don't edit the `SECURITY_PREAMBLE`** without an issue and an argument.
7. **No duplicated types** between `src/` and `web/`. Import shared
   definitions; don't copy-paste.
8. **No `any` in new code.** Existing `any`s are tech debt — clean as you
   touch, don't add more. (`noExplicitAny` is off in lint but enforced in
   review.)
9. **No feature flags** for work you'll finish next week. Ship it or don't.
10. **No `.env` / secrets in commits.** Ever. `git diff --cached` before push.
11. **Fix every bug you find.** A bug or failing test met on the way is fixed
    in the same session, in its own commit with a test that fails without the
    fix, whether or not your change caused it. "Not from this change" and
    "already on `main`" are not reasons to leave it. This is the one exception
    to "one thing per PR": the fix rides along as a separate commit. If it is
    an environment gap rather than a repo bug (a missing browser, a tool CI
    installs), say so and show it passes once provided. If a fix is too large
    or too risky to do now, open an issue, link it in the PR, and say so; never
    drop it silently.

## Tests inside pipeline lanes

A pipeline lane removes everything it started when a stage ends and when the
lane finishes (`src/core/agent/lane-teardown.ts`). It stops processes that run
in or reference the lane worktree, and Docker containers and networks labelled
with the lane id. When `OCTIPUS_LANE_ID` is set, label every container and
network a test starts with `--label octipus.lane=$OCTIPUS_LANE_ID`. Unlabelled
containers are not cleaned up. Do not start background services that a later
stage expects to find still running; each stage starts what it needs.

## Workflow expectations

- **Branches:** `fix/...`, `feat/...`, `docs/...`, `refactor/...`. A branch
  your session was given (`claude/...`, `ccr-...`) keeps its name. One logical
  change per PR; reuse a session branch for the next PR only after the
  previous one merged.
- **Commits:** imperative summary (`fix classifier crash`, not `fixed`), blank
  line, body explaining the *why*.
- **One thing per PR.** Refactor + feature in the same PR = two PRs.
- **Stacked PRs — mind the merge order.** When PR B's base is another feature
  branch A (not `main`), GitHub does **not** retarget B to `main` when A merges.
  If you merge A→`main` and then hit "merge" on B, B merges into A's (now
  orphaned) branch, **not** `main` — its content silently never lands on `main`.
  Two safe options: (a) retarget each child PR's base to `main` and merge the
  stack **bottom-up** (A, then B rebased on `main`, …); or (b) since the
  top-of-stack branch already contains the whole stack, merge `main` into it
  (so the diff is only the new work) and land that one branch into `main`.
  Either way, **verify it actually landed**: `git cat-file -e origin/main:<a
  file from each PR>` after merging. (This has bitten us more than once.)
- **Tests:** new code needs tests; a bug fix needs a test that fails without
  the fix. Routing / prompt / tool-selection changes must run the relevant
  `npm run eval` suite and report its configuration and results, failures
  included. It needs a live model: where none is available, say the eval was
  not run instead of implying it passed.
- **Before declaring done:** `npm run typecheck && npm run lint && npm test`
  all green locally, plus `npm run catalog:check`, and `cd mcp-server && npm
  test` when `mcp-server/` changed. Add a `## Unreleased` entry to
  `CHANGELOG.md` for user- or operator-visible changes. For UI changes,
  exercise the feature in a browser — type checks don't catch broken UX.
- **PR description:** why, what changes (defaults and migrations included),
  limits, and validation with exact commands and counts — see
  [CONTRIBUTING.md](./CONTRIBUTING.md#pr-description).
- **Fix what you find:** house rule 11. A review finding in code you did not
  write is a bug you found.
- **Don't reformat** files you aren't otherwise touching. Biome's formatter is
  off on purpose.

## Adding things (cheat sheet)

- **Role** → the Topics page, under the lane it should run on: name, one-line
  description, prompt and tool list, no restart. Rows with `is_system = false`
  join the registry at boot via `loadRolesFromDb`. In CODE →
  `src/core/agent/roles/<name>/` (shipped roles: ai, architecture, automation,
  coding, communication, data, design, devops, finance, general, pm, qa,
  research, review, security, writing). `general` is also what the ROOT agent of
  a turn runs as. Registered by three lines in `roles/index.ts` (static imports —
  a folder scan breaks in the bundle). Nothing picks a role out of a lane: the
  arrow runs role → lane (`defaultTopic` through `canonicalTopic`), and a role is
  CHOSEN by an agent naming it in `spawn_child` off its `description` — so a role
  with a blank description is one nobody delegates to.
- **Skill** → system skills are seeded in `src/db/seed-skills.ts` (DB-backed,
  with embeddings). Filesystem skills follow the agentskills.io spec: a
  `SKILL.md` (or flat `*.md`) under `.octipus/skills/`, `~/.octipus/agent/skills/`,
  `~/.claude/skills/`, `.agents/skills/`, etc. — auto-discovered by
  `src/skills/external-loader.ts`. (No more `skill.json`/`knowledge.md`.)
- **Tool (built-in)** → `src/tools/<name>/index.ts` extending `BaseTool`, plus
  one line in `MODULES` in `src/tools/discovery.ts` (a static import: a folder
  scan finds nothing once bundled). No entry in `src/tools/index.ts`.
- **MCP tool** → `mcp-server/src/tools/<group>.ts` with Zod schema + `server.tool`
  registration; a new group's `register…Tools` is called from
  `mcp-server/src/server.ts`.
- **Channel** → `src/channels/<name>/`. Must speak the gateway protocol; no
  channel-specific root agent hooks. One line in `CHANNEL_MODULES` in
  `src/channels/discovery.ts`.
- **Plugin / extension** → never in this repository. Deprecated legacy plugins
  (`plugin.json` + `index.ts`, `src/plugins/loader.ts`) load from
  `~/.octipus/legacy-plugins/`, in-process extensions from
  `~/.octipus/extensions/`; neither reads the working directory. See
  `docs/PLUGINS.md`.
- **Plugin package** → never under `plugins/`: only the example plugin
  (`plugins/reader`) ships there, and every other plugin lives outside the
  repository (`docs/PLUGIN-PACKAGES.md#where-plugins-live`).
- **Persona** → a YAML file in `personas/`; loaded by `src/core/personas/`.
- **Third-party service** (an issue tracker, a wiki, a SaaS API) → a plugin
  package that brings its own tools, network hosts and secrets
  (`docs/PLUGIN-PACKAGES.md`); the built-in OAuth connector framework was
  removed.
- **Hook** → wire triggers/actions in `src/hooks/` (`triggers.ts`, `actions.ts`).
- **Profile** → seed in `src/db/seed-presets.ts`, or POST via API. A role
  carries its tools, rules and prompt directly.
- **DB schema change** → edit Drizzle schema in `src/db/schema/`, then
  `npm run db:generate` to produce a migration, then `npm run db:migrate`.

## Voice integration architecture

Octipus hears (speech to text) and speaks (text to speech) through **speech
engines**: model rows bound to the **Transcription** and **Speech** lanes.
`docs/VOICE.md` is the reference; the shape in one screen:

1. **One resolver.** Every caller — routes, tools, channels, the conversation
   socket, phone calls — goes through `src/voice/resolve.ts` (primary then
   backup, protection levels, accounting). Never call an engine adapter
   (`stt.ts` / `tts.ts` / `compatible.ts`) directly, and never hardcode a
   speech model: an engine is built from its row in `speech-rows.ts`.
2. **The engine set is open.** Built-in families (faster-whisper, whisper.cpp,
   Kokoro, Piper, Mistral, OpenAI) plus any model on an OpenAI-compatible
   speech server (`compatible.ts`). What differs between models rides on the
   row's `metadata.speech`, with defaults read off the model id in
   `speech-hints.ts` — add a hint there, not a new engine class, when a model
   only differs in request shape.
3. **One conversation pipeline.** `src/voice/session.ts` (endpointing in
   `endpointer.ts`, sentence chunking and text shaping in
   `src/shared/speech-text.ts`) behind the `/voice` socket's conversation
   mode. Clients are transports: no per-client VAD, sentence splitting,
   markup stripping or spoken-style prompt. Text on its way to being spoken
   goes through `forSpeech`; a turn whose reply is read aloud carries
   `SPOKEN_REPLY_DIRECTIVE`.
4. **Voices are profiles** (`profiles.ts`): a preset id, a description, or a
   reference clip — not a bare voice string.
5. **Phone calls** (`src/voice/telephony/`): Twilio, Telnyx, Plivo. The
   conversation runs on the `voice` topic's model directly (no root agent),
   on the same endpointer, chunker and speech lanes.

Local engines run as subprocesses (`uv run` workers kept resident; whisper.cpp
built from source); the `VoiceService` in `src/voice/index.ts` is only the
TUI's local record-and-play, wired to the server's lanes.

## Things to avoid

- Adding a dependency for something doable in ~20 lines.
- Catch blocks without logging.
- New `// TODO` / `// FIXME` without a linked issue number.
- Commented-out code (delete it — git remembers).
- Silent error coercion at boundaries; reject malformed input with a specific
  message.
- Bypassing the permission system "just for now". Fail loud, surface the ask.

## Where to look first

| Question                              | File / dir                                |
| ------------------------------------- | ----------------------------------------- |
| How does a message become a worker?   | `src/core/agent/`, `src/core/router.ts` |
| Swarm semantics, budgets, cancel      | `src/core/swarm/`, `docs/AGENT-ARCHITECTURE.md` |
| Model routing & failover              | `src/models/`, `src/core/errors/classification.ts` |
| Permission model                      | `src/security/`, `src/core/tool-executor.ts` |
| DB schema                             | `src/db/schema/`                          |
| WS protocol                           | `src/core/gateway/`, `src/api/websocket.ts` |
| Skills (DB + filesystem)              | `src/skills/`, `src/db/seed-skills.ts`    |
| Plugins / extensions                  | `src/plugins/`, `src/extensions/`, `docs/PLUGINS.md` |
| Personas                              | `src/core/personas/`, `personas/`         |
| RAG / knowledge base                  | `src/core/rag/`, `docs/RAG.md`            |
| Voice / TUI clients                   | `src/voice/`, `src/tui-pi/`, `src/tui-editor/` |
| Architecture deep dive                | `docs/AGENT-ARCHITECTURE.md`              |
| Every route, module edge, event type  | `docs/architecture/generated/CATALOG.md` (generated, CI-gated) |
| **Current improvement plan**          | `docs/plans/product-consolidation-2026-09.md` |
| Full docs index                       | `README.md` → Documentation table         |

## When in doubt

0. Read `docs/plans/product-consolidation-2026-09.md` for current improvement
   priorities and `docs/AGENT-ARCHITECTURE.md` for current execution behavior.
   The rebuild plan records historical decisions; re-check its findings against
   the implementation before using them as a description of current behavior.
1. Search `docs/` for an existing doc on the area.
2. Look at a sibling implementation (existing role, tool, channel) and follow
   the same shape.
3. If the answer still isn't obvious, ask in the PR / issue rather than
   guessing — wrong abstractions are expensive here.
