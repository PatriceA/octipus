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
| `npm run coverage` | Coverage of `contract/*.json` by the baseline; writes `coverage.json`. |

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
| `CONFORMANCE_KEEP` | `1` keeps the temporary work dir (home, workspace, data) after the run. |
| `CONFORMANCE_PG_IMAGE` | Postgres image, default `pgvector/pgvector:pg16`. |

The backend runs with a fixed environment: `TZ=UTC`, `NODE_ENV=production`,
fixed `MASTER_KEY`/`JWT_SECRET`/`SESSION_SECRET`, rate limits lifted, an empty
`ENV_FILE`, and a `PATH` holding only `node` and the system directories, so
agent CLIs installed on the workstation are not detected. Every provider URL
points at the fake provider.

### Database

Each run starts a `pgvector/pgvector:pg16` container named
`octipus-conformance-<target>-<pid>` with the label `octipus-conformance=1`, on
tmpfs, initialised with `tests/integration/postgres-init.sql` (the backend
connects as the non-superuser `octipus` role so RLS applies). It is removed in
the run's `finally` and on SIGINT/SIGTERM; a run also removes every container
with that label left behind by a killed run before it starts. Do not run two
recordings at the same time.

## Scenarios

`src/scenarios.ts` lists them in run order; each gets its own recording file
`NN-<name>.json` (`00-boot.json` is the state after startup).

- The 27 suites of `scripts/e2e/tests/*.ts` run unchanged, in the order of
  `scripts/e2e/index.ts`: every file in that directory maps to exactly one
  scenario (`tools` runs both of its exports).
- `model-setup` (conformance-owned) gives the bootstrap model row the
  custom-provider metadata it needs, as `scripts/e2e/acceptance.ts` does.
- `mcp-tools` (conformance-owned, `src/mcp-scenario.ts`) runs the standalone MCP
  server's `createServer()` in-process against the backend and calls every
  `octipus_list_*` / `octipus_get_*` tool without required arguments; its
  backend traffic is recorded like any other. It runs before the agent flows,
  whose concurrently created agents have no defined list order.
- `swarm-flow` is `concurrent`: its children run in parallel, so uuids in its
  HTTP/WS traffic are not numbered, WS frames are compared as sorted multisets,
  and only the response arrays listed in `RULES.unorderedArrays` are sorted
  (currently `GET /api/swarm/nodes` → `nodes`); every other array keeps its order.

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
