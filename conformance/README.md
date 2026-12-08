# Conformance harness

Black-box differential conformance for the Rust port (plan
`docs/plans/rust-port-plan.md`, section 6, decision D4). The harness starts a
backend against a throwaway Postgres and a deterministic fake model provider,
runs every scenario through it, and records normalised HTTP request/response
pairs, WebSocket streams, provider calls and a per-table DB snapshot per
scenario. A recording of the Node backend is the baseline; any other backend
(the Rust front, later the Rust backend) is recorded the same way and diffed
against it.

## Commands

Run from `conformance/` after `npm install` here and in the repository root
(the harness imports the root `scripts/e2e` suites and `src/test-helpers`, and
`mcp-server/node_modules` for the MCP scenario). Docker must be available.

| Command | What it does |
|---|---|
| `npm test` | Unit tests of the harness: fake provider (every dialect × stream mode × tool call), normalisation rules (each with a negative case), compare, coverage. |
| `npm run lint` / `npm run typecheck` | Biome over `src/` and `test/`; `tsc --noEmit` with `tsconfig.json`. |
| `npm run baseline` | Record the Node backend into `baseline/` (committed). |
| `npm run record [-- dir]` | Record the target into `runs/<target>/` (or `dir`). |
| `npm run compare [-- dir]` | Record the target into `runs/<target>/` (or use an existing `dir`) and diff it against `baseline/`. Exit 1 on any difference. |
| `npm run test:mcp-server` | Black-box copy of `mcp-server/test` (stdio, HTTP+SSE, compact, media, gating, auth, retry key), `tools/list` = `contract/mcp-tools.json`, every tool's requests and results against a stub backend = `mcp-server/handlers.golden.json` (recorded from Node with `UPDATE_GOLDEN=1 node --test mcp-server/handlers.test.mjs`; covers the skills and inline-UI unit tests) and the agent bridge's shell fallback (`agent-bridge-client`). Runs the Node build (`mcp-server/dist`, build it first) or, with `MCP_SERVER_BIN=<path>`, that binary (`rust/target/debug/octipus-mcp`). |
| `npm run coverage` | Coverage of `contract/*.json` by the baseline; writes `coverage.json`. |
| `npm run seeds` | Rust seeds (`octipus seed`) against Node's boot seeds by full DB snapshot diff on two throwaway databases: fresh, second boot, after `DRIFT_SQL` (edited, legacy and deleted rows), and cross-reseeded (Rust over Node's state and the reverse). Exit 1 on any diff. Needs `rust/target/release/octipus`. |
| `npm run fullstack [-- args]` | Full-stack web E2E: the `tests/web` specs without API stubs against a real backend (`BACKEND=node\|rust`); `-- --drift` writes `stub-drift.md`. See below. |
| `npm run decisions` | Plan §6 layer 3: the model-free `eval/decisions/` sets against `BACKEND=node` (root `npm run eval:decisions -- --json`, must exit 0) or `BACKEND=rust` (throwaway Postgres migrated by `octipus migrate`); exit 1 unless every report equals `eval/results/decisions/<set>.baseline.json` byte for byte. See below. |

A full recording takes about two minutes. `runs/` (recordings, backend logs) is
git-ignored; `baseline/` and `coverage.json` are committed.

Independent Phase 0b QA commands, regression findings and coverage limits are
recorded in [QA.md](QA.md). Comparison requires the complete baseline file set:
an omitted scenario fails even when all remaining recordings match. Use
`CONFORMANCE_ONLY` for diagnostic recordings; a subset cannot satisfy the full
comparison gate.

### Environment

| Variable | Meaning |
|---|---|
| `CONFORMANCE_TARGET` | `node` (default) or any other name, e.g. `rust`. Names the output directory and the work dir. `baseline` refuses anything but `node`. |
| `CONFORMANCE_START_CMD` | Shell command that starts the backend under test, run with the repository root as cwd. Required for targets other than `node` and `rust`. It receives the backend environment (`API_PORT`, `API_HOST`, `DATABASE_URL`, `ENV_FILE`, `MASTER_KEY`, …) and must answer `GET /api/health/ready` on `API_PORT` within 180 s. `rust` defaults to `scripts/start-rust-front.sh` after `cargo build --release --bin octipus`: Node on a free loopback port, the front (`octipus serve`) on `API_PORT` with `OCTIPUS_UPSTREAM_URL` pointing at it; if either exits, the script stops the other. |
| `CONFORMANCE_ONLY` | Comma-separated scenario names to run. Scenarios share state (the auth token, sessions), so a subset must include the scenarios it depends on (at least `auth`, `model-setup`). |
| `CONFORMANCE_STORAGE` | `embedded` (with `CONFORMANCE_TARGET=rust` only): the front runs with `STORAGE_MODE=embedded` and a fixed `EMBEDDED_DB_PORT`, owns the bundled Postgres (plan item 4g), and Node behind it uses that server as its external database. No docker database is started for the backend under test; snapshots and seed SQL run the bundled `psql` as its superuser (`DATA_DIR/postgres.json`). Compared against the same baseline. |
| `CONFORMANCE_KEEP` | `1` keeps the temporary work dir (home, workspace, data) after the run. |
| `CONFORMANCE_PG_IMAGE` | Postgres image, default `pgvector/pgvector:pg18`. |

The backend runs with a fixed environment: `TZ=UTC`, `NODE_ENV=production`,
fixed `MASTER_KEY`/`JWT_SECRET`/`SESSION_SECRET`, rate limits lifted, an empty
`ENV_FILE`, and a `PATH` holding only `node` and the system directories, so
agent CLIs installed on the workstation are not detected. Every provider URL
points at the fake provider, and so does `SEARXNG_URL` (one fixed search
result; otherwise web search falls back to a browser search of the live web).

### Database

Each run starts a `pgvector/pgvector:pg18` container named
`octipus-conformance-<target>-<pid>` with the label `octipus-conformance=owned`, on
tmpfs, initialised with `tests/integration/postgres-init.sql` (the backend
connects as the non-superuser `octipus` role so RLS applies). It is removed in
the run's `finally` and on SIGINT/SIGTERM; a run also removes every container
with an `octipus-conformance` label left behind by a killed run before it
starts: one whose name ends in the pid of a live process belongs to a recording
still in progress (a parallel plan-item lane) and stays. Two recordings may run
at the same time in different worktrees (each has its own temporary work dir
and database); the label value changed from `1` so that a harness from before
this rule, which removes every `octipus-conformance=1` container, cannot remove
a running recording's database.

## Scenarios

`src/scenarios.ts` lists them in run order; each gets its own recording file
`NN-<name>.json` (`00-boot.json` is the state after startup).

- The 27 suites of `scripts/e2e/tests/*.ts` run unchanged, in the order of
  `scripts/e2e/index.ts`: every file in that directory maps to exactly one
  scenario (`tools` runs both of its exports).
- `model-setup` (conformance-owned) gives the bootstrap model row the
  custom-provider metadata it needs, as `scripts/e2e/acceptance.ts` does.
- `mcp-tools` (conformance-owned, `src/mcp-scenario.ts`) starts the standalone
  MCP server as its own stdio process (`mcp-server/dist/index.js`, or the binary
  in `MCP_SERVER_BIN`) behind a loopback proxy that forwards through the
  recording `fetch`, and calls every tool of `contract/mcp-tools.json` once
  (88/88). Its recording holds the backend traffic and, under `mcp`, every
  tool's answer, so the Node-MCP baseline and a Rust-MCP run
  (`MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run compare`) are
  compared request for request and result for result. It turns the
  `artifacts`, `people`, `inbox` and `channels` modules on for its calls and off
  again after. Tools behind the `embedding` capability and the media lanes stay
  hidden (no embedding model or media lane is configured) and are recorded as
  `Tool … disabled`; their handlers are compared in `mcp-server/handlers.test.mjs`.
  Calls whose real work would leave the machine get arguments the backend
  refuses (private URL, unconfigured mail account, missing ids). It runs before
  the agent flows, whose concurrently created agents have no defined list order.
- `swarm-flow` is `concurrent`: its children run in parallel, so uuids in its
  HTTP/WS traffic are not numbered, WS frames are compared as sorted multisets,
  and only the response arrays listed in `RULES.unorderedArrays` are sorted
  (currently `GET /api/swarm/nodes` → `nodes`); every other array keeps its order.
- `notifications-native` and `notifications-tenancy` (conformance-owned,
  `src/notifications-scenario.ts`) run last and cover the whole native
  `notifications` group with rows seeded into the scenario database. The suite's
  user is an admin, so `notifications-tenancy` seeds a second, non-admin user
  with a session row and a shared space he is not a member of: markRead of
  another user's row answers `{"success": false}` and leaves it unread, and
  every route under the denied space header answers 404 `workspace_denied`
  without touching a row.
- `gateway-native` (conformance-owned, `src/gateway-scenario.ts`) runs last and
  sends every `/gateway` message type the e2e suites leave out: agent frames on
  an idle session, `replay`, a seeded space's live document from two tabs, file
  leases, a room and the federation refusal. Live-document frames carry Yjs
  bytes with random client ids and a random `epoch`; `canonicalDocFrames` in
  `src/normalize.ts` decodes them, so content still diffs. Each socket ends with
  a ping/pong barrier. Node never sends `events_dropped` (the suite asserts its
  absence).
- `remote-link` (conformance-owned, `src/remote-link-scenario.ts`) runs last and
  covers `remote.link`. It starts a second install as federation host
  (`startStack(…, peer = true)`: always Node, own database, `host` mode on
  `127.0.0.1/32`), joins a space there from the backend under test, and uses
  two sockets. The first sends `remote.frame space.subscribe`, awaits the
  wrapped `subscribed` and then the wrapped `space.presence` (one member: this
  install's, no `where`), asserts both payloads and awaits its own close, so the
  host's asynchronous presence fanout is always recorded and never races a host
  stop. The second sends `remote.frame ping` and asserts the wrapped `pong`, then
  stops the host: that socket gets `remote.link { state: 'down' }`. The host's
  origin, instance id, fingerprint, badge, invite token, this install's handle
  label and this install's `[B:…]` badge in the presence username vary by run
  and go into `peerReplace`; ids are numbered by the generic uuid rule.

Provider scripts live in `scenarios/<name>.json` (`default.json` unless the
scenario names another).

### Not ported: `mcp-server/test`

The plan names the `mcp-server/test` suite as a source. None of its files
exercises the backend; each replaces it with a stub, so none is a backend
conformance scenario. They test the MCP server itself and run against the Rust
MCP binary in plan work package 2d.

| File | Why it cannot be a backend scenario |
|---|---|
| `auth.test.mjs` | `AuthSession`/`OctiClient` against a stubbed `fetch`: token caching and login retry of the MCP client. |
| `compact.test.mjs` | Compact toolset ranking, stdio server against a stub HTTP backend. |
| `http.test.mjs` | The MCP HTTP/SSE bridge's own transport, auth and origin checks against a stub backend. |
| `inline-ui.test.mjs` | A pure formatting helper. |
| `media.test.mjs` | Media tools over stdio against a stub backend returning canned media. |
| `retry-key.test.mjs` | Idempotency-key pass-through, register functions with an in-memory fake client. |
| `skills.test.mjs` | Skill tool registration with a fake client. |
| `stdio.test.mjs` | The stdio entry point and agent-bridge mode against a stub backend. |
| `tool-deadline.test.mjs` | A pure timeout helper. |

The backend side of the MCP surface is covered by the `mcp-tools` scenario.
All nine files run against the Rust binary as black-box copies in
`mcp-server/` here; `skills.test.mjs` and `inline-ui.test.mjs` call internal
functions, so their cases are part of `handlers.test.mjs`.

### Failing suite assertions in the Node baseline

The baseline records the Node backend's behaviour, including suite assertions
that fail against it. They are recorded, not hidden, and the runner prints the
list after every recording. The Rust side must reproduce them until the suite
or the backend is changed deliberately.

| Recording | Test | Recorded result |
|---|---|---|
| `01-health` | GET /health/redis returns redis status | 401 (suite expects 200) |
| `08-tools` | POST /tools/:toolId/tools/:toolName/execute runs filesystem.read_file | 400 |
| `08-tools` | POST /tools/:toolId/tools/:toolName/execute works without args | 400 |
| `15-experts` | GET /experts returns system experts | 404 |
| `15-experts` | POST /experts creates a custom expert | 404 |
| `16-skills` | DELETE /skills/:id rejects deleting system skills | no error returned |
| `21-messaging` | GET /tools/messaging returns messaging tool | no `id` in the response |
| `23-channels` | POST /channels/whatsapp/webhook accepts incoming payload | 404 |
| `24-gateway` | GET /health/time returns server timezone | 401 |
| `27-expert-routing-flow` | all 4 tests | `/expert` is an unknown command |
| `28-expert-registry-parity` | all 4 tests | `/expert` is an unknown command |

No scenario crashes and no provider request is unmatched.

## Normalisation policy

Every rule that decides which differences are noise lives in `RULES` in
`src/normalize.ts`, each with the reason it exists, and each has a positive and
a negative test in `test/harness.test.ts` (a test fails when a pattern is added
without one). Nothing else masks values: `run.ts`, `compare.ts` and `db.ts` only
call into `normalize.ts`.

A rule may be added only for a value that is provably volatile: an id, a clock,
a secret, a run-specific path or port, or a race inside the backend whose
outcome depends on scheduling (named with its source location). A rule is never
added to make a Rust-side difference go away; such a difference is a bug or an
accepted deviation recorded in the plan.

DB snapshots keep identity: ids are numbered across all tables of a snapshot
(`normalizeTables`), so a row that points at a different session, parent or
owner is a difference. New ids are numbered in a canonical order (colour
refinement over the rows they appear in, then table name and canonical row
form), and labels carry over between the snapshots of one recording, so
insertion order and physical row order do not matter. pgvector values are kept
as dimension plus a content digest (`<vector:768:…>`): the fake embedder is
deterministic, so a changed embedding is a difference.

Races currently normalised, all only after a concurrent scenario has run:
`vault.access_count` (unlocked read-modify-write) and
`sessions.context.activeAgentId` / `currentTopic` (last concurrent spawn wins).
The `session.stats` gateway event is dropped everywhere: it is published after
the turn without ordering against the client's next step, and its numbers are
compared through the cost log in the DB snapshot.

### Recording on another date

A baseline must reproduce on any later UTC day. Date-bound values are handled
at their source: the trajectory file name (`trajectory-date`), the prompt clock
line inside the fake provider's 160-character `lastUser` cut (`maskClocks`
runs before the cut), and the worker `Brief` prompt section whose size includes
that clock line (`clockSections`). Task fixtures take due dates relative to the
run's UTC day (`dueIn` in `src/tasks-scenario.ts`) and wait past midnight when
a run would start within five minutes of it (`midnightWait`). Date-only values
under camelCase `…On` keys (`myDayOn`) are recorded relative to the run's UTC
day as `<day+N>` (`relativeDayKeys`), so a wrong day offset still diffs.

To prove a change keeps this property without waiting a day, record with the
whole stack on a shifted clock and compare. The harness and the Node backend
load `scripts/shift-clock.mjs`; Postgres runs from the image in
`scripts/faketime-pg/` (libfaketime). Shift both by the same amount, far
enough to land on another UTC date:

```bash
docker build -t octipus-conformance-pg-faketime:local --build-arg SHIFT_SECONDS=-7200 scripts/faketime-pg
CONFORMANCE_PG_IMAGE=octipus-conformance-pg-faketime:local CONFORMANCE_CLOCK_SHIFT_MS=-7200000 \
NODE_OPTIONS="--import=$(node -p 'require("url").pathToFileURL("scripts/shift-clock.mjs").href')" \
npm run record -- runs/node-shifted
npm run compare -- runs/node-shifted
```

`NODE_OPTIONS` shifts the harness; every Node install the harness starts (the
backend under test and peer installs such as the remote-link federation host,
which refuses a handshake more than its clock skew apart) loads
`shift-clock.mjs` with the same `CONFORMANCE_CLOCK_SHIFT_MS`. The shift must
land on another UTC date than the baseline's recording day.

A shift of the JS clock alone is not enough: Postgres `now()` would then
disagree with the backend (row order by `updated_at`, the swarm timeline).
The Rust front cannot be shifted this way; it is checked on the real date.

## Fake provider

`src/fake-provider.ts` serves the OpenAI-compatible (`/v1/chat/completions`,
`/v1/embeddings`, `/v1/models`), Anthropic (`/v1/messages`) and Ollama
(`/api/chat`, `/api/generate`, `/api/embed`, `/api/embeddings`, `/api/tags`,
`/api/show`, `/api/version`) dialects, JSON and streaming (SSE / NDJSON), with
scripted text and tool calls. Embeddings are the backend's own deterministic
`src/test-helpers/fake-embedding.ts`. A chat request no rule matches is answered
500, logged to stderr and recorded under `unmatched`; the runner lists the
scenario as failing. Unknown routes (404) and malformed requests (400) are also
recorded in `unmatched` and the provider log. LiteLLM discovery (`/model/info`)
and liveness (`/health/liveliness`) are supported and recorded, including under
the configured `/v1` prefix. QA regenerated the Node baseline after adding
these endpoints: the previous fake returned unrecorded 404s for both probes.

## Coverage

`npm run coverage` matches the baseline against `contract/openapi.json` (method
+ path template), `contract/ws-messages.schema.json` (`x-messages`, client →
server types sent and server → client types received) and
`contract/mcp-tools.json` (tools called by `mcp-tools`), plus each scenario's
`covers` list, and writes `coverage.json`.

The Phase 0 gate is a ratchet: every item covered in the committed
`coverage.json` must stay covered, otherwise the command exits 1 and leaves the
file unchanged. Commit the updated file whenever coverage grows. 100 % coverage
is a later-phase target (plan section 6: every operation, message type and tool
has a scenario); `npm run coverage -- --strict` already exits 1 on any
uncovered item. Current numbers are in `coverage.json`.

`coverage.json` also has `groups`: covered/total HTTP operations per OpenAPI
tag (the route group unit of the port).

Native-group gate: `npm run coverage` reads the native registry
`rust/crates/octipus-api/native-routes.json` and exits 1 when any item owned by
a native group lacks a scenario. A group is an OpenAPI tag (its HTTP
operations), `ws` (every WS message type) or `mcp:*` / `mcp:<group>` (MCP
tools, all or one group of `contract/mcp-tools.json`); plain `mcp` is the
OpenAPI tag of `/api/mcp/*`. Unknown or ambiguous group names fail, and so does
a native route that is a contract operation but carries no group or a group
that is not one of its tags, a route whose group is missing from the registry
`groups`, and a route claiming a tag it is not an operation of. Routes outside
the contract (`/health`, `/metrics`, a future WS or MCP transport) may carry no
group or a non-tag group. Routes are matched to operations by shape, so
renamed path parameters (`{x}`, axum `:x`) and a trailing slash do not escape
the check. Matching works in both directions: a native route must carry the
tag of every contract operation a request could reach it through, so a literal
path that a contract template matches (`GET /x/export` against `GET /x/{id}`)
and a parameter route that captures literal or foreign-tag operations
(`GET /api/{x}` against `GET /api/notes`, or a path under a contract `{*}`
tail) both fail unless every captured operation is of the route's group.
Wildcard routes fail.
On the Rust side, a native path proxies the methods it does not declare,
including `HEAD` (Axum's implicit `GET` → `HEAD` handler is overridden unless
`HEAD` is registered). These requests bypass static web serving as well.
The command also fails closed when a contract
section is empty, the baseline has no recordings or `coverage.json` is missing
(start a new ratchet with `{}`). Groups not in the
registry stay under the ratchet only. The registry is generated from the Rust
route table (`native_routes()` in `octipus-api/src/lib.rs`); `cargo test`
fails when it is stale and when the router does not serve a registered route
natively. Regenerate with
`UPDATE_NATIVE_ROUTES=1 cargo test -p octipus-api --test native_registry`.
`CONFORMANCE_NATIVE_ROUTES=<file>` points the gate at another registry.

## Full-stack web E2E (plan §6 layer 2)

`npm run fullstack` (from `conformance/`, `BACKEND=node` default or
`BACKEND=rust`) runs the existing `tests/web` Playwright specs with no API
stubs against a real backend:

1. `startStack` (`src/run.ts`, shared with `record`) starts a throwaway
   Postgres, the fake provider and the backend with the recording
   environment. `BACKEND=rust` builds the release front and runs
   `scripts/start-rust-front.sh` (front + Node), exactly as
   `CONFORMANCE_TARGET=rust`.
2. `src/fullstack.ts` registers a real user (`fullstack_user`, the first
   account on the fresh database) and starts `playwright test` from the
   repository root with `E2E_FULLSTACK_API_PORT`, `E2E_FULLSTACK_TOKEN` and
   `E2E_FULLSTACK_USER`. Extra arguments are passed to Playwright
   (`npm run fullstack -- --workers=12 --reporter=dot`).
3. With `E2E_FULLSTACK_API_PORT` set, `playwright.config.ts` defines only the
   `fullstack` project. Its web server builds the unchanged `web/` into
   `web/dist-test-fullstack` with `NEXT_PUBLIC_API_PORT` set to the backend
   port (the bundle opens its WebSockets there) and serves it with
   `web/serve.mjs` on `127.0.0.1:3018` (`E2E_FULLSTACK_WEB_PORT`), proxying
   `/api`, `/a` and `/__artifacts__` to the backend. Both backends use the
   same topology.
4. `tests/web/fixtures/auth.ts` seeds the real token and user, skips the
   default stubs and makes every `page.route`/`context.route`/
   `routeWebSocket` call on a backend URL (`/api/`, `/gateway`, `/a/`,
   `__artifacts__`) a no-op. It does so at the root: the worker `browser`
   fixture's `newContext` is wrapped, and each wrapped context wraps its
   `newPage`, so the fixtures and every context or page a spec opens itself
   (`browser.newContext()`, `browser.newPage()`, `context.newPage()`) are
   covered. Stubs of other origins keep working. Without the variables the stubbed `chromium`
   project is unchanged.
5. The stack, Playwright and its web server are stopped on exit and on
   SIGINT/SIGTERM; the database container carries the usual
   `octipus-conformance` label.

Exit code = Playwright's. The run takes about a minute plus the web build.

### Excluded specs and tests

`fullstack-excluded.json` lists what the `fullstack` project does not run:
`specs` (whole files, `testIgnore`) and `tests` (single tests of otherwise
passing files, `grepInvert` on `<file> <describe…> <title>`). The list was
derived from a Node run of every spec without stubs (663 tests: 123 passed,
11 skipped, 529 failed); every failure was a UI assertion on data, statuses
or socket events the spec's own stubs serve, or a timeout waiting for them,
none a backend error. Five more tests that passed in that run but failed in
the next one depend on test order (reason E below). Those
specs stay in the stubbed project, which runs them all.

Reasons:

- **A**: asserts data and errors its own /api stubs serve (fixed ids, names, counts, failure statuses); a fresh seeded database holds none of it.
- **B**: asserts the default fixture data of tests/web/fixtures/api-stubs.ts (sessions, models, experts, …) that a fresh seeded database does not hold.
- **C**: drives the page through the stubbed /gateway socket (scripted events, approvals, streams) that a real backend with the fake provider does not emit.
- **D**: never reaches the backend: renders a src/ helper on routed external origins with the base Playwright test; no full-stack signal.
- **E**: order-dependent: passes only when no parallel spec has changed the shared fixture user's state (notes, companion appearance, calendar, role agents) first; its stubs set that state.
- **F**: simulates auth server answers (TOTP, passkey, setup) through /api stubs; the fresh stack has no such account state.

| Spec | Excluded | Reason |
|---|---|---|
| `accessibility.spec.ts` | 1 test | A |
| `accounts.spec.ts` | whole spec | A |
| `administration.spec.ts` | 1 test | A |
| `agent-pulse.spec.ts` | 2 tests | A |
| `agent-timeline.spec.ts` | 1 test | A |
| `artifact-entry.spec.ts` | whole spec | D |
| `auth-totp.spec.ts` | 2 tests | A, F |
| `business.spec.ts` | 4 tests | A |
| `button-contrast.spec.ts` | whole spec | A |
| `calendar.spec.ts` | whole spec | A |
| `chat-delivery.spec.ts` | whole spec | C |
| `chat-file-links.spec.ts` | whole spec | A |
| `chat-scroll.spec.ts` | whole spec | C |
| `chat-selection.spec.ts` | whole spec | A |
| `chat-streaming.spec.ts` | whole spec | C |
| `chat-turn-media.spec.ts` | 2 tests | C |
| `chat.spec.ts` | whole spec | C |
| `cocoindex.spec.ts` | 5 tests | A |
| `companion-appearance.spec.ts` | whole spec | C |
| `companion-chat.spec.ts` | whole spec | C |
| `companion-presence.spec.ts` | 4 tests | C |
| `companion-supervision.spec.ts` | whole spec | A |
| `companion.spec.ts` | whole spec | C |
| `consolidation.spec.ts` | 3 tests | A |
| `context-inspector.spec.ts` | whole spec | A |
| `dashboard-digest.spec.ts` | whole spec | A |
| `distill-nudge.spec.ts` | whole spec | C |
| `email-compose.spec.ts` | whole spec | A |
| `email-imap.spec.ts` | whole spec | A |
| `email.spec.ts` | whole spec | A |
| `errors.spec.ts` | 1 test | A |
| `execution-environments.spec.ts` | whole spec | A |
| `gateway.spec.ts` | whole spec | C |
| `group-channels.spec.ts` | whole spec | A |
| `guests.spec.ts` | 4 tests | A |
| `heartbeat-settings.spec.ts` | whole spec | A |
| `hook-project.spec.ts` | whole spec | A |
| `identity.spec.ts` | whole spec | C |
| `inline-ui-focus-guard.spec.ts` | whole spec | C |
| `inline-ui-frames.spec.ts` | whole spec | D |
| `inline-ui-saved.spec.ts` | whole spec | D |
| `inline-ui-view.spec.ts` | whole spec | C |
| `inline-ui.spec.ts` | whole spec | C |
| `knowledge.spec.ts` | 1 test | B |
| `learning.spec.ts` | whole spec | A |
| `live-notes-reconnect.spec.ts` | whole spec | C |
| `live-notes.spec.ts` | whole spec | C |
| `llama-monitor-failures.spec.ts` | whole spec | A |
| `llama-monitor.spec.ts` | whole spec | A |
| `login-contrast.spec.ts` | whole spec | F |
| `mail-calendar.spec.ts` | whole spec | A |
| `mcp-edit.spec.ts` | whole spec | A |
| `mcp-exposure.spec.ts` | whole spec | A |
| `mcp-permissions.spec.ts` | whole spec | A |
| `mcp.spec.ts` | 2 tests | B |
| `media-lanes.spec.ts` | whole spec | A |
| `mission-control.spec.ts` | whole spec | A |
| `models.spec.ts` | 8 tests | A |
| `my-models.spec.ts` | 1 test | A |
| `note-todos.spec.ts` | whole spec | C |
| `notes-crud.spec.ts` | whole spec | A |
| `notes-daily.spec.ts` | whole spec | A |
| `notes-images.spec.ts` | whole spec | B |
| `notes-live-preview.spec.ts` | 2 tests | A |
| `notes-notepad.spec.ts` | 10 tests | A, E |
| `notification-settings.spec.ts` | whole spec | A |
| `notifications.spec.ts` | 4 tests | A |
| `onboarding.spec.ts` | whole spec | A |
| `permission-sync.spec.ts` | whole spec | C |
| `pipeline-loops.spec.ts` | whole spec | A |
| `pipeline-permissions.spec.ts` | whole spec | A |
| `pipeline-status.spec.ts` | whole spec | C |
| `plugin-data-access.spec.ts` | whole spec | A |
| `plugin-guided-setup.spec.ts` | whole spec | A |
| `plugin-marketplace.spec.ts` | whole spec | A |
| `plugin-packages.spec.ts` | whole spec | A |
| `plugin-pages.spec.ts` | whole spec | A |
| `project-desk.spec.ts` | 7 tests | C, E |
| `qa-september.spec.ts` | 4 tests | A |
| `reader-plugin.spec.ts` | whole spec | A |
| `recall.spec.ts` | whole spec | A |
| `release-reconcile.spec.ts` | whole spec | A |
| `research-plugin.spec.ts` | whole spec | A |
| `rooms.spec.ts` | whole spec | C |
| `roster.spec.ts` | 2 tests | A |
| `run-detail.spec.ts` | whole spec | A |
| `secrets.spec.ts` | 8 tests | A |
| `session-model-controls.spec.ts` | whole spec | A |
| `session-usage.spec.ts` | whole spec | C |
| `settings.spec.ts` | 5 tests | A |
| `skill-exchange.spec.ts` | whole spec | A |
| `skill-proposals.spec.ts` | whole spec | A |
| `skill-usage.spec.ts` | whole spec | A |
| `skills-management.spec.ts` | whole spec | A |
| `skills.spec.ts` | 1 test | A |
| `slash-commands.spec.ts` | whole spec | A |
| `smoke.spec.ts` | 1 test | B |
| `space-bridge.spec.ts` | whole spec | A |
| `space-funding.spec.ts` | 3 tests | A |
| `spaces.spec.ts` | 10 tests | A, C |
| `spend-budgets.spec.ts` | 10 tests | C |
| `swarm-tree.spec.ts` | 4 tests | C |
| `tasks-board.spec.ts` | 18 tests | A, E |
| `tasks-crud.spec.ts` | whole spec | A |
| `today.spec.ts` | 11 tests | C, E |
| `todos.spec.ts` | 16 tests | C |
| `triggers.spec.ts` | whole spec | A |
| `voice-conversation.spec.ts` | whole spec | C |
| `voice-page.spec.ts` | whole spec | A |
| `work-flow.spec.ts` | whole spec | C |
| `work-plan.spec.ts` | whole spec | A |

Totals: 78 whole specs and 158 tests in 33 further specs excluded; the `fullstack` project runs 83 tests in 39 spec files.

### Stub drift

`BACKEND=node npm run fullstack -- --drift` replaces the Playwright run with
`src/stub-drift.ts`: every GET stub of `tests/web/fixtures/api-stubs.ts` is
compared with the backend's real answer on the fresh stack (status, then JSON
shape) and checked against `contract/openapi.json`. The result is committed in
[stub-drift.md](stub-drift.md). It is a report: `web/` and the stubs are not
changed by this harness.

## Decision evals (plan §6 layer 3)

`npm run decisions` (from `conformance/`, `BACKEND=node` default or
`BACKEND=rust`) runs every set in `eval/decisions/` and byte-compares each
report with its committed baseline in `eval/results/decisions/`. The reports
carry no timestamps, so any difference is a changed decision.

- `BACKEND=node` runs the production command `npm run eval:decisions -- --json`
  at the repository root (its own embedded database, Node migrations). Its
  exit code must be 0: no unsafe allow outside a known gap, no error, no
  regression against the baseline.
- `BACKEND=rust` starts a throwaway pgvector container (removed afterwards),
  migrates it with `rust/target/release/octipus migrate` (build it first with
  `cargo build --release --bin octipus` in `rust/`), and runs the same sets
  through the production check against that database with the same pass rule.

The Companion basis check (`src/core/companion/basis.ts`) is not native yet,
so the Rust target currently proves that the Rust-migrated schema yields the
same decisions. When Companion goes native (Phase 3), the Rust target must run
the sets through the native check. Live-model evals (`eval:routing`,
`eval:quality`) stay a per-phase smoke signal and are not part of this gate.
