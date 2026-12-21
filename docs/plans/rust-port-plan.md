# Octipus backend port: Node/TypeScript → Rust

Status: accepted (2026-11-24), decisions D1–D7 resolved (section 8). Working clone: `/home/patrice/Github Rep/octipus-rust`, branch `rust-port`, cut from `origin/main` at `eba1b5f1`.

## 1. Goal and definition of done

The backend (everything under `src/` except the clients, `mcp-server/`, `scripts/`, `bin/`, `plugin-sdk/` host side) runs as Rust binaries. The web frontend (`web/`) is unchanged and keeps its own Node build toolchain. The port is done when all of the following hold:

1. No `package.json`, `node_modules`, `tsx`, `node` or `.ts`/`.mjs` file is needed to build, start, migrate, back up or operate the backend or the MCP server. `cargo build --release` produces `octipus` (server, worker, migrate, setup, doctor, backup, launcher) and `octipus-mcp` (MCP server + agent bridge).
2. The conformance suite (section 6) passes against the Rust backend with the same results it records against the Node baseline at `eba1b5f1`, minus an explicit, reviewed list of accepted deviations.
3. The full-stack Playwright suite drives the unchanged web build against the Rust backend with no API stubs and passes.
4. An existing production database (Postgres + pgvector, and an embedded-mode data directory) migrates forward and is served by the Rust backend without data loss; vault secrets encrypted by the Node backend decrypt in Rust.

## 2. Measured scope

| Area | Prod LOC (TS) | Notes |
|---|---:|---|
| `src/core` | ~199k incl. tests | agent loop, swarm, pipelines, gateway, memory, RAG, CLI agent bridges |
| `src/api` | ~52k | ~390 HTTP routes (Hono) + WebSocket gateway |
| `src/models` | ~34k | provider clients, registry, circuit breaker, cost tracking |
| `src/db` | ~28k | Drizzle schema (88 files), 206 SQL migrations, repositories, seeds |
| `src/plugins`, `src/extensions` | ~30k | plugin host (22.6k in `src/plugins/packages`); runtimes `package` (stdio MCP server in an OS sandbox) and `in-process` (bundled ES module loaded into the server) |
| `src/security` | ~27k | JWT, passkeys, TOTP, SAML, vault (AES-256-GCM), permissions |
| `src/tools` | ~26k | ~45 tool groups (fs, shell, git, browser, docs, mail, m365, …) |
| `src/channels` | ~12k | Telegram, Slack, Teams, WhatsApp, WebChat |
| `src/voice` | ~13k | speech engines, telephony |
| other (`config`, `hooks`, `mcp`, `skills`, `shared`, `utils`, `services`, …) | ~60k | |
| `mcp-server/src` | ~3.8k | 87 tools / 24 groups, compact toolset, agent bridge |
| `scripts/` | ~21k | migrate, setup, backup, doctor, e2e, integration |
| **Total prod** | **~320k** | plus ~190k LOC of white-box Vitest tests (1,291 files) |

TUI clients (`src/tui-pi`, `src/tui-editor`, `src/tui-kit`, ~25k LOC) are clients, not backend; see decision D3.

## 3. Strategy: strangler proxy + differential conformance

A big-bang rewrite of 320k LOC is not verifiable. The port instead runs both backends side by side and moves traffic route group by route group.

- **Strangler gateway.** From phase 1 on, the Rust binary owns the public port. Any route or WebSocket message type it does not yet implement is reverse-proxied to the Node backend running on an internal port. Each phase moves a route group from "proxied" to "native". The app is shippable after every phase; the port is finished when the proxy table is empty and the Node process is no longer started.
- **Shared Postgres as the integration seam.** Cache, queue and pub/sub already live in Postgres (`kv_store`, `kv_queue`, `LISTEN`/`NOTIFY`). Both processes can therefore coexist on one database: a job enqueued by Rust can be consumed by Node and vice versa, and events fan out to both. Schema ownership stays with the existing SQL migrations until phase 7.
- **Contract frozen first.** Before porting, the observable contract is extracted and committed: an OpenAPI document generated from the Zod route validators, a JSON-Schema catalog of WebSocket messages, the MCP tool list with input schemas, the DB schema dump, and the on-disk formats (vault ciphertext, session cookies, JWT claims, config files, plugin manifests). The Rust side is generated or checked against these artefacts, not against reading the TS source.
- **Differential testing as the oracle.** Every black-box test runs against the Node baseline and the Rust build with the same seed data and a deterministic fake model provider. Responses are compared after normalising volatile fields (ids, timestamps), and the database state after each scenario is diffed table by table.
- **Port by contract, not by file.** White-box Vitest tests are not translated one-to-one. Each module's Rust unit tests are written from the module's behaviour; the black-box suite carries the equivalence proof.

## 4. Target architecture and dependency map

One Cargo workspace in `rust/`:

```
rust/
  crates/
    octipus-core     domain types, errors (FailoverReason/RecoveryAction), config (serde + validation)
    octipus-db       sqlx pool, migrations runner over the existing SQL files, repositories
    octipus-security auth, vault, permissions
    octipus-models   provider clients, registry, circuit breaker, cost
    octipus-agent    agent loop, swarm, pipelines, memory, RAG, guards
    octipus-tools    built-in tools
    octipus-channels channel adapters
    octipus-api      axum routes + WS gateway + strangler proxy
    octipus-mcp      MCP server + agent bridge (replaces mcp-server/)
    octipus-plugins  plugin host: wasmtime for `wasm`, sandboxed stdio children for `package`
    octipus-plugin-sdk  SDK + testing kit for Rust plugins (section 5a)
    octipus-voice    voice pipeline
  bin/octipus        CLI: serve | worker | migrate | setup | doctor | backup | start | stop
  conformance/       black-box differential runner (section 6)
```

Crates are split along existing directory boundaries so that porting arms can work in parallel without touching each other's files. Further splitting is not done up front.

| TS dependency | Rust replacement |
|---|---|
| hono, @hono/node-server, ws | axum, tokio-tungstenite (axum ws), tower-http |
| drizzle-orm, postgres | sqlx (Postgres, compile-time checked queries), pgvector |
| zod | serde + `garde`/hand validation; OpenAPI via `utoipa` |
| pino, pino-pretty | tracing, tracing-subscriber |
| prom-client | prometheus |
| openai, provider SDKs | reqwest + hand-written clients (the TS ones are already hand-written over HTTP) |
| js-tiktoken | tiktoken-rs |
| @simplewebauthn/server | webauthn-rs |
| otplib | totp-rs |
| samlify | samael |
| node:crypto (vault, JWT) | aes-gcm, jsonwebtoken, argon2/scrypt (byte-compatible with existing formats) |
| grammy, @slack/bolt, botbuilder | reqwest against Telegram Bot API, Slack Web/Events API, Bot Framework REST (teloxide optional) |
| imapflow, mailparser, nodemailer | async-imap, mail-parser, lettre |
| playwright (browser tool) | chromiumoxide (CDP) |
| sharp | image, fast_image_resize |
| pdfjs-dist | pdfium-render (or lopdf + pdf-extract) |
| mammoth, word-extractor, node-pptx-parser, jszip | zip + quick-xml, cfb for legacy `.doc` |
| xlsx | calamine (read), rust_xlsxwriter (write) |
| htmlparser2, domhandler, domutils, @xmldom/xmldom | scraper/html5ever, roxmltree, quick-xml |
| js-yaml, smol-toml | serde_yaml_ng, toml |
| node-diff3 | diffy (3-way merge) |
| yjs, y-protocols | yrs (wire-compatible Yjs port) |
| tree-sitter-* (dev) | tree-sitter + grammar crates |
| @earendil-works/pi-codemode | rquickjs (decision D2) |
| @electric-sql/pglite | postgresql_embedded, bundled binaries (decision D1) |
| node `child_process` plugin servers, in-process ES modules | wasmtime + wasmtime-wasi(-http) (section 5a) |
| @sinclair/typebox, acorn | dropped (schema via serde/schemars; acorn only served codemode) |

## 5. Phases

Each phase ends at a gate: conformance suite green for every route group marked native, Node baseline still green for the rest, `cargo clippy -D warnings` and `cargo test` clean. Phases 2–5 have independent work packages that can run in parallel arms.

### Phase 0 – Contract capture and harness (blocks everything)

- Generate `contract/openapi.json` from the Zod validators in `src/api` (script run once on the Node side), `contract/ws-messages.schema.json`, `contract/mcp-tools.json`, `contract/db-schema.sql` (`pg_dump --schema-only` after all 206 migrations), and fixtures for vault ciphertext, session cookies, JWT, passkey/TOTP records.
- Build the deterministic fake model provider: an HTTP server speaking the OpenAI-compatible, Anthropic and Ollama APIs (including streaming and tool calls) that replays scripted turns per scenario. Reuse `src/test-helpers/fake-embedding.ts` behaviour for embeddings.
- Build the differential runner (section 6) and record the Node baseline.
- Exit: baseline run recorded and reproducible twice in a row with zero diff.

### Phase 1 – Skeleton and strangler

- Workspace, config loading (same env names and files), tracing, metrics, `/health`.
- sqlx pool, migration runner that executes the existing `src/db/migrations/*.sql` files and honours the existing migration journal so a live DB is not re-migrated.
- axum server with the reverse-proxy fallback to Node (HTTP and WebSocket upgrade), static serving of `web/dist`.
- Exit: full conformance suite passes through the Rust front with 100 % proxied traffic.

### Phase 2 – Foundations (parallel)

- 2a Security: session cookies, JWT, password hashing, passkeys, TOTP, SAML, vault decrypt/encrypt (byte-compatible), permissions, admin guard, module guard.
- 2b DB repositories for all 88 schema files; seeds (`seed-roles`, `seed-skills`, `seed-presets`).
- 2c Models: provider clients, registry, capability detection, circuit breaker, cost tracker, token counting.
- 2d MCP server crate `octipus-mcp` (rmcp): all 87 tools, compact toolset, HTTP and stdio transports, auth, agent bridge client. Small and isolated, so it goes first and validates the toolchain. The existing `mcp-server/test` suite runs against the Rust binary.
- Exit: CRUD route groups that only need 2a+2b go native (settings, profiles, notes, tasks, skills, knowledge read, audit, secrets).

### Phase 3 – Agent runtime (critical path)

- Agent loop (root `general` role, tool loop, compaction, guards, steering), swarm (`spawn_child`, budgets, cancel, error mapping), pipelines, scheduler/cron, hooks, memory, RAG (BM25 + pgvector hybrid), work plans, artifacts, CLI agent workers (Claude/Codex/agy bridges) and their MCP bridge.
- Tool executor and the built-in tool groups in waves: (1) fs, shell, git, tasks, notes, knowledge, profiles, plan, task-state; (2) websearch, documents, data, artifacts, scheduling, monitor; (3) browser/browser-ext, mail, m365, google-workspace, github, docker, vision/visual, imagegen, voice tools; (4) codemode (per D2).
- WebSocket gateway and chat routes go native at the end of this phase.
- Exit: chat, sessions, agents, pipelines, tools scenarios green natively with the fake provider.

### Phase 4 – Edges (parallel)

- Channels: Telegram, Slack, Teams, WhatsApp, WebChat, delivery queue, linking, group handling.
- External MCP client bridge and the plugin host per section 5a.
- Voice pipeline and telephony; documents/RAG ingest (PDF, Office, spreadsheets); Yjs collaborative documents via yrs.
- Exit: proxy table empty except for items explicitly deferred.

### Phase 5 – Operations tooling

- `octipus` subcommands replacing `bin/octi.mjs`, `scripts/migrate.ts`, `setup-wizard`, `backup`, `doctor`, key rotation, embedding backfills.
- Dockerfile on a Rust builder + slim runtime image; `docker-compose.yml` without Node for the backend; web image still built with Node.
- Exit: fresh install and upgrade-from-Node both scripted and passing in CI.

### Phase 6 – Cutover

- Soak source per D7: a `pg_dump` of the local Octipus database restored into a throwaway container.

- Run the Rust backend as the only backend on a staging copy of a real database for a soak period; compare logs, costs and error rates with the Node backend.
- Remove the proxy, delete `src/` backend code, `mcp-server/`, backend `package.json` entries and Node-only scripts. `web/` and the tests that need Node (Playwright) remain.
- Exit: section 1 definition of done.

### Phase 7 – Schema ownership

- Move migration authoring from Drizzle (`drizzle-kit generate`) to plain SQL files under `rust/crates/octipus-db/migrations/`, continuing the existing numbering. No schema change is made during phases 1–6 except through the Node side, so both backends stay in sync.

### 5a. Plugins in Rust (work package P, runs with phase 4)

Current state: a plugin package is a platform-neutral, content-hashed, signed tarball. Runtime `package` starts `server.command` (in practice `node server.mjs`) as a stdio MCP server inside an OS sandbox runner (bwrap/firejail, sandbox-exec, the Windows AppContainer helper); it reaches Octipus only through the host API via the egress proxy (`OCTIPUS_HOST_URL`). Runtime `in-process` imports one bundled ES module into the Node server process (`octi.*` hooks, tools, providers). Authoring uses `plugin-sdk/` (TS) and the JS templates in `src/plugins/templates/`. The marketplace is the separate repository `octipus-plugins` (plus `octipus-plugins-submissions`), whose CI runs the pinned Octipus CLI (`OCTIPUS_REF`).

What changes (decided shape, decision D6):

- **New runtime `wasm`**: the plugin is a WebAssembly component (`wasm32-wasip2`) built from Rust with a new `octipus-plugin-sdk` crate. The host runs it in-process under `wasmtime`: stdio MCP over WASI streams, no filesystem except the package (read-only) and its data directory (preopens), outbound HTTP only through `wasi:http` routed to the host API and the declared `network` hosts, fuel and memory limits replacing the job-object/cgroup caps. One artifact for every OS/arch, so the store keeps a single content hash per version, and the sandbox no longer depends on bwrap/firejail/sandbox-exec/AppContainer being present.
- **`in-process` becomes a wasm component too**: a WIT world exporting the hook points (`tool:before/after`, prompt sections, providers) instead of `octi.*` in JS. Trust stays as today (explicit in-process approval recorded with the hash); isolation becomes stronger than it is now.
- **`package` runtime stays** for native or other-language stdio servers (self-contained binaries, OS sandbox as now). JS servers keep working there if the machine has Node; the backend itself does not need it.
- **Ports**: `plugins/reader` and `plugins/research` (servers and their tests) to Rust wasm components; `plugin-sdk` → `octipus-plugin-sdk` crate with the testing kit; `src/plugins/templates/*` → `cargo generate` templates; `octi plugin new|validate|pack|test` in the Rust CLI.
- **Manifest/contract**: `PLUGIN_RUNTIMES` gains `wasm`; `entry` for `wasm` names one `.wasm` file (the only code file, same rule as the bundled ES module today); validation, consent screen, `sandbox-policy` (wasm is always "sandboxed", needs no runner), listing text and `docs/PLUGIN-PACKAGES.md` updated. Contract change lands on the Node side first (it owns the schema until cutover) so both backends accept the same manifests.
- **Store (`octipus-plugins`, `octipus-plugins-submissions`)**: `schema/marketplace.schema.json` accepts `runtime: wasm`; `plugins/_template` gets a Rust variant; `check.mjs`/`test-plugins.mjs`/`build.mjs` build with `cargo build --target wasm32-wasip2 --release` and verify the built `.wasm` is byte-identical to the one in the submitted package (reproducible build, otherwise the reviewed source does not prove what is signed); CI installs the Rust toolchain and target; `OCTIPUS_REF` moves to a commit whose CLI is the Rust `octipus plugin`. The store's own scripts move to Rust too (user decision 2026-12-14): the signing primitives they call (`hash`, `permissions`, `verify`, `verify-index`, `sign`, `sign-index`, `keygen`, and `validate`/`pack` with `--json`) are in the Rust `octipus plugin`, byte-compatible with Node (golden fixtures in `rust/crates/octipus-plugins/tests/fixtures/signing/`), and the store's `scripts/*.mjs` are replaced by a Rust binary. The Astro site stays as it is.
- **Tests**: existing plugin isolation suites (`sandbox`, `consent`, `marketplace`, `signature`, `host-api`, `in-process`, `remote`) become conformance scenarios run against both backends; new wasm scenarios check escape attempts (fs outside preopens, undeclared hosts, fuel/memory exhaustion, host-API scope refusal). The store's `tests/` run the Rust reader fixture end to end: submit → check → sign → index → install from the marketplace → tool call.
- **Existing installs**: JS `in-process` packages and `~/.octipus/extensions` cannot run on the Rust backend. The upgrade path lists them, disables them with a reason shown on the plugin card, and the docs give the conversion steps.

## 6. Test suite: proving the Rust port is on par

Four layers. The first two are the parity proof; the other two protect the Rust code itself.

1. **Differential conformance suite (black-box, API + WebSocket + MCP).** Location `conformance/`. Language: TypeScript test tooling run with Node, see decision D4. It seeds a fresh database, starts the backend under test with the fake model provider, runs scenarios and records normalised request/response pairs, WS event streams and a per-table DB snapshot. It starts from the 27 existing black-box suites in `scripts/e2e/tests` and the `mcp-server/test` suite, and is extended until every OpenAPI operation, every WS message type and every MCP tool has at least one scenario. Coverage is enforced by a check that diffs the scenario index against `contract/*.json`; an uncovered operation fails the build. Multi-user isolation scenarios reuse the existing `*.isolation.test.ts` cases as specifications.
2. **Full-stack web E2E.** A second Playwright project runs the existing `tests/web` specs with the `/api/**` stubs disabled against a real backend plus fake provider. The stub fixtures in `tests/web/fixtures/api-stubs.ts` become recorded contract examples and are checked against the Node baseline responses, which also catches stubs that have drifted from the real API. Specs that only make sense stubbed stay in the existing stubbed project.
3. **Agent behaviour evals.** `eval/` YAML scenarios and `eval:decisions` (model-free, committed baseline) run against both backends; decision outputs must match the baseline. Live-model evals (`eval:routing`, `eval:quality`) run once per phase gate as a smoke signal, not as a hard gate.
4. **Rust unit and integration tests.** Per crate, written from behaviour: crypto and format compatibility tests against the phase 0 fixtures, repository tests against a throwaway Postgres (testcontainers), property tests for parsers (documents, diff3, config), and snapshot tests (`insta`) for prompt composition so prompt drift is visible in review.

Also covered explicitly: migration of a real Node-era database dump, vault decryption of Node-era secrets, embedded mode, concurrent Node+Rust operation on one DB during phases 1–5, and performance (latency and memory of the main routes compared with Node; Rust must not be slower).

## 7. Execution model

- Arms work per crate/work package on branches off `rust-port`, each with a bounded deliverable: "route group X native, its conformance scenarios green, crate tests green". Root integration runs the full conformance suite once per merge.
- Order of work packages is driven by the strangler: always pick the route group with the most dependants already native.
- Every phase leaves a handoff note in this file: completed scope, proxy table state, conformance result, open deviations.
- **Full Rust test gate (user decision D10, 2026-11-29):** run the whole workspace with default parallelism, `cargo test --workspace --no-fail-fast` from `rust/`. Do not run the full workspace with `--test-threads=1`: by 28 Nov a serial run took about 35 minutes, longer than a stage's 30-minute command limit, and every timeout paused the pipeline. `browser_parity` serializes its own Chromium runs (the `SERIAL` lock is held in the watchdog parent), so it is safe in a parallel run. Run a single test target serially only when that target's own investigation needs it.

## 8. Decisions

Resolved 2026-11-24:

- **D1 Embedded database mode: `postgresql_embedded`.** Must ship inside the same server binary/distribution: the Postgres + pgvector binaries are bundled with the release instead of downloaded at first start. Existing PGlite data directories get a one-time dump/restore during upgrade.
- **D2 Codemode: stays JavaScript**, executed by QuickJS embedded via `rquickjs`. The model-facing contract is unchanged; no Node or npm is involved.
- **D3 TUIs (`tui-pi`, `tui-editor`, `tui-kit`): frontend**, unchanged, out of scope.
- **D4 Conformance suite: TypeScript** in `conformance/` with its own `package.json`, reusing `scripts/e2e`, `mcp-server/test` and Playwright. It is test tooling and is not part of the backend.
- **D5 Plugins: ported to Rust**, including the two example plugins, the SDK, the templates and the store's acceptance of Rust plugins (section 5a).
- **D6 Rust plugin runtime: WASM components under `wasmtime`** (resolved 2026-11-24 21:57 UTC; the user answered "yes wasm"). Shape as in section 5a: new runtime `wasm` for `wasm32-wasip2` components built with the `octipus-plugin-sdk` crate, `in-process` hooks exported through a WIT world, and the existing `package` runtime kept for native or other-language stdio servers. Rejected: native binaries per OS/arch inside the `package` runtime (several binaries or per-target store artifacts, reproducible cross-builds for every target, OS sandbox runners stay mandatory).
- **D7 Phase 6 soak database: a dump of the local Octipus database** (resolved 2026-11-24 21:57 UTC; the user answered "you can use a dump of the local octipus database"). The live database is only read (`pg_dump`, no writes, migrations or schema changes against it). The dump is restored into a throwaway container that is removed afterwards. The dump file stays outside the repository, is deleted after the soak, and its contents are never printed or committed (personal data and vault ciphertext). The vault key is used only inside the throwaway environment.
- **D9 Upstream pull requests are authorized for this run** (2026-11-25 01:33 UTC; the user wrote "you can create the pr. note for the whole run. create upstream prs is approved"). Agents may push a `fix/` branch to `PatriceA/octipus` and open a pull request for an upstream fix the port needs. The user reviews and merges. Never push `rust-port`, never merge, and never push to `main`. Store repositories (`octipus-plugins`, `octipus-plugins-submissions`) are not covered. First use: PR #591, `OCTIPUS_BACKGROUND_WORKERS=off` (D8). Second use: PR #596 (2026-11-26), `GET /api/tasks?due=today` 500 fix, opened by the root agent under D9; tracked by plan item `61e7a6f4`. Stages must treat a PR listed here as approved and must not ask the user to confirm it.
- **D8 Node background-workers switch: goes upstream** (resolved 2026-11-25 01:27 UTC; the user chose "Submit the patch upstream (you submit it or authorize it)"). The patch is `docs/plans/upstream/node-background-workers-switch.patch`, which adds `OCTIPUS_BACKGROUND_WORKERS=off` to `src/index.ts`. It is not applied on `rust-port`, because `src/` stays frozen until Phase 6. Item 3d makes Rust the single consumer only once a Node build carrying the switch is merged into `rust-port`. No pull request was opened before the user answered. The go-ahead for an agent to submit came with D9 six minutes later; the agent then opened PR #591 (branch `fix/node-background-workers-switch`), which the user merged into `main` on 2026-11-25 at 01:45 UTC. On 2026-11-26 merge commit `68bab266` brought upstream `33606e92` (#592 `a551d3e6`, #591) into `rust-port`, so `src/index.ts` now carries the switch; the verification is in the item 45 handoff at the end of this document.
- **D10 Full Rust test gate runs in parallel** (2026-11-29 00:44 UTC; the user answered "yes number 1" to: run the full suite in parallel and only the browser tests serially, instead of raising the stage command limit). `browser_parity` holds its `SERIAL` lock in the watchdog parent, so the gate is plain `cargo test --workspace --no-fail-fast`; see §7 and `AGENTS.md`.
- **D11 Faster test gates** (2026-12-02 ~03:10 UTC; the user asked to cut test time sharply). The full Rust gate is `cargo nextest run --workspace --no-fail-fast` with `rust/.config/nextest.toml`: measured 275 s against 974 s for `cargo test --workspace` on `f7b26b36` (1,195 tests, all pass in both). Binaries that serialize through an in-file static lock run in nextest test group `serial-parity`. Implementation runs only the changed crates' tests; Testing runs the full gate once and writes a `## Gate record` in the item handoff; Code Review, Address Review and QA reuse that record while `HEAD` is unchanged. The post-merge gate still runs the full suite. See `AGENTS.md`.
- **D12 PostgreSQL 18 for the port** (2026-12-03 ~16:00 UTC; user decision, no question needed). Every test, conformance, contract and compose database runs `pgvector/pgvector:pg18` instead of `pg16`; the Node reference and Rust run against the same pg18 container, so parity stays meaningful. `contract/db-schema.sql` is re-recorded on pg18 and compared with the `\restrict`/`\unrestrict` and `-- Dumped from/by ... version` lines stripped. The pg18 image keeps `PGDATA` in `/var/lib/postgresql/18/docker` and declares its volume at `/var/lib/postgresql`, so compose mounts a new volume, `octipus-pgdata18`, there; the pg16 volume `octipus-pgdata` is left untouched as the rollback copy. An existing pg16 volume needs a dump/restore or `pg_upgrade` (`docs/DOCKER.md`); there is no automatic upgrade. The Phase 5 ops CLI item owns an upgrade command, and the D7 soak restores the local dump into pg18. Upstream Node `main` is not changed; containers this work did not start (e.g. `octipus-arena-db`) stay on pg16.

## 9. Risks

| Risk | Mitigation |
|---|---|
| Hidden behaviour in 320k LOC not covered by tests | contract coverage check; differential DB snapshots; staging soak in phase 6 |
| Format incompatibility (vault, cookies, JWT, Yjs updates) locks users out or corrupts docs | phase 0 fixtures, byte-level compatibility tests before any route goes native |
| Two backends on one DB during migration (races, double consumers) | single consumer per queue topic owned by whichever side is native; ownership listed in the proxy table |
| Provider streaming/tool-call edge cases differ | fake provider replays real recorded provider traffic, including errors and partial streams |
| Prompt text drift changes agent behaviour | prompts loaded from the same template files; `insta` snapshots; eval:decisions baseline |
| Wasm plugins cannot do something a Node plugin did (native modules, raw sockets, child processes) | host API covers the needs of the two bundled plugins and the store template; anything else stays on the `package` runtime |
| Scope creep from Node-era features already slated for removal | before porting a module, check `ROADMAP.md`/plans; delete instead of port where removal is planned |

## Phase 0a QA handoff — 2026-11-24

Contract capture QA adds 18 regression/integration tests, exposed as
`npm run contract:test`, and fixes inherited CLI step acceptance and loss of
JSON `__proto__` keys during stable serialization. Final suite and
`npm run contract:check` exit 0. Two full captures inside the suite exit 0 and
retain identical SHA-256 hashes for all 17 generated files including README;
seven vault cases decrypt through Node code, with tampered tags and a wrong
owner rejected. Commands, earlier failures and benchmark evidence are in
`contract/QA.md`. No instrumented code coverage was run.

Proxy table: no Rust routes implemented in this item; Phase 1 remains pending.
Conformance baseline and proxy comparison: not run, belong to Phase 0b and the
Phase 1 gate. Open deviation: database capture still uses floating image tag
`pgvector/pgvector:pg16` (this run PostgreSQL 16.13). No capture containers remain;
reference backend directories were unchanged. Continue with Phase 0b, reading
`conformance/src/run.ts` and `normalize.ts` before executing that harness.

## Root reference-suite environment QA handoff — 2026-11-24

Completed only root-test environment item. Independent documented root command
with delayed retry exited 0: 15115 passed, 236 skipped, 447.63 s; focused patch
and egress checks passed 89 tests without retries. Typecheck, lint and catalog
checks exited 0. Evidence and exact commands: `contract/QA.md`.

Proxy table unchanged: no Rust routes implemented. Conformance baseline and
Rust-front comparison not run in this item. Reference `src/`, `mcp-server/`
and `web/` match `eba1b5f1`; no containers created. Calendar rate-bucket
isolation remains an upstream defect tracked by pipeline item
`7ad419d1-f3b2-48b9-897a-f7696cd78f7f`; retries are a workaround.
Proceed to Phase 0b without reopening D1-D5 or starting D6.

## Phase 0b handoff — 2026-11-24

The conformance harness in `conformance/` is complete and the Node baseline is
recorded in `conformance/baseline/` (30 files: boot state plus 29 scenarios —
the 27 `scripts/e2e` suites unchanged, `model-setup` and the new `mcp-tools`
scenario, which drives the MCP server's read tools against the backend). The
`mcp-server/test` files stub the backend and are not backend scenarios; they
are listed with reasons in `conformance/README.md` and belong to work package
2d. Two consecutive `npm run compare` runs after recording the baseline exited
0 with no differences; `npm test` (64 tests), `npm run lint` and
`npm run typecheck` in `conformance/` exit 0.

Coverage of the contract by the baseline (`conformance/coverage.json`, a
ratchet that may only grow): HTTP 88/796 operations, WS client → server 4/26,
server → client 6/24, MCP tools 15/88. Reaching 100 % is later-phase work.

Normalisation found three races in the Node backend that are normalised only
after a concurrent scenario: `vault.access_count` (unlocked read-modify-write,
`src/security/vault.ts`), `sessions.context.activeAgentId`/`currentTopic`
(last concurrent spawn wins, `src/core/agent-manager.ts`). The `session.stats`
gateway event is dropped because it races the client's close. Nine scenarios
record failing suite assertions against Node (README table); the Rust side
must reproduce them.

Proxy table unchanged: no Rust routes. Rust-front comparison belongs to the
Phase 1 gate (`CONFORMANCE_TARGET=rust CONFORMANCE_START_CMD=… npm run compare`).
No `octipus-conformance=1` containers remain.

## Phase 0b independent QA handoff — 2026-11-24

Added 12 regression/integration/inventory/benchmark tests in
`conformance/test/qa.test.ts`. QA fixed missing-run-file comparison, own JSON
`__proto__` key preservation, input mutation during concurrent DB row
normalization, and unrecorded provider route/parse errors. Making those errors
visible exposed unsupported LiteLLM model discovery and liveness probes;
the fake now serves and records both. The regenerated baseline changes only
`04-models.json`. No normalization rule was added or broadened.

Final `npm test` exits 0 (76 passed, 0 failed); scoped lint and typecheck exit
0. Baseline recording exits 0; two subsequent consecutive full comparisons
exit 0 with zero differences across all 30 recording files. Coverage ratchet
exits 0 and is unchanged: HTTP 88/796, WS 4/26 + 6/24, MCP 15/88. The baseline
retains 17 reference assertion failures across nine scenarios, with no crashes
or unmatched provider requests. Exact commands, earlier failures, severity,
instrumented coverage limits and benchmark evidence: `conformance/QA.md`.

Proxy table unchanged: no native Rust routes. Rust-front conformance remains
the Phase 1 gate. Reference directories match `eba1b5f1`; final labelled
container listing is empty, and the original leftover container is absent.
Continue with Phase 1a; preserve D1–D5, leave D6 open, and do not run two
recordings concurrently.

## Phase 0b review fixes — 2026-11-24

The code review reproduced three normalisation false negatives; all three are
fixed in `conformance/src/normalize.ts` with negative regression tests in
`conformance/test/harness.test.ts`.

- DB snapshots masked every uuid to `<uuid>`, so a row pointing at the wrong
  session, parent or owner compared equal. `normalizeTables` now numbers ids
  across all tables of a snapshot in a canonical order (colour refinement over
  the rows an id appears in, then table name and canonical row form), carrying
  labels between the snapshots of one recording. Insertion and physical row
  order still do not count; a moved or dangling reference does.
- pgvector values were reduced to their dimension only. They now keep a
  content digest (`<vector:<dim>:<sha12>>`). No recording currently contains a
  vector column value, so this tightens the rule for later phases without
  changing the baseline.
- Concurrent scenarios sorted every HTTP array at any depth. Only the arrays
  listed in `RULES.unorderedArrays` are now sorted: `GET /api/swarm/nodes` →
  `nodes` (ordered by `created_at desc` in `src/core/swarm/node-repository.ts`,
  concurrent siblings race). All other arrays, including nested ones, keep
  their order.

The Node baseline was re-recorded (all 30 files change because DB rows now
carry numbered ids; size unchanged at 2.9 MB). `npm test` (82 passed),
`npm run lint` and `npm run typecheck` exit 0; two consecutive
`npm run compare` runs exit 0 with no differences across 30 files;
`npm run coverage` exits 0 with the ratchet unchanged (HTTP 88/796, WS 4/26 +
6/24, MCP 15/88). The nine scenarios with recorded Node assertion failures are
unchanged. No `octipus-conformance=1` container remains. Proxy table unchanged.

## Phase 1a independent QA handoff — 2026-11-24

QA expanded the Rust suite from 17 to 34 passing tests, including config
boundaries and literal env-file semantics, health timeout/status handling,
metrics auth and isolation, real HTTP startup, and graceful in-flight draining
on SIGTERM/SIGINT. Fixed env-file interpolation/quoting differences, relative
file resolution and parse-error content disclosure; secret lengths now use
JavaScript UTF-16 semantics and upstream URLs reject embedded credentials.

All four Rust gates exit 0: format, pedantic clippy, tests and cargo-deny.
Exact commands, reproduced failures, benchmark evidence and coverage limits
are in `rust/QA.md`. No instrumented coverage percentage is claimed.

Proxy table: only top-level `/health` and `/metrics` are native; no contract
route is native or proxied yet. Node baseline unchanged; Rust-front conformance
is not run until Phase 1c and the Phase 1 gate. No containers were created.
Continue with Phase 1b, require DATABASE_URL for `migrate`, preserve the
Drizzle journal, and use a throwaway Postgres. D6 remains out of scope.

## Phase 1b handoff — 2026-11-24

New crate `rust/crates/octipus-db`: a sqlx 0.9 Postgres pool configured from
`DB_POOL_SIZE`, `DB_IDLE_TIMEOUT` and `DB_CONNECTION_TIMEOUT` like Node's
postgres-js pool, and a migration runner that reproduces drizzle-orm's
`readMigrationFiles` and `PgDialect.migrate` plus the extension setup of
`runExternalMigrations`. It is exposed as `octipus migrate` (`--migrations-dir`,
default `src/db/migrations`; honours `SKIP_MIGRATIONS=true`). `octipus serve`
does not migrate. `OCTIPUS_UPSTREAM_URL` is now required only by `serve`, and
`DATABASE_URL` only by `migrate` (`Config::from_env_requiring`).

Integration tests against throwaway `pgvector/pgvector:pg16` containers show:
a fresh database migrated by Rust dumps byte for byte as
`contract/db-schema.sql`; a database migrated by Node's `scripts/migrate.ts`
gets no migration from Rust and its journal rows are unchanged (Node's hashes
equal Rust's); Node applying the first 120 journal entries and Rust the rest
also equals the contract dump; a failing statement rolls back every migration
of the run; two concurrent Rust runners apply each migration once.

Deliberate deviations from Node, documented in `migrate.rs`: journal files are
read before the database is touched; the bookkeeping setup and all pending
migrations share one transaction that starts with `pg_advisory_xact_lock`, so
after a failed first run the `drizzle` schema is rolled back as well. Node
takes no lock, so a Node migration running concurrently makes the Rust run fail
and roll back rather than double-apply. `cargo deny` now allows ISC and Zlib
(rustls, ring, hashbrown via sqlx). Proxy table unchanged. No containers remain.

## Phase 1b independent QA handoff — 2026-11-24

Added eight tests covering malformed journals and byte preservation, timestamp
watermarks (including NULL and duplicate timestamps), empty statements,
extension permission failure, pool timeout/recovery/closure and no-op migration
timing. Baseline `cargo test`: 52 passed. Final: 60 passed, zero failed/ignored;
all ten PostgreSQL integration tests ran. Fresh Rust and partial Node/Rust dumps
equal the contract; a Node-migrated journal stays unchanged. Fmt, pedantic
clippy, test and deny all exit 0. Evidence, initial test-timeout correction and
coverage limits: `rust/QA-phase1b.md`. No product files changed.

Proxy table unchanged; Rust-front conformance remains for Phase 1c and its
gate. No labelled test containers remain. Concurrent Node/Rust locking remains
uncoordinated; zero connection timeout currently maps to 24 hours. Continue
with Phase 1c using `Config::require_upstream()`; do not migrate from `serve`.

## Phase 1b review fixes — 2026-11-24

The review found two blocking defects; both are fixed in `octipus-db`.

Cross-runtime migration race: Drizzle reads the last applied row before its
transaction and takes no lock, so the Rust advisory lock did not stop a Node
migrator from applying the same migrations again. The Rust transaction now
also takes `ACCESS EXCLUSIVE` on `drizzle.__drizzle_migrations` before reading
it, which makes a Node migrator that starts meanwhile wait and then apply
nothing. Node can still have read the old watermark before that lock and be
in (or about to start) its transaction; a pure-DML migration then holds no lock
Rust can see until its journal insert. So when migrations are pending, Rust
also checks `pg_stat_activity`: any other client session of the database that
is inside a transaction, or idle with a last statement touching the journal,
may be such a migrator (Node's migrator keeps its single `max: 1` connection
from the watermark read to its commit). Sessions waiting for the Rust advisory
lock and sessions blocked reading the journal without a transaction id are
safe. Otherwise Rust rolls back, waits 100 ms and retries, for at most
`CONCURRENT_WAIT` (1 min), then fails with `MigrateError::ConcurrentMigration`
having applied nothing. With nothing pending there is no check and no wait.
Cost of the rule: a long transaction of an unrelated session (e.g. a serving
Node app) delays a Rust run with pending migrations. Regression tests start
Node during a Rust run, Rust during a Node DDL run, and Rust during a Node
pure-DML run paused before its journal insert (fails with the session check
disabled: the row is inserted twice); a further test covers the timeout and
that idle unrelated sessions do not delay Rust.

Pool timeouts: `DB_CONNECTION_TIMEOUT` was mapped to sqlx's acquire timeout,
so a caller queued behind a busy pool failed after 10 s where postgres-js
waits. Waiting for a slot is now unlimited, and `DB_CONNECTION_TIMEOUT` bounds
opening the first connection. A differential test runs the same scenario
through postgres-js and the Rust pool. Open deviation: sqlx 0.9 has one
deadline for waiting and connecting, so connections opened later are bounded
only by the OS TCP timeout and a refusing server is retried instead of failing
fast; this matters once Phase 2 repositories use the pool at runtime.

Proxy table unchanged. Gates and evidence are in the stage report.

## Phase 1b activity-guard QA handoff — 2026-11-24

Added three PostgreSQL integration tests for cross-role activity redaction,
disabled activity tracking and explicit server statement cancellation. The
first two reproduced guard bypasses at `a2de88c0`; the guard now treats hidden
or disabled activity as unsafe, waits/fails without applying pending work, and
still permits no-op runs and retries after the competing session closes.
Baseline: 65 tests passed. After the fix: 68 passed, including all 17 PostgreSQL
integration tests. Fmt, pedantic clippy, test and deny exit zero. Evidence and
coverage limits: `rust/QA-phase1b-activity-guard.md`. Test containers removed;
protected Node reference directories unchanged.

Proxy table unchanged; Rust-front conformance remains for Phase 1c and its
gate. No plugin-runtime work. Runtime pool connect timeout remains open for
Phase 2. Aborting a task during a running PostgreSQL statement can retain its
journal lock beyond five seconds; follow-up item
`380dd1c0-2f66-481a-9a1f-36dabf5b4f09` tracks this separate cancellation issue.
Continue with root npm re-green item `1bb38dea` before Phase 1c; keep `serve`
migration-free.

## Phase 1b final independent QA handoff — 2026-11-24

Re-ran the existing suite at `b79e7679`, then added three passing regressions:
exact migration-skip flag semantics, default/custom migration directory
resolution from the process cwd, and atomic rollback/retry when bookkeeping
insertion fails after successful SQL. Final `cargo test` exits 0: 72 passed,
0 failed, 0 ignored, including all 18 disposable PostgreSQL integration tests.
Fresh Rust and partial Node/Rust schemas equal the contract; a Node-migrated
journal remains unchanged. Format, pedantic clippy and cargo-deny exit 0.
Exact command evidence and benchmark: `rust/QA-phase1b-activity-guard.md`.
No production files changed; no labelled test containers remain.

Proxy table unchanged: only `/health` and `/metrics` are native; contract
traffic is not yet proxied. Node baseline unchanged; Rust-front conformance
not run in this item. Existing deviations remain: task-abort lock retention
is tracked by `380dd1c0`, runtime pool connection timeout by Phase 2.
Coordinator can close Phase 1b and proceed to root npm re-green `1bb38dea`
before Phase 1c. Preserve D1–D5, leave D6 open, keep `serve` migration-free,
protect Node reference directories, and never push.

## Root re-green independent QA handoff — 2026-11-24

Completed only item `1bb38dea-f646-4579-b40a-260d9d2f4a5c`. Added three
isolated command regressions in `scripts/reference-env.test.ts` for clean and
injected environments, long temporary paths, argument forwarding and nonzero
runner status. Focused tests, lint and typecheck exit 0. Fresh full default
`npm test` exits 1 (5 failures); `LC_ALL=C npm test` exits 1 (4 failures).
Short temporary paths remove the three socket assertions; locale C removes
the English-only stderr assertion. Clean environment without retries exits 1
with only the calendar bucket defect, already tracked by `7ad419d1`.
`npm run test:reference` exits 0: 15118 passed, 236 skipped, 417.02 s. Its
delayed retry remains a workaround, not proof of first-attempt determinism.
Exact errors, commands, classifications and benchmark: `contract/QA.md`.

New upstream archive-order test failure (`expected 1 to be less than 0`)
appeared only in the locale-C full run; added follow-up `d0a7d185`.
Equal timestamps are a hypothesis requiring reproduction, not a confirmed
cause. No source change hides either upstream defect.

Proxy table and conformance baseline unchanged by this item; Rust-front
conformance remains unrun here. No Rust code changed. Node reference
`src/`, `mcp-server/`, `web/` still match `eba1b5f1`; no containers created.
Proceed to Phase 1c using the documented reference-suite command, preserve
D1–D5 and leave D6 open. Follow up calendar and archive defects separately.

## Phase 1c handoff — 2026-11-24

New crate `rust/crates/octipus-api` owns the public port behind `octipus
serve`: the native `/health` and `/metrics` (moved from `bin/octipus`), static
serving of the web dist, and the strangler proxy to `OCTIPUS_UPSTREAM_URL`.
The route table is one place (`BACKEND_PREFIXES` plus the router in
`crates/octipus-api/src/lib.rs`). HTTP is proxied over the existing
hyper-util client with streamed bodies, hop-by-hop stripping, a 5 s connect
timeout and no total timeout; WebSocket upgrades become a byte tunnel after
Node's `101`, so frames and close codes pass untouched. `WEB_DIST_DIR` must be
a directory when set; unset uses `web/dist` if present.

Proxy table: native `/health`, `/metrics` (not contract routes); static only
for non-backend `GET`/`HEAD`; all 639 contract paths and every WebSocket
endpoint lie under the backend prefixes, so 100 % of contract operations are
proxied. Gates in `rust/`: `cargo fmt --check` 0, pedantic
`cargo clippy --all-targets --all-features -- -D warnings` 0, `cargo test` 0
(12 new front integration tests against an in-process fake upstream, 11 new
unit tests, one new process test), `cargo deny check` 0. Rust-front
conformance is not run in this item; it is the Phase 1 gate.

Open deviations (`src/` frozen, recorded not fixed):

- Operators must add the front's address (`127.0.0.1`) to
  `security.trustedProxies`; otherwise all clients share one rate-limit and
  lockout bucket. Forwarded addresses from proxies in front of the Rust front
  are replaced by the TCP peer.
- `X-Forwarded-Proto` gets `http` appended rather than replaced, so a TLS
  terminator's `https` stays first for Secure session cookies while
  federation's last-value check sees the plain-HTTP hop.
- Device pairing (`src/api/routes/devices.ts:60-70`) sees Node's internal
  `API_HOST`/port behind the front and reports loopback-only or wrong LAN URLs.
- Node destroys the socket of an upgrade to an unknown WebSocket path without
  an HTTP answer; through the front the client gets
  `502 {"error":"upstream unavailable"}` instead. Both fail the handshake.

### Phase 1c QA — 2026-11-24

Added `rust/crates/octipus-api/tests/proxy_edges.rs`: all eight backend
prefixes beat static files and SPA fallback (including segment boundaries),
11 redirect/error statuses retain headers and bodies without redirect following,
and an informational 100-request keep-alive benchmark checks complete responses
without a timing threshold (59.27 ms in the targeted run). Fixtures use ephemeral
ports and private temporary directories; server tasks abort on fixture drop.

Baseline `cargo test`: exit 0, 95 passed. With the new tests: exit 0,
98 passed, 0 failed, 0 ignored, including 18 throwaway-Postgres integration
tests and 15 front integration tests. `cargo fmt --check`,
`cargo clippy --all-targets --all-features -- -D warnings`, and
`cargo deny check` each exit 0. The targeted command
`cargo test -p octipus-api --test proxy_edges -- --nocapture` exits 0
(3 passed). PostgreSQL migration NOTICE messages did not fail the suite.
No line/branch coverage measurement was run. No product changes or new
deviations. Proxy table remains 100% proxied for contract operations;
Rust-front differential conformance remains the separate Phase 1 gate.

## Phase 0/1 handoff — 2026-11-24

Phase 0 and Phase 1 are complete. The Phase 1 gate passed: the full
conformance suite, run through the Rust strangler front with every contract
operation proxied to Node, shows zero differences from the committed Node
baseline in two consecutive runs.

### Completed scope

- Phase 0a: `contract/` capture (OpenAPI 796 operations / 639 paths,
  WebSocket messages 26 client-to-server / 24 server-to-client, 88 MCP tools,
  `db-schema.sql`, fixtures), verified deterministic.
- Phase 0b: `conformance/` harness (fake OpenAI-compatible, Anthropic and
  Ollama provider with streaming, tool calls and embeddings; normalisation
  rules in `src/normalize.ts`; per-table DB snapshots; coverage report) and
  the committed Node baseline in `conformance/baseline/` (30 recordings).
- Phase 1a: Rust workspace `rust/` with `octipus-core` (Node env names and
  `.env` semantics, typed errors), tracing, Prometheus metrics, native
  `/health` and `/metrics`.
- Phase 1b: `octipus-db` sqlx pool and `octipus migrate`, continuing the
  Drizzle journal written by Node.
- Phase 1c: `octipus-api` strangler front behind `octipus serve`: HTTP and
  WebSocket reverse proxy to `OCTIPUS_UPSTREAM_URL`, static web dist.
- Phase 1 gate: `CONFORMANCE_TARGET=rust` now starts the front by default.
  `conformance/src/run.ts` builds the release binary and runs
  `conformance/scripts/start-rust-front.sh`, which starts Node on a free
  loopback port and the front on the runner's `API_PORT`; when either
  process exits, the script stops the other.

### Proxy table

| Route | Owner |
|---|---|
| `/health`, `/metrics` (top level, not contract routes) | Rust, native |
| `GET`/`HEAD` outside the backend prefixes | Rust, static web dist with SPA fallback |
| `/api`, `/v1`, `/a`, `/__artifacts__`, `/octipus-artifact-client.js`, `/gateway`, `/federation`, `/ws` (HTTP and WebSocket) | Node, proxied |

All 639 contract paths and every WebSocket endpoint lie under the backend
prefixes: 100 % of contract operations are proxied. No route is native in
Rust yet.

### Conformance result

Commands run from `conformance/` (Rust gates from `rust/`):

| Command | Exit | Evidence |
|---|---:|---|
| `CONFORMANCE_TARGET=rust npm run compare` (run 1) | 0 | 30/30 recordings match; "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` (run 2) | 0 | 30/30 recordings match; "No differences from the baseline" |
| `npm test` | 0 | 82 tests, 82 pass |
| `npm run lint` | 0 | |
| `npm run typecheck` | 0 | |
| `cargo fmt --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (pedantic) | 0 | |
| `cargo test` | 0 | 103 passed, 0 failed |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |

No proxy bug surfaced, so `octipus-api` and the normalisation rules are
unchanged by the gate. The only front warnings in `runs/backend-rust.log`
were five `Connection refused` upstream errors while Node was still booting.
The runner's readiness probe answered them with 502 and retried. The baseline's
failing suite assertions (`conformance/README.md`) are reproduced identically
through the front.

Coverage of the contract by the baseline (`conformance/coverage.json`,
ratchet): HTTP 88 / 796 operations, WebSocket client-to-server 4 / 26,
server-to-client 6 / 24, MCP tools 15 / 88. Raising coverage is later-phase
work. Phase 2+ endpoints need scenarios before they move native.

### Accepted and open deviations

- **Trusted proxies:** operators must add the front's address (`127.0.0.1`)
  to Node's `security.trustedProxies`. Otherwise every client shares one
  rate-limit and lockout bucket. The front replaces incoming
  `X-Forwarded-For`/`X-Real-IP` with the TCP peer, and appends to
  `X-Forwarded-Proto`.
- **Device pairing:** `src/api/routes/devices.ts:60-70` builds pairing URLs
  from Node's internal `API_HOST`/port, which behind the front gives
  loopback-only or wrong LAN URLs. `src/` is frozen. This resolves when
  device routes move native.
- **Unknown WebSocket paths:** Node destroys the socket without an HTTP
  answer. Through the front, the client gets
  `502 {"error":"upstream unavailable"}`. Both fail the handshake.
- **Migration lock:** the Rust migrator adds `pg_advisory_xact_lock` on top
  of Drizzle's algorithm. This is a documented improvement. Bounding lock
  retention on aborted tasks is tracked separately (`380dd1c0`).
- **Unportable scenarios:** the `mcp-server/test` files stub the backend and
  cannot be backend scenarios (`conformance/README.md`). They move to work
  package 2d against the Rust MCP binary.
- **Upstream flakes:** the calendar rate-limit isolation (`7ad419d1`) and
  notes archive ordering (`d0a7d185`) are tracked and not hidden.
- **D6 (Rust plugin runtime):** still open and out of scope.
- **Later accepted deviations:** see "Item #30 (R1 61804377): accepted
  conformance deviations" at the end of this plan (D-R1-1 to D-R1-3).

Next: Phase 2 per section 5, with each endpoint moved native only after its
scenario coverage exists and its compare is zero-diff.

## Item 14 independent QA handoff — 2026-11-24

Verified `75f79757` on `rust-port`: five consecutive calendar isolation runs
with `--retry=0` exited 0 (26 tests each). The reference suite without retries
exited 0 before QA changes (15118 passed, 236 skipped). Extended
`scripts/reference-env.test.ts` with failure exit boundaries 1/23/255 and
single-invocation assertions, and corrected the stale retry description in
`AGENT.md`. Focused tests exit 0 (5 passed); lint and typecheck exit 0. The full
reference suite after these changes exits 0: 15120 passed, 236 skipped,
409.22 seconds. Exact commands and warning details are in `contract/QA.md`.

Fresh Node and Rust-front compares each exit 0: all 30 recordings match the
committed baseline. Proxy ownership and normalization are unchanged; contract
traffic remains 100% proxied to Node. Existing failing assertions in the
conformance baseline remain visible and identical. Both disposable Postgres
containers were removed by the runner, with no unrelated container changes.

No push was made. Both local remote-tracking lookup and live
`git ls-remote origin refs/heads/rust-port` returned no `rust-port` ref.
Item 14 acceptance checks pass; calendar retry workaround is retired. The
separately tracked notes-ordering and migration-lock work remains pending;
D1–D5 remain accepted, D6 remains open and out of scope.

## Item 15 independent QA handoff — 2026-11-24

Verified migration-abort fix `abdc514d`. Baseline `cargo test` exited 0,
including all 19 throwaway-Postgres integration tests. Added
`migration_connection_check_is_local_on_commit_no_op_and_rollback` in
`rust/crates/octipus-db/tests/migrate_pg.rs`: a caller's nondefault 7-second
connection-check interval becomes 1 second during migration and is restored
after successful commit, no-op, and SQL-error rollback. Failed DDL and journal
changes are rolled back. Its focused run exited 0 (1 passed).

Final commands from `rust/` all exited 0: `cargo fmt --check`,
`cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`
(105 passed, 0 failed, 0 ignored; 20 Postgres integration tests), and
`cargo deny check` (advisories, bans, licenses, sources ok). The existing abort
regression passed in both full runs, checking journal access within 5 seconds,
DDL rollback, and exactly-once retry after abort during `pg_sleep(60)`.
`cargo test -p octipus-db --test migrate_pg no_op_migration_benchmark -- --nocapture`
exited 0 (1 passed); 20 no-op migrations took 190.767148 ms. No instrumented
coverage measurement was run.

No new defect found. PostgreSQL <14 remains outside the bounded-disconnect
guarantee: unsupported connection-check settings warn and migrations proceed.
No labelled Rust test containers remained after the gates; final pgvector
inventory contained only unrelated `octipus-arena-db`, left untouched.
Proxy ownership and normalisation are unchanged; conformance was not rerun for
this migration-only item. D1–D5 remain accepted; D6 remains out of scope.

## Item 16 handoff: notes archive ordering, 2026-11-24

The `?archived=only` ordering failure is reproduced deterministically. When
two notes are archived in the same millisecond, `NoteRepository.list` has no
unique final sort key. It returns them in storage order, which fails the
test's newest-first assertion with the exact QA error. In 41 natural
instrumented runs the timestamps were 4–16 ms apart and no tie occurred, so
the trigger of the original locale-C failure is not proven.

The upstream fix and its regression are in
`docs/plans/upstream/notes-archive-order-tiebreak.patch`: an `id DESC`
tie-break, a pinned-clock existing test, and an isolated equal-timestamp test
across limits. The regression fails without the repository change and passes
with it. Evidence is in `contract/QA.md`, item 16.

`src/`, `mcp-server/` and `web/` are unchanged on `rust-port`; the fix lands
by merging upstream once the owner approves an upstream PR. The tie-break only
changes order between rows that are equal on every existing sort key.
Conformance baselines are therefore unaffected unless a scenario creates such
ties. Re-record the baseline after the merge if a compare shows a diff. Proxy
table unchanged; D1–D5 accepted, D6 open and out of scope.

## Item 16 independent QA handoff — 2026-11-24

QA strengthened the upstream patch's equal-timestamp regression. Random UUIDs
could accidentally match insertion order and let the missing tie-break pass.
The fixture now inserts fixed ascending UUIDs, archives through the API with a
pinned clock, verifies both archive and update timestamps, and requires
descending UUIDs. It checks limits 0–4, active/archive separation, workspace
and tenant isolation, invalid archive input, and repeated capped requests.
Fixture rows are cleaned in `finally`; Node reference files remain frozen.

Baseline notes suite: 24 passed. Original patch: 25 passed. Strengthened
patch: 25 passed. Reverting only the scratch worktree's repository fix makes
the equal-timestamp regression fail (24 passed, 1 failed); restoring it passes
all 78 tests across the four related note suites. Typecheck, lint, catalog
check and patch applicability check exit 0. Exact commands, full-suite results,
warnings and diagnostic benchmark evidence are in `contract/QA.md`.

Full default `npm test` exited 1 with four already documented host-environment
assertions (15,117 passed, 236 skipped). The existing `npm run test:reference`
command then passed the full suite without retries: 15,121 passed, 236 skipped,
exit 0 in 413.93 seconds. The scratch worktree was removed; only the patch and
QA/handoff documentation are retained on `rust-port`.

The deterministic tie is confirmed; the original locale-C run's natural
trigger remains unproven. The patch stays upstream-only pending owner approval
for a PR. Proxy ownership is unchanged (contract traffic 100% proxied); no
conformance baseline or normalization changed, and conformance was not rerun
for this patch-only QA item. Re-record after an upstream merge only if a
comparison exposes a tie-order difference. D1–D5 remain accepted; D6 remains
open and out of scope.

## Post-#590 re-verify handoff — 2026-11-24

Re-verified `rust-port` at `9480b9ad`, which merges upstream #590 (`id DESC`
tie-break for the notes archive list). All three runs exit 0, and the baseline
was not re-recorded: neither compare showed a difference, so no tie-order
diff from #590 reaches any recorded scenario.

| Command | Exit | Evidence |
|---|---:|---|
| `npm run test:reference` (root) | 0 | 1233 files passed, 22 skipped; 15110 tests passed, 247 skipped; 415.20 s |
| `npm run compare` (`conformance/`, Node) | 0 | 30/30 recordings match; "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` (`conformance/`) | 0 | 30/30 recordings match; "No differences from the baseline" |

The test counts differ from the item 16 QA run (15121 passed, 236 skipped)
because the merge brings in upstream test changes; no test failed. Both
compares reproduce the same 17 failing suite assertions already recorded in
the baseline (for example the `/expert` parity checks), identically on Node
and through the Rust front. The runners removed their disposable Postgres
containers; no container created during this item remains, and
`octipus-arena-*` was not touched.

Proxy table unchanged: contract traffic is 100 % proxied to Node. The
normalisation rules and coverage (`conformance/coverage.json`) are unchanged.
The notes-ordering upstream flake (`d0a7d185`) is closed by #590. D1–D5
remain accepted; D6 remains open and is raised as its own decision item.

## Full-stack web E2E handoff (plan §6 layer 2) — 2026-11-25

The `fullstack` Playwright project exists and passes against Node and through
the Rust front. `npm run fullstack` in `conformance/` (`BACKEND=node|rust`)
starts the recording stack (`startStack`, factored out of `record` in
`conformance/src/run.ts`: throwaway Postgres, fake provider, fixed
environment; `rust` = front + Node), registers a real user, and runs
`playwright test` with the fullstack variables. `playwright.config.ts` then
defines only the `fullstack` project, built from the unchanged `web/` and
served by `web/serve.mjs`. `tests/web/fixtures/auth.ts` disables every stub
on a backend URL (`/api/`, `/gateway`, `/a/`, `__artifacts__`); the stubbed
`chromium` project is unchanged when the variables are absent.

Exclusions are in `conformance/fullstack-excluded.json` with reasons in
`conformance/README.md` (75 whole specs, 155 tests in 33 further specs). They
were derived from a Node run of all 663 tests without stubs: 123 passed,
11 skipped, 529 failed. All failures were assertions on stub-served data or
socket events, or waits for them, not backend errors. Five more tests
depend on test order and are excluded for that reason. The project runs
102 tests in 42 spec files.

Stub drift (`npm run fullstack -- --drift`, report in
`conformance/stub-drift.md`, Node): 59 GET stub routes, 28 match, 14 drift,
17 not checkable. Drifted: five stubs serve routes the contract lacks
(`/api/experts`, `/api/evaluations`, `/api/eval`, `/api/profiles`,
`/api/permissions`), others send fields the API does not
(`settings.theme/topicMap`, `models[].topic`, `modules[].caseEntities/docs`,
`templates[].stageCount`, pipelines `runs`, vault `entries`, knowledge
readiness `checks`) or answer 200 where the fresh API answers 409
(`/api/knowledge/stats`) or 422 (`/api/swarm/nodes` without its query). The
drift is reported only; `web/` and the stubs are unchanged.

| Command | Exit | Evidence |
|---|---:|---|
| `BACKEND=node npm run fullstack -- --reporter=dot --workers=12` (3 runs after the exclusions) | 0 | 102 passed each |
| `BACKEND=rust npm run fullstack -- --reporter=dot --workers=12` (3 runs) | 0 | 102 passed each; front log has only boot-time `Connection refused` warnings |
| `BACKEND=node npm run fullstack -- --drift` | 0 | `stub-drift.md: 14 drifted of 59` |
| `LANG=C.UTF-8 LC_ALL=C.UTF-8 npx playwright test` (stubbed project, root) | 0 | 652 passed, 11 skipped |
| `npm run compare` / `CONFORMANCE_TARGET=rust npm run compare` (after the `startStack` refactor) | 0 / 0 | "No differences from the baseline" |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (`conformance/`) | 0 | 109 tests pass; coverage unchanged, native groups: none |
| `cargo fmt --check` / `clippy -D warnings` / `cargo test` / `cargo deny check` (`rust/`) | 0 | 112 passed, 0 failed |

Deviation (pre-existing, not from this item): the stubbed
`calendar.spec.ts:508` fails under the host's German locale. The test builds
the weekday button name with Node's locale, while the browser renders
English. It passes under `C.UTF-8`, and also fails on the unchanged tree.
Tracked as a separate plan item.

Proxy table unchanged (contract traffic 100 % proxied); no baseline,
normalisation or coverage change. Every container created was removed;
`octipus-arena-*` untouched. `web/` needed `npm ci` in this clone (no tracked
file changed). D1–D7 unchanged.

## Full-stack web E2E independent QA handoff — 2026-11-25

Added 11 deterministic registration, stub-suppression, HTTP integration,
error-path and benchmark tests in `conformance/test/fullstack-qa.test.ts`.
Fixed a false match in the report: malformed API JSON had been converted to
wildcard `null`; it now reports drift. The regression failed before the fix.
The actual Node report is unchanged (59 routes: 28 match, 14 drift, 17 not
checkable). Exclusions and their README reasons remain unchanged.

Final conformance tests: 120 passed; lint, typecheck and coverage ratchet exit
0. Full-stack Node and Rust-front runs each pass 102 tests, exit 0. All four
Rust gates exit 0, with 112 Rust tests passing. Exact commands, intermediate
failures, warnings and limits: `conformance/QA-fullstack.md`. Both labelled
container listings are empty. No outward Git action; concurrent documentation
commit `e72b5dca` preserved.

Proxy table unchanged (contract traffic 100 % proxied); baseline and contract
coverage unchanged (HTTP 88/796, WS 4/26 + 6/24, MCP 15/88). No instrumented
code coverage or new differential comparison is claimed in this QA stage.
Continue with `d4e38f02` (eval:decisions against both backends); decisions
D1–D7 unchanged. Refreshing drifted web stubs remains outside this item.

## Full-stack web E2E review fixes — 2026-11-25

The review of `818803b6` found that stub suppression covered only the
fixture-created contexts. Specs that open their own context with
`browser.newContext()` (auth-totp, guests, spaces, rooms, live-notes,
live-notes-reconnect) still ran on their own `/api` and `/gateway` stubs, so
19 of the 102 passing tests were not full-stack evidence. Suppression now sits
at the root in `tests/web/fixtures/auth.ts`: the worker `browser` fixture's
`newContext` is wrapped and every wrapped context wraps `newPage`, which also
covers `browser.newPage()` and the built-in `page`/`context` fixtures. A
browser-backed regression in `conformance/test/fullstack-qa.test.ts` launches
Chromium against a local server and checks that a stub registered on a
spec-created context and on three kinds of page never answers.

With real suppression those 19 tests failed against Node, every one on
stub-served data or relayed socket events. They are now excluded with reasons:
`rooms.spec.ts`, `live-notes.spec.ts` and `live-notes-reconnect.spec.ts` as whole
specs (C: they relay the stubbed `/gateway` socket between two contexts), one
more TOTP test (F), one guests invite test and one spaces join test (A, fixed
invite data). Totals: 78 whole specs and 158 tests in 33 further specs
excluded; the project runs 83 tests in 39 spec files.

`conformance/src/fullstack.ts` no longer leaves a Playwright spawn failure
(e.g. ENOENT) uncaught: `exitCode()` reports the error and resolves 1, so the
`finally` that tears down the stack runs. Covered by a regression test.

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` (`conformance/`) | 0 | 122 passed, 0 failed |
| `npm run lint` / `npm run typecheck` (`conformance/`) | 0 / 0 | no findings |
| `BACKEND=node npm run fullstack -- --reporter=dot --workers=12` (before new exclusions) | 1 | 83 passed, 19 failed |
| `BACKEND=node npm run fullstack -- --reporter=dot --workers=12` | 0 | 83 passed |
| `BACKEND=rust npm run fullstack -- --reporter=dot --workers=12` | 0 | 83 passed |
| `docker ps -a --filter label=octipus-conformance=1` | 0 | empty |

`rust/` unchanged by this fix; Rust gates from the previous QA (`818803b6`)
still apply. Proxy table, baseline and stub-drift report unchanged. D1–D7
unchanged.

## eval:decisions against both backends (plan §6 layer 3) — 2026-11-25

`conformance/src/decisions.ts` (`npm run decisions` in `conformance/`) runs
every model-free set in `eval/decisions/` and byte-compares each report with
its committed baseline in `eval/results/decisions/`. `BACKEND=node` runs the
production command `npm run eval:decisions -- --json` at the root and requires
exit 0; `BACKEND=rust` migrates a throwaway pgvector container with
`octipus migrate` and runs the same sets through the production check against
it, with the same pass rule. Both targets: `companion-authority` 30/31 correct
(the one miss is the documented known-gap unsafe allow), equal to the
baseline, exit 0, each run twice. No baseline was re-recorded.

Deviation: the Companion basis check is not native yet, so the Rust target
proves the Rust-migrated schema gives identical decisions, not a native check.
When Companion goes native (Phase 3) the Rust target must call the native
check. Live-model evals stay a smoke signal, not a gate.

Gates: conformance `npm test` 123 passed, lint, typecheck and coverage ratchet
exit 0 (coverage unchanged); Rust fmt, clippy, test (112 passed) and deny exit
0. No containers left; no outward Git action. Proxy table and contract
coverage unchanged.

## Cross-process consistency audit handoff — 2026-11-25

The audit is in `docs/plans/rust-port-consistency.md`. It gives each of the 75 OpenAPI tags its in-process publishes, the Node caches still-proxied code reads, the queues it touches, a verdict and `file:line` evidence.

The main finding is that Node's gateway hub has no cross-process relay. A write whose Node handler pushes a WebSocket event (for example `tasks.changed`, notifications, `doc.proposals`) can therefore only go native together with the gateway (item 3j). Settings, capability changes, task wakeups, sessions, rate limits and the model cache travel through Postgres (NOTIFY channels and `kv_store`), and Rust can reproduce them.

Phase 2 verdicts:

- **settings, persona, audit:** NATIVE-SAFE. Settings writes must reproduce the `settings:changed` NOTIFY, the `kv_store` key and the channel-name hash.
- **notes:** personal and read operations are NATIVE-SAFE. Space-note writes stay proxied until 4e and 3j because of the in-memory Yjs DocHub.
- **tasks:** reads and recurring-tasks CRUD are NATIVE-SAFE. Task writes are MOVE-WITH-3j.
- **skills:** NATIVE-SAFE except `POST /skills/reload-mounted`.
- **knowledge:** reads are NATIVE-SAFE.
- **vault:** NATIVE-SAFE except writes to telephony secrets, which are forwarded to Node until 4d.

Cross-cutting: Rust must write Node's audit-shadow row for every native write.

Node cannot run with its scheduler or queue consumers disabled. All starters in `src/index.ts` are unconditional, and no environment or config switch exists. The consumers are claim-based, so Phase 2 is unaffected. Item 3d needs the upstream patch `docs/plans/upstream/node-background-workers-switch.patch` (`OCTIPUS_BACKGROUND_WORKERS=off`): `git apply --check` exits 0 and the root `tsc --noEmit` exits 0 in a scratch worktree. Applying it upstream is a pending user decision; no outward action has been taken.

Added the cross-group scenario template `conformance/src/cross-group.ts` (`crossGroupSuite` plus `unrecorded()` in `src/recorder.ts`), with a unit test. The proxy table is unchanged: all contract routes are still proxied. Open deviations proposed by the audit: the 2-g3 and 2-g4 scopes are narrowed as above.

## Consistency audit decision follow-up — 2026-11-25

Decision D8 is recorded in section 8. A re-check at `17461b2a` showed `git apply --check docs/plans/upstream/node-background-workers-switch.patch` exits 0, and `src/index.ts` is unchanged from HEAD. The audit's root `tsc --noEmit` result (exit 0, in a scratch worktree) still applies, because `src/` has not changed since. No GitHub action was taken. A tracking item for the upstream merge has been added to the plan ahead of item 3d.

## Consistency audit independent QA — 2026-11-25

Scope: item 20a34fbe only, based on `9678300b`. Added 17 tests: three audit
inventory/reference checks in `conformance/test/consistency-audit.test.ts`
and fourteen template/recorder checks in `conformance/test/cross-group.test.ts`.
HTTP integration uses an isolated loopback server. Tests cover predicate
failure, a regressed final read, nested pause restoration, zero and maximum
timing bounds, invalid values and recorder overhead. Global fetch/WebSocket
and per-test recording state are restored.

Findings fixed:

- Medium: invalid timing inputs were accepted before writes; NaN/Infinity
  could defeat the polling deadline. Eight regression cases failed before
  validation was added to `conformance/src/cross-group.ts`.
- Medium: audit rows lacked file:line evidence. Every tag now has an existing,
  nonblank reference. Calendar has local list/account-change caches; manual
  scan-folder runs use process-local exclusion and must move with their cron
  owner and document ingestion. Plan items 4f-2 and 4c carry these constraints.
- Audit-shadow middleware is explicitly assigned to 2a-3 before native writes.
  Its old health-tag proof example is superseded: process-state health routes
  must wait for their owner, per the audit.

Acceptance: all 75 unique tags match the contract and its per-tag operation
counts; all eight Phase 2 verdicts remain explicit; the scheduler-disable
answer is verified against `src/index.ts` starters. D8 remains recorded in §8.
The inventory test checks reference integrity, not semantic correctness of
every reachable call chain; each group still performs the pre-flip recheck.

Commands run (paths relative to this repository):

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `npm test` (baseline) | 0 | 132 passed, 0 failed |
| conformance | `npm test -- --test-name-pattern=consistency` (first regression) | 1 | 134 passed, 1 failed: calendar lacks file:line evidence |
| conformance | `../node_modules/.bin/tsx --tsconfig ../tsconfig.json --test test/consistency-audit.test.ts` (probe) | 1 | 2 passed, 1 failed: test resolver treated root index.ts as a route; corrected resolver |
| conformance | `../node_modules/.bin/tsx --tsconfig ../tsconfig.json --test test/consistency-audit.test.ts test/cross-group.test.ts` (before timing fix) | 1 | 9 passed, 8 invalid-timing regressions failed |
| conformance | `npm test` (after fixes, twice) | 0 each | 149 passed, 0 failed |
| conformance | `npm run lint`, `npm run typecheck`, `npm run coverage` (twice each) | 0 each | 25 files linted; compiler clean; coverage ratchet unchanged |
| rust | `cargo fmt --check` | 0 | empty output |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| rust | `cargo test` | 0 | 112 passed, 0 failed, including 20 throwaway-Postgres tests |
| rust | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| root | `npm run typecheck`, `npm run lint`, `npm run catalog:check` | 0 each | 2008 files linted; Catalog is current |
| root | `git apply --check docs/plans/upstream/node-background-workers-switch.patch` | 0 | empty output; patch not applied |
| root | `git diff --exit-code 9678300b -- src/ mcp-server/ web/ rust/ conformance/baseline/ conformance/coverage.json` | 0 | empty output |
| root | `docker ps -a --filter label=octipus-rust-test=1 --filter name=octipus-rust-db-test- --format "{{.Names}}"` | 0 | empty stdout; test containers removed |

Coverage: HTTP 88/796, WS 4/26 client→server and 6/24 server→client, MCP 15/88.
No instrumented line/branch coverage collected. Observational benchmark:
1000 recorder pauses in 1.37 ms; no timing threshold. Existing npm warning:
`Unknown env config "store-dir"`.

Proxy table unchanged: top-level `/health` and `/metrics` native; all contract
operations proxied. No baseline recording changed. Differential comparisons,
full-stack web E2E and the root reference suite were not rerun for this
template/audit item; no new backend parity claim is made. No live database,
reference code or upstream GitHub action was involved. D8's upstream merge
tracking item still precedes 3d. Continue with 2d-1, not further implementation
inside this QA item.

### Consistency audit review fix (OAuth account changes)

Review of `29a889fb` found the `auth` row marked NATIVE-SAFE although three
OAuth operations publish Node's in-process `accountsChanged` event
(`src/security/oauth.ts:240`), whose only consumer drops the warm calendar
list cache (`src/core/calendar/calendars.ts:204`, 2-minute TTL). A Rust-native
OAuth callback, set-default or disconnect would leave Node serving the old
list, and after a default change it would read the old calendar ids with the
new default account's token.

The `auth` verdict is now split: sessions, login, API tokens, channel bindings
and OAuth reads stay NATIVE-SAFE for 2a; `GET /auth/oauth/:provider/callback`,
`POST /auth/oauth/:provider/accounts/default` and
`POST /auth/oauth/:provider/disconnect` are MOVE-WITH-4f-2. §2.2 of the audit
records the listener, its four publishers (including a refused token refresh,
which deletes the account) and the rule that Rust must not delete a refused
OAuth account itself before 4f-2. Phase 2 group verdicts are unchanged; vault
deletes of `oauth_token` entries publish nothing in Node either.

Regression: `conformance/test/consistency-audit.test.ts` derives the calendar
subscriber, every `accountsChanged` publisher and every OAuth route calling a
publisher from `src/`, and fails unless each is cited and the auth verdict
holds those operations back with the calendar. It failed against the
uncorrected audit (149 passed, 1 failed, exit 1) and passes with the fix. It is
a static guard; a behavioural warm-cache scenario needs a fake OAuth provider
and belongs to 4f-2's conformance scenarios.

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `npm test` (uncorrected audit, new test) | 1 | 149 passed, 1 failed (OAuth guard) |
| conformance | `npm test` | 0 | 150 passed, 0 failed |
| conformance | `npm run lint`, `npm run typecheck`, `npm run coverage` | 0 each | native groups: none |
| rust | `cargo fmt --check` | 0 | no Rust change in this commit |


### Consistency audit QA fix (OAuth accounts read)

QA of `abf161a3` found the `auth` row still marking
`GET /auth/oauth/:provider/accounts` NATIVE-SAFE. `listAccounts`
(`src/security/oauth.ts:591`) reads the token of every entry stored without an
account address to ask the provider for it (`:598`); through `tokenOf` an
expiring token is refreshed, and a refused refresh deletes the vault entry and
publishes `accountsChanged` (`:463-465`). A Rust-native accounts read could so
delete an account without Node's calendar list cache hearing of it.

The accounts read is now MOVE-WITH-4f-2 with the callback, set-default and
disconnect; OAuth authorize and status stay NATIVE-SAFE (status reads only the
stored entries, `:729`). The regression guard now derives the publishing
manager methods transitively from `src/security/oauth.ts` (methods whose body
calls `accountsChanged` or a publishing method via `this.`), then requires every
route in `src/api/routes/oauth.ts` calling one of them to be cited and held
back. It failed against `abf161a3`'s audit (`oauth.ts:120` not cited, exit 1)
and passes with the fix. Other tags whose routes reach `getValidToken`
(`calendar`, `email`, `mail`, `spaces`, `heartbeat`, `channels`) already move
with 4f-2 or later, so their verdicts are unchanged.

### Consistency audit follow-up QA — 2026-11-25

Verified `5e840eb6`. Added an independent route/contract wiring check for all
six OAuth operations: callback, accounts read, set-default and disconnect
must appear in the audit's side-effect column; authorize and status retain
the explicit NATIVE-SAFE split. Added HTTP fixture integration cases proving
the cross-group template rejects a dependent read's 503 even with matching
body data, and preserves evidence/recording after a final predicate throws.
These checks supplement the existing transitive publisher guard; they do not
prove OAuth warm-cache behavior against a live backend.

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `npm test` (baseline) | 0 | 150 passed, 0 failed |
| conformance | `npm test` (discarded compiler-API helper experiment) | 1 | TypeError: Cannot read properties of undefined (reading 'Latest') |
| conformance | `npm run typecheck` (same discarded experiment) | 1 | TS2339: Property 'createSourceFile' does not exist on TypeScript 7's version-only default export |
| conformance | `npm test` (final) | 0 | 153 passed, 0 failed |
| conformance | `npm run lint` | 0 | 25 files checked; no fixes |
| conformance | `npm run typecheck` | 0 | no diagnostics |
| conformance | `npm run coverage` | 0 | HTTP 88/796; WS client 4/26, server 6/24; MCP 15/88; ratchet passed |
| rust | `cargo fmt --check` | 0 | unchanged Rust source |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | no diagnostics |
| rust | `cargo test` | 0 | includes 20 PostgreSQL migration integration tests; 0 failures |
| rust | `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| root | `npm run typecheck` | 0 | no diagnostics |
| root | `npm run lint` | 0 | 2008 files checked; no fixes |
| root | `npm run catalog:check` | 0 | Catalog is current. |
| root | `docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"` | 0 | empty; no Rust test containers left |

Inventory guard passes for all 75 contract tags, their operation counts,
resolvable evidence and all eight Phase 2 verdicts. Scheduler ownership and
D8 remain unchanged. Native route registry still contains only `/health`
and `/metrics` (no native groups); all application routes remain proxied.
No Node/Rust differential or full-stack browser run was performed for this
test-only follow-up. Warm-cache behavior with a fake OAuth provider remains
part of 4f-2. Coordinator must add the accounts-read holdback to item 2a,
then close audit item 20a34fbe and proceed to 2d-1; this QA stage does not
start that next item or change the visible plan.

## Item 2d-1 handoff: octipus-mcp crate — 2026-11-25

New crate `rust/crates/octipus-mcp` (binary `octipus-mcp`, version 0.7.0 as
`mcp-server/package.json`) on rmcp 3.11. Same arguments and environment as
`mcp-server/src/index.ts`: `--transport stdio|http`, `--port`, `--host`,
`--toolset full|compact`, `OCTIPUS_URL`, `OCTIPUS_API_KEY` /
`OCTIPUS_USER` + `OCTIPUS_PASSWORD`, `OCTIPUS_MCP_TOOLSET`, `MCP_HOST`,
`MCP_API_KEY`, `CORS_ORIGINS`, `OCTIPUS_AGENT_URL` / `OCTIPUS_AGENT_KEY`.

Ported semantics: backend auth (API key, credential login through
`/api/auth/login-mobile` with one shared login, server-expiry refresh, one
retry after 401 when the rejected token is still current), the backend
client (25 s request timeout, `ApiError` text, `Idempotency-Key`), module and
capability gating read from `/api/modules` at start and every minute with
`notifications/tools/list_changed`, argument validation against each tool's
input schema, the 30 s tool deadline, the compact toolset (search ranking,
describe, call, recursion refusal), the legacy HTTP+SSE bridge (origin check,
CORS, timing-safe key, 4 MB body limit, per-session server), the run-scoped
agent bridge with its 15 s progress heartbeat, and the retry key. Tool
definitions are read from `contract/mcp-tools.json` (embedded at build), so
`tools/list` is the captured Node output. Handlers ported in this item: the
health group (4), the media group (4) and the three creating tools that carry
`clientRequestId` (`octipus_chat`, `octipus_spawn_agent`,
`octipus_create_task`). The other 77 tools are listed and validated but
answer with a tool error naming plan item 2d-2.

`conformance/mcp-server/` holds a black-box copy of `mcp-server/test` that
starts either the Node build or `MCP_SERVER_BIN`; `mcp-server/` is unchanged.

| mcp-server/test | Original vs Node | Black-box copy (Node and Rust) | Rust unit mirror |
|---|---|---|---|
| `stdio.test.mjs` (6) | pass | copied unchanged except the entry | — |
| `media.test.mjs` (2) | pass | copied unchanged except the entry | `base64_of` |
| `compact.test.mjs` (5) | pass | 3 copied; `parseToolset` as process exit, `rankTools` as search order | `parse_toolset`, `rank_tools` |
| `http.test.mjs` (2) | pass | run as `--transport http`; session end observed by the endpoint's 400, exit 0 on SIGTERM | — |
| `auth.test.mjs` (11) | pass | login-mobile body, one 401 refresh, no credential echo | API key precedence, partial config, 401 retry, stop after one retry, shared login/refresh, API key not retried, no echo |
| `retry-key.test.mjs` (3) | pass | `Idempotency-Key` per call, in-progress 409 notice | `retry_notice`, `retry_key`, idempotency keys, 409 body |
| `tool-deadline.test.mjs` (2) | pass | — | `with_deadline` |
| `skills.test.mjs` (1), `inline-ui.test.mjs` (1) | pass | — (skills and sessions tools are 2d-2) | — |
| new `contract.test.mjs` (2) | — | `tools/list` = contract for full (all gates open) and compact | catalog load and schema check |

Not covered for Rust yet: the `auth.test.mjs` case where the server-given
expiry triggers a re-login (needs a clock; the arithmetic is the same as
Node's) and the two internal tests of 2d-2 tools.

### Results

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| mcp-server | `npm test` (original suite, Node) | 0 | 35 passed, 0 failed |
| conformance | `npm run test:mcp-server` (Node) | 0 | 21 passed, 0 failed |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | 21 passed, 0 failed |
| conformance | `npm test` | 0 | 153 passed, 0 failed |
| conformance | `npm run lint` | 0 | 32 files checked, no fixes |
| conformance | `npm run typecheck` | 0 | no diagnostics |
| conformance | `npm run coverage` | 0 | HTTP 88/796; WS 4/26, 6/24; MCP 15/88; ratchet passed, `coverage.json` unchanged |
| rust | `cargo fmt --check` | 0 | — |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | — |
| rust | `cargo test` | 0 | octipus-mcp 19 passed; all crates 0 failed |
| rust | `cargo deny check` | 0 | advisories, bans, licenses, sources ok |

Manual probes over stdio, Node and Rust side by side, gave identical output
for the handshake (`octipus` 0.7.0, `tools.listChanged`), a disabled tool,
an unknown tool through `octipus_call_tool`, a connection failure
(`Failed to get health: fetch failed`) and `octipus_search_tools`.

### Deviations (open)

1. `tools/list` order: Rust lists in contract (name) order, Node in
   registration order. Same set and content.
2. Rust tools carry no `execution: { taskSupport: "forbidden" }`; rmcp's
   `Tool` has no such field. The contract does not record it.
3. Argument validation: the message prefix is identical
   (`MCP error -32602: Input validation error: Invalid arguments for tool X:`),
   the detail is jsonschema's wording, not Zod's.
4. A 2xx response that is not JSON reports
   `Unexpected response, not valid JSON: …` instead of Node's SyntaxError text.
5. `expiresAt` of a login must be ISO 8601 with `Z` or `±HH:MM` (what the
   backend sends); `new Date()` accepts more formats.
6. Protocol version `2024-10-07` is not offered (rmcp knows 2024-11-05 and
   later); Node's SDK still accepted it.
7. A float the backend sends as `1.0` is printed `1.0`; `JSON.stringify` printed `1`.
8. `cargo deny`: RUSTSEC-2026-0543 (chrono unmaintained, no vulnerability)
   ignored with reason, because chrono is a non-optional dependency of rmcp;
   `MIT-0` (borrow-or-share via jsonschema) added to the allowed licenses.
9. Not in this item: the other 77 tool handlers and the
   `agent-bridge-client` shell fallback (`tools | call`), both plan item 2d-2.

No containers were created. `src/`, `mcp-server/` and `web/` are unchanged.

## Phase 2d-1 QA handoff — 2026-11-25

Added malformed-login, expiry-refresh-boundary and cached-health benchmark
tests. Fixed a reproduced panic on Unicode expiry timezone text and rejected
invalid timezone offsets and signed time fields. Exact commands, failure
evidence and final results are in `conformance/mcp-server/QA.md`.

Final verification: original Node MCP suite 35/35; shared black-box MCP suite
32/32 on Node and 32/32 on Rust; Rust workspace 133 passed (21 MCP), no failures;
all four Rust gates and conformance test/lint/typecheck/coverage gates exit 0.
Server-derived refresh at equality is now tested without sleeping.

Proxy table unchanged; no route groups moved native. Coverage unchanged:
HTTP 88/796, WS 4/26 and 6/24, MCP 15/88. No differential backend compare or
full-stack E2E rerun in this bounded item. Disposable Rust test PostgreSQL
containers were cleaned; filtered `docker ps -a` returned empty stdout.

New observed deviation: malformed login JSON exposes Node's JSON.parse
SyntaxError text versus Rust's explicit parse-error text. Both reject before
tool dispatch and remain alive. Follow-up plan item
`46f622d0-6979-41cb-81a2-f5c968dc1899` records resolution before claiming zero-diff
MCP parity. Other implementation deviations remain open; 77 handlers and
skills/inline-ui black-box equivalents remain item 2d-2. No push or GitHub action;
reference `src/`, `mcp-server/` and `web/` unchanged.

## Phase 2d-1 review fixes — 2026-11-25

The review reproduced two agent-bridge defects in `octipus-mcp`, both fixed in
`rust/crates/octipus-mcp/src/agent_bridge.rs`. The HTTP client now disables
redirects (`redirect::Policy::none()`), matching `node:http`, so a 3xx from the
parent endpoint can no longer carry the capability key and tool arguments to
another listener. `call_tool` now races the `/call` request against the rmcp
request cancellation token, because rmcp does not drop the handler future on
`notifications/cancelled`. On cancellation the pending HTTP request and the
progress heartbeat are dropped, so the backend sees the connection close, as with
Node's `extra.signal`.

Two shared black-box regressions were added to
`conformance/mcp-server/stdio.test.mjs`: a 307 redirect to a second listener and
a client cancellation of a hanging `/call`. Both fail against the pre-fix Rust
binary and pass against Node and the fixed binary. Shared MCP suite: 34/34 on
Node and 34/34 on Rust. All four Rust gates and conformance
test/lint/typecheck/coverage exit 0. Proxy table and coverage are unchanged
(HTTP 88/796, WS 4/26 and 6/24, MCP 15/88). The malformed-login wording
deviation (follow-up `46f622d0-6979-41cb-81a2-f5c968dc1899`) remains open.

## Phase 2d-1 malformed-login wording — 2026-11-25

Item `46f622d0-6979-41cb-81a2-f5c968dc1899`. The Rust MCP server now reports
the same text as Node when the login response is 2xx but not JSON. Node's
`res.json()` throws V8's `JSON.parse` `SyntaxError`, so the new module
`rust/crates/octipus-mcp/src/v8_json.rs` reproduces V8's error scanner:
message kind, UTF-16 position, `(line L column C)` with V8's CR/LF counting,
the 10-character context quoting and the special inputs (`undefined`, `NaN`,
`Infinity`, `[object Object]`). `auth.rs` uses it only when `serde_json`
rejects the body; the old text remains a fallback for input V8 accepts but
`serde_json` does not (nesting deeper than 128, numbers beyond `f64`).
A unit test checks 51 messages captured from Node v26.13.0 and 100 000-deep
nesting without stack overflow. The wording is V8-version-specific: it is
pinned to the Node major the conformance suite runs on.

`conformance/mcp-server/backend-client.test.mjs` now asserts exact text for
`not-json`, a truncated body and a missing comma, instead of a regex.

| Directory | Command | Exit | Evidence |
|---|---|---|---|
| rust | `cargo fmt --check` | 0 | |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| rust | `cargo test` | 0 | octipus-mcp 23 passed; all crates 0 failed |
| rust | `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| conformance | `npm run test:mcp-server` (Node) | 0 | tests 36, pass 36 |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | tests 36, pass 36 |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 | 153 passed; native groups none |

Deviation 4 of the 2d-1 list (generic 2xx non-JSON in `client.rs`) is not
changed by this item; `parse_error` can close it in item 2d-2. Proxy table and
coverage unchanged (HTTP 88/796, WS 4/26 and 6/24, MCP 15/88). No containers
created by this item; `src/`, `mcp-server/`, `web/` unchanged; no push.

### Lone-surrogate diagnostics — 2026-11-25

QA (`acff3153`) found two remaining differences, both from lone UTF-16
surrogates that V8 quotes in the message: an astral character as the
unexpected token (`😀` → token `'\ud83d'`) and an astral character split at
the ten-code-unit context edge. Rust `String`s cannot hold lone surrogates, so
`String::from_utf16_lossy` printed U+FFFD. `v8_json.rs` now decodes each lone
surrogate into U+10F800 + (unit − 0xD800), and `escape_lone_surrogates`
rewrites those code points to the `\udXXX` escapes `JSON.stringify` writes.
Both transports apply it to the serialized JSON-RPC text: stdio through a
line pump between rmcp and stdout (awaited at shutdown so the last messages
are flushed), HTTP+SSE on each `message` event. A genuine U+10F800–U+10FFFF
character in tool output would also leave as a surrogate escape; that range is
the unused tail of Supplementary Private Use Area-B. Exact parity reached; no
deviation recorded.

| Directory | Command | Exit | Evidence |
|---|---|---|---|
| rust | `cargo fmt --check` | 0 | |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| rust | `cargo test` | 0 | octipus-mcp 24 passed; four full runs: first had 1 failure (name not captured), next three exit 0 |
| rust | `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| conformance | `npm run test:mcp-server` (Node) | 0 | tests 49, pass 49 |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | tests 49, pass 49 |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 | |

### Lone-surrogate carrier without code-point collision — 2026-11-25

QA of `e3a91c66` showed that the U+10F800 carrier collided with real
characters: a login body `"\u{10F800}"` and ordinary tool output containing
U+10F800 left Rust as a lone `\ud800`, over stdio and HTTP+SSE, while Node
kept the character. `v8_json.rs` now carries each lone surrogate as U+FDD0, a
per-process random 64-bit nonce (std `RandomState`) and the unit in four hex
digits; `escape_lone_surrogates` rewrites only that token. Every real code
point, including private-use and noncharacter ones, passes through unchanged.
Text would be rewritten only if it reproduced U+FDD0 followed by the nonce.
New regressions: oracle cases `private-use astral token`, `private-use at
context cut`, `noncharacter token`; stdio test `tool output keeps private-use
and noncharacter code points verbatim`; HTTP+SSE session payloads carry
U+10F800 U+FDD0. Against the `e3a91c66` binary 4 tests fail; with the fix
both targets pass. Exact parity reached; no deviation recorded.

| Directory | Command | Exit | Evidence |
|---|---|---|---|
| rust | `cargo fmt --check` | 0 | |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| rust | `cargo test` | 0 | four full runs, each exit 0, 136 passed, 0 failed |
| rust | `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| conformance | `npm run test:mcp-server` (Node) | 0 | tests 53, pass 53 |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | tests 53, pass 53 |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 | |

## Item 2d-2 handoff: all 88 MCP tools and the agent bridge client — 2026-11-25

`octipus-mcp` now answers every tool of `contract/mcp-tools.json`. The 77
handlers that 2d-1 left open are in `rust/crates/octipus-mcp/src/groups.rs`
(agents, artifacts, audit, documents, email, gateway, knowledge, memory,
messaging, models, notes, pipelines, plugins, profiles, recurring tasks,
search, sessions, settings, skills, tasks, tool modules). Each sends the
request of its `mcp-server/src/tools/*.ts` counterpart and returns the same
text, including JavaScript details the result text depends on: Zod defaults,
`||` / `??` / truthiness, `encodeURIComponent`, `URLSearchParams`,
`String(number)`, `slice` in UTF-16 units, V8's `JSON.parse` messages, and
the `TypeError` text of a property read on `undefined`/`null`. A result whose
text JavaScript left `undefined` (a backend tool without `result`, an agent
reply without `response`) is answered with the Node SDK's own protocol error
(-32602, `Invalid tools/call result: …` with the captured Zod issues). The
interactive-answer marker rewrite of `octipus_get_messages` follows the
`/gim` regex's line semantics. Zod's `.url()` is checked as WHATWG URL
parsing (`url` crate) instead of jsonschema's RFC 3986 `uri`. A 2xx response
that is not JSON now reports V8's `SyntaxError` text (closes 2d-1 deviation 4).

The agent bridge's shell fallback is `octipus-mcp agent-bridge-client tools |
call <tool> '<json>'` (port of `agent-bridge-client.ts`): same output line,
exit codes and stderr texts.

Conformance:

- `conformance/mcp-server/handlers.test.mjs`: all 88 tools against a stub
  backend in four passes (rich answers, empty answers, 500/`{error}`, 2xx
  non-JSON) plus eight branch calls; requests and results must equal
  `handlers.golden.json`, recorded from Node. It replaces the internal
  `skills.test.mjs` and `inline-ui.test.mjs` cases for the Rust binary.
  `bridge-client.test.mjs` covers the shell fallback.
- The `mcp-tools` scenario now starts the MCP server as a stdio process
  (Node build or `MCP_SERVER_BIN`) behind a recording proxy and calls all 88
  tools against the real backend, recording each answer under `mcp`. It turns
  the `artifacts`, `people`, `inbox` and `channels` modules on for its calls and
  restores the previous set after. Harness changes: `SEARXNG_URL` points at the
  fake provider (fixed result instead of a live browser search), the fake
  provider answers `HEAD` (detailed health probe), normalisation rules
  `mcp-channel`, `capture-time`, `latency-ms` (each with positive and
  negative case).
- Baseline re-recorded (Node backend, Node MCP). Why: the `mcp-tools`
  recording changed shape and content, and later recordings carry its state.
  Recordings 18–25 also differ from the 2026-11-24 baseline by date alone: the
  trajectory JSONL path contains the UTC date (`trajectories/2026-11-24.jsonl`),
  which reorders two `agent_events` run-id labels. A recording made before any
  change of this item (`runs/mcp-node-1`) already differed there. Follow-up plan
  item added for that normalisation gap; not changed here.

| Directory | Command | Exit | Evidence |
|---|---|---:|---|
| rust | `cargo fmt --check` | 0 | |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| rust | `cargo test` | 0 | all crates 0 failed; octipus-mcp 29 passed |
| rust | `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| mcp-server | `npm test` (original suite, Node) | 0 | tests 35, pass 35 |
| conformance | `npm run test:mcp-server` (Node) | 0 | tests 63, pass 63 |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | tests 63, pass 63 |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` | 0 | 156 passed; 34 files, no fixes; no diagnostics |
| conformance | `npm run baseline` | 0 | Node backend, Node MCP |
| conformance | `npm run compare` (Node backend, Node MCP) | 0 | No differences from the baseline |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run compare` (run 1) | 0 | MCP server under test: octipus-mcp; No differences |
| conformance | same (run 2) | 0 | No differences from the baseline |
| conformance | `CONFORMANCE_TARGET=rust MCP_SERVER_BIN=… npm run compare` | 0 | Rust front + Rust MCP; No differences |
| conformance | `npm run coverage` | 0 | HTTP 111/796; WS 4/26, 6/24; MCP 88/88; native groups none |

Real-backend coverage limits: the four `embedding` tools
(`octipus_search_notes`, `octipus_search_knowledge`, `octipus_read_knowledge`,
`octipus_index_file`) and the four media tools stay hidden in the conformance
backend (no embedding model or media lane), so the scenario records their
`Tool … disabled` answer; their handlers are compared only against the stub
backend. `octipus_create_task`/`update_task`/`complete_task` and
`octipus_send_channel_message` answer `Approval required` there.

### Deviations (open)

2d-1 deviations 1, 2, 3, 5, 6 and 8 unchanged; 4 closed; 7 narrowed (a float
argument echoed into a path or text prints like `String()`; one echoed inside
a pretty-printed body still prints `1.0`; backend JSON never carries `1.0`).
New:

1. The undefined-text protocol error reproduces the Zod issues for a text item
   without `text` at `content[0]` only. A field of another wrong type (a
   numeric `response`) is printed by Rust; Node refuses it with other issues.
2. `octipus_update_setting` parses the value with `serde_json`; text V8
   accepts but `serde_json` refuses (nesting deeper than 128, numbers beyond
   `f64`) is sent as a string, where Node sent the parsed value.
3. `agent-bridge-client` transport failures (connection refused) print
   reqwest's message, not Node's `connect ECONNREFUSED …`.

Proxy table unchanged (no route group native). No containers left
(`docker ps -a --filter label=octipus-conformance=1` empty). `src/`,
`mcp-server/` and `web/` unchanged; no push, no GitHub action.

## Item 22 independent MCP QA — 2026-11-25

Verified implementation at `7c8b2678` and added eight tests: four black-box
handler boundary tests, two bridge-client integration tests, and two Rust
encoding/truncation unit tests. Tests cover valid values, invalid inputs,
recovery, isolation and redirect refusal. Exact commands, evidence, benchmark
observations and limits: `conformance/MCP-QA.md`.

Final gates exit 0: Rust format, Clippy, tests (143 passed, MCP 31), cargo-deny;
conformance tests (156), lint, typecheck and coverage. Adapted MCP suite passes
69/69 on Node and 69/69 on Rust; original Node MCP suite passes 35/35.
Two consecutive Rust-MCP comparisons against the Node-MCP baseline report
zero differences across all 30 recordings. Coverage remains MCP 88/88, HTTP
111/796, WS 4/26 + 6/24. This is invocation coverage; eight embedding/media
tools still exercise only disabled gates against the real backend.

Proxy table unchanged: no contract route group native. Existing 2d-1/2d-2
deviations and date-normalization follow-up `9469b78f` remain open. No baseline
regeneration, reference-source changes, push or GitHub action. Both conformance
and Rust-test container label listings are empty after verification; no arena
container touched. Continue with the next bounded plan item; do not interpret
zero scenario diff as proof that the documented deviations are resolved.

## Item 2a-1 handoff: octipus-security vault, tokens, cookies, password hashes — 2026-11-25

New crate `rust/crates/octipus-security` (workspace member, no dependants yet):

- `vault`: `VaultKeys` (master key, PBKDF2 key-version-1 key, SHA-256
  key-version-0 key), `dek_for_row` (space rows keyed by `workspace_id`),
  `decrypt_row` with Node's fallback order and `needs_reencrypt` flag,
  `encrypt_for_row` (JS `trim()` semantics, key version 2).
- `crypto`: AES-256-GCM `EncryptedData` (base64 fields), scrypt
  `encrypt_with_password`/`decrypt_with_password`, HKDF `derive_dek`,
  `sha256_hex`, `generate_token`, `secure_compare`, `js_trim`, and a
  `Buffer.from(…, 'base64')`-compatible lenient decoder used for every stored
  field.
- `password`: Argon2id PHC hash/verify, cost parameters read from the hash.
- `artifact_token`: HS256 `{"alg":"HS256","typ":"AT"}` token, key from
  `artifacts.tokenSecret` (≥ 16 UTF-16 units) or HKDF of `JWT_SECRET`; signed
  tokens are byte-identical to Node's.
- `tokens`: session token, `session:`/`user-sessions:` kv keys,
  `requestIsHttps`, session and clear cookies, API token generate/hash/shape.

Key-holding types (`Key`, `VaultKeys`, `ArtifactTokenKey`) and
`Decrypted`/`VaultCiphertext`/`EncryptedData` implement `Debug` by hand with
the secret parts redacted; unit tests assert it.

Evidence:

- Node → Rust: `tests/fixtures.rs` decrypts all 7 vault cases (v0, v1, five
  v2 scopes incl. trimmed and space) with Node's plaintext and
  `needsReencrypt`, matches every `dekHex`, decrypts the password-encryption
  and TOTP-record fixtures, verifies both Argon2id hashes, reproduces the
  artifact token, cookies, kv keys and API-token hash byte for byte.
  Negative: bit flips in value/IV/tag, another owner, another space, another
  scope, another master key, wrong backup password, missing salt, changed
  hash tag, changed token signature/payload, wrong key, wrong aid, wrong shape,
  expiry at `exp + 1`.
- Rust → Node: `conformance/test/security.test.ts` runs
  `cargo run -p octipus-security --example security_artifacts` and checks the
  output with Node's own `decryptRow` (after `initializeVault`),
  `verifyPassword`, `decryptWithPassword`, `verifyArtifactToken`,
  `sessionCookie`/`clearSessionCookie`, `looksLikeApiToken`/`hashToken`, plus
  wrong-owner/space and tampered-tag refusals in `decryptRow`. 8/8 pass.

Gates (all exit 0): `cargo fmt --check`, `cargo clippy --all-targets
--all-features -- -D warnings`, `cargo test` (security: 11 unit + 10
fixture tests), `cargo deny check`; conformance `npm test` (157), `npm run
lint`, `npm run typecheck`, `npm run coverage` (coverage.json unchanged, no
native groups). No container created; `src/`, `mcp-server/`, `web/` unchanged.

Proxy table unchanged: the crate is a library; no route uses it yet.

Deviations (open, none reachable with data Node writes):

- An AES-GCM IV that is not 12 bytes is refused; Node would derive a counter
  block from it. Node only ever writes 12-byte IVs.
- `verify_password` returns `false` where Node's `verifyPassword` rejects
  (argon2 refusing the stored parameters, e.g. a salt under 8 bytes), and cost
  fields Node's `Number()` would accept in other notations (`1e3`, ` 3`) are
  `false`. Node only writes `m=65536,t=3,p=1` with a 16-byte salt.
- A validly signed artifact token whose payload is JSON `null` makes Node throw
  a `TypeError`; Rust returns `None`. Needs the signing key to produce.
- The settings-secret key branch of `getSigningKey` is checked in Node by
  recomputing the HMAC with `Buffer.from(tokenSecret)`, because the settings
  service is not running in the test; the JWT_SECRET branch uses the real
  `verifyArtifactToken`.

Not in this item: TOTP, passkeys and SAML (2a-2), permissions/guards and
audit shadow (2a-3), vault owner re-encryption for workspace transfer and
master-key rotation (with their route group / Phase 5 key rotation).

## Item 2a-1 independent QA handoff — 2026-11-25

Scope: security crate at `2cc978b3`; no route group moved native. Added ten
Rust functional tests, one opt-in CPU benchmark, and four Node interoperability
checks. Existing fixtures and Node reference source remain unchanged.

- `rust/crates/octipus-security/tests/boundaries.rs`: signed invalid/missing
  claims, exact and fractional expiry, malformed JSON, authenticated header
  semantics, UTF-16 settings-key threshold and precedence, empty/Unicode/NUL
  AES input, stored Argon2 costs/output sizes, password normalization refusal,
  malformed/overflow costs, token alphabet/length and forwarded-proto edges.
  Keys and data are isolated test constants; no timing assertion or random
  uniqueness assertion can make these tests flaky.
- `tests/fixtures.rs`: all seven vault fixtures under six version labels;
  space identity follows workspace rather than owner; missing/empty workspace
  is refused; empty, whitespace-only, Unicode and NUL vault values round-trip.
- `examples/security_artifacts.rs` and `conformance/test/security.test.ts`:
  empty/NUL passwords, empty and Unicode vault rows, fallback version matrix,
  space identity, signed token claim/header edges, API-token line terminators,
  and Latin-1 forwarded-proto whitespace checked with Node production functions.

Bug found and fixed (low severity, format parity): `request_is_https` used
Rust `str::trim`, which removes U+0085 unlike ECMAScript trim. Reproduce with
`X-Forwarded-Proto` equal to `\u0085https\u0085` on an HTTP request: Rust
previously returned true and attached Secure; Node returned false. The Node
interop regression failed with `true !== false` (exit 1); using existing
`crypto::js_trim` fixes it. A Rust test also covers U+FEFF trim semantics.

Verification history (cwd relative to repository; every listed run executed):

| cwd | Command | Exit / evidence |
|---|---|---|
| rust | `cargo test -p octipus-security` | baseline 0: 21 passed; expanded 0: 31 passed, 1 benchmark ignored |
| conformance | `npx tsx --tsconfig ../tsconfig.json --test test/security.test.ts` | baseline 0: 8 inner tests; expanded 0: 9; regression 1: 11 passed, 1 failed (U+0085) |
| rust | `cargo fmt --check` | 0 on all three runs |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | first 0; intermediate 101: `this function has too many lines (114/100)` in example main; helper extracted; final 0 |
| rust | `cargo test` | 0, full workspace before cookie fix |
| rust | `cargo test --quiet` | final 0: 174 passed, 0 failed, 1 ignored; includes 20 PostgreSQL integration tests |
| rust | `cargo deny check` | 0 on both runs: `advisories ok, bans ok, licenses ok, sources ok` |
| conformance | `npm test` | 0 on all three runs: 157 top-level tests; security child tests progressed 9 → 10 → 12 (all passed) |
| conformance | `npm run lint` | 0 on both runs; 36 files checked |
| conformance | `npm run typecheck` | 0 on both runs |
| conformance | `npm run coverage` | 0 on both runs; ratchet report unchanged |
| rust | `cargo test -p octipus-security --test boundaries -- --ignored --nocapture` | 0: 1 benchmark passed |

Benchmark (debug build, observational, not a release comparison): hash
1.250145972 s; three password verifications 3.781351892 s; 1000 AES
encrypt/decrypt round-trips 21.833673 ms. No performance threshold imposed.

Contract coverage: HTTP 111/796 (13.9%), client WS 4/26 (15.4%), server WS
6/24 (25.0%), MCP 88/88 (100%). These are scenario inventory figures, not
Rust line/branch coverage; line/branch coverage was not measured.

Cleanup verified twice after full workspace tests with
`docker ps -a --filter label=octipus-rust-test=1 --filter name=octipus-rust-db-test- --format "{{.Names}}"`:
exit 0, empty stdout. No arena containers touched. No push or GitHub action.

Proxy table unchanged: no native contract route groups; security library has
no route callers yet. Existing four deviations in the implementation handoff
remain open (non-12-byte IV, malformed Argon2 throw-vs-false/number syntax,
signed null payload, settings-secret integration branch). Node authenticates
header bytes without parsing alg/typ; Rust preserves this, and alg=none still
requires a valid HS256 MAC. This QA stage changes no decisions D1–D5 and does
not act on any outward-action authorization recorded elsewhere in this file.

### 2a-1 review fix: base64 decoding of non-ASCII input

The review found that `crypto::node_base64_decode` dropped every non-ASCII
character, while Node's `Buffer.from(s, 'base64')` reads each UTF-16 code unit
as its low byte: `U+0147` counts as `G`, `U+0120` as a skipped space, and
`U+013D` or an emoji surrogate (`0xD83D`) as `=`, which ends the input. So
`"aŇk"` gave `6a` in Rust and `6869` in Node, and `"aGĽk"` gave `6869` in
Rust and `68` in Node. The decoder now maps code units to their low byte
before filtering, which closes the gap rather than recording a deviation.

Regression tests: a Rust unit test with byte values captured from Node 26,
and ten vectors (Latin-1, BMP, full-width, surrogate pair, URL alphabet)
emitted by the `security_artifacts` example and compared against
`Buffer.from` in `conformance/test/security.test.ts`.

| cwd | command | exit |
|---|---|---|
| rust | `cargo fmt --check` | 0 |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 |
| rust | `cargo test` | 0 |
| rust | `cargo deny check` | 0 |
| conformance | `npm test` | 0 (157 pass, 0 fail) |
| conformance | `npm run lint` / `typecheck` / `coverage` | 0 / 0 / 0; native groups: none |

Proxy table unchanged. The settings-secret integration coverage gap remains
one of the four open deviations listed above.

## Item 2a-2 handoff: octipus-security TOTP, passkeys, SAML — 2026-11-25

Three new modules in `rust/crates/octipus-security` (library only; no route
uses them yet):

- `totp`: `TotpRecord` (decrypt/encrypt of `users.totp_secret` with the HKDF
  `totp`/`global` key; plaintext JSON identical to Node's), `verify`
  (TOTP code first, then a single-use, case-insensitive backup code),
  `verify_code` (otplib 13: HMAC-SHA-1, 6 digits, 30 s, ±30 s; tokens that
  are not exactly six ASCII digits and secrets outside 16–64 bytes are
  `false`), `otpauth_url` (otplib `generateURI`), `generate`.
- `passkey`: `PasskeyCredential` (the `users.passkey_credentials` entry) and
  `verify_authentication`, a port of `verifyAuthenticationResponse` of
  `@simplewebauthn/server` 14.1 with its check order and messages: id/rawId,
  type, client data type/challenge/top origin/origin, base64url checks, token
  binding, authenticator data (37 bytes, AT/ED items, no leftovers), RP id
  hash, UP, UV (required, the library default), counter, COSE alg, backup
  flags, signature. Ed25519, ES256 (P-256), ES384 (P-384) and RSA
  (RS256/384/512, RS1, PS256/384/512) verify with `ring`; a bad signature is
  `verified: false`, as WebCrypto answers.
- `saml` + `xml`: the org SP/IdP as `src/api/routes/saml.ts` builds them,
  `parse_login_response` (samlify 2.15.1 `postFlow` for this SP: message
  type, status, first signature only, wrapping XPaths, certificate pinned to
  `org_sso_config.saml_x509_cert`, enveloped-in-element check, extraction
  from the signed canonical XML only, issuer, audience, destination,
  bearer confirmation, `InResponseTo`, session expiry, `Conditions` window,
  no replay cache, drift 0), `map_attr` and `safe_relay_state`. The XML
  signature check is a port of xml-crypto 6.4 `checkSignature` with
  Exclusive C14N over a small namespace-aware tree on quick-xml 0.41.

New contract fixture `contract/fixtures/saml.json` (captured by
`contract/scripts/fixtures.ts`): 25 login responses signed by xml-crypto
with test keys (`contract/fixtures/saml-keys/`, generated for this
fixture), each with samlify's verdict for the SP/IdP built as the route
builds them — 6 accepted (assertion-signed, response-signed with PrefixList
`xs`, RSA-SHA1, no KeyInfo, signed `InResponseTo`, unsigned forged assertion
placed before the signed one) and 19 refused (unsigned, tampered value,
changed signature value, attacker key with and without KeyInfo, duplicate
ID, assertion wrapped in SubjectConfirmationData, issuer, audience,
destination, recipient, holder-of-key, two `InResponseTo` cases, status,
expired, not yet valid, session expired, LogoutResponse root). The README
row that listed SAML as not capturable is updated; `counts.json` fixtures
11 → 12 (regenerated by the capture).

Evidence (`rust/crates/octipus-security/tests/auth_fixtures.rs`, 11 tests):

- Node → Rust: the TOTP record decrypts to Node's secret/backup codes with
  the recorded key; all four `codesAtEpoch` codes and the `qrCodeUrl` are
  reproduced. The passkey record round-trips and the fixture assertion
  verifies with Node's `newCounter`/`credentialID`; ring re-signs the same
  bytes Node signed (Ed25519). Every SAML case gets Node's exact verdict
  (accepted: issuer, NameID, attributes incl. concatenated duplicates,
  `mapAttr` username/email; refused: the same error string).
- Replay: passkey counter equal to the stored one is refused ("Response
  counter value 1 was lower than expected 1"), a consumed challenge no
  longer matches; TOTP backup code works once; a TOTP code verifies again in
  its window and a SAML response is accepted twice — both as in Node, which
  keeps no used-code list and configures no replay cache.
- Clock skew: TOTP code of step 37037036 accepted at 1111111050 and
  1111111139, refused at 1111111049 and 1111111140; SAML refused 1 ms before
  `NotBefore` and at `NotOnOrAfter`, `ERR_EXPIRED_SESSION` at
  `SessionNotOnOrAfter`.
- Bad signature: passkey signature/counter/key byte changes give
  `verified: false`; RP id, UV, origin, type, top origin, token binding,
  id/rawId refusals; ES256 positive path with a ring-generated key; SAML
  tampering, signature value, attacker key and certificate swaps (see cases).
- A mutation check (rendering `>` unescaped in the C14N) makes the SAML
  verdict test fail; reverted.

| cwd | command | exit |
|---|---|---|
| rust | `cargo fmt --check` | 0 |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 |
| rust | `cargo test --quiet` | 0 (security: 29 unit, 11 auth_fixtures, 13 boundaries, 7+1 ignored fixtures; 20 PostgreSQL tests) |
| rust | `cargo deny check` | 0 (`advisories ok, bans ok, licenses ok, sources ok`; quick-xml 0.38 had RUSTSEC-2026-0194/0195, 0.41 used) |
| root | `npm run contract:check` | 0 |
| root | `npm run contract:test` | first run 1 (idempotence test saw `counts.json`/README regenerate for the new fixture), then 0 three times: 21 passed |
| conformance | `npm test` / `lint` / `typecheck` / `coverage` | 0 (157 pass) / 0 / 0 / 0; coverage.json unchanged, native groups: none |

Leftover containers after the workspace tests:
`docker ps -a --filter label=octipus-rust-test=1 --filter name=octipus-rust-db-test-` → empty.
`src/`, `mcp-server/`, `web/` unchanged. No push, no GitHub action.

Proxy table unchanged (no route moved native).

Library choices differ from the §4 table (not a D1–D5 decision):
`totp-rs` → 30 lines over `hmac` + `sha1` (exact otplib window and token
rules); `webauthn-rs` → `ring` + `ciborium` (webauthn-rs-core needs OpenSSL
and stores credentials in its own model, not Node's record); `samael` →
own xml-crypto/samlify port (samael verifies signatures only through
libxmlsec1 via bindgen/libclang, which is not installed here and would add
C libraries to the single-binary distribution).

Deviations (open):

- Passkey: P-521, mixed curve/hash EC pairs and RSA keys under 1024 bits
  (RS256/RS512/RS1) or 2048 bits (RS384, PS*) are refused; WebCrypto accepts
  them. A well-formed COSE map with unusable key bytes gives
  `verified: false` where WebCrypto's import throws. No platform
  authenticator issues these.
- SAML: inclusive C14N 1.0 (also the implicit one xml-crypto appends when
  the last transform is enveloped-signature), transforms after
  canonicalization, EC IdP certificates and DTDs are refused; Node accepts
  them. Date-times without offset are read as UTC (JS: local time; the
  containers run in UTC) and non-ISO dates are refused (V8's legacy parser
  accepts some). `SAML_SCHEMA_VALIDATOR=strict` has no Rust equivalent.
  Mirrored, not fixed: several `Conditions` elements skip the time check, as
  in samlify.
- Not in this item (added to the plan): passkey registration and option
  builders (2a-2b), SAML SP metadata and AuthnRequest redirect (2a-2c).

## Item 2a-2 QA handoff — 2026-11-25

Independent QA of `9da7c4e4` adds six Rust tests for TOTP record and secret
boundaries, isolated/persisted backup-code consumption, signed passkey
counter/flag boundaries and truncated authenticator data, plus observational
TOTP/passkey/SAML benchmarks. A new conformance test decrypts Rust-generated
TOTP records and checks their codes and Unicode enrollment URI in Node.
No production implementation changes were required.

Final Rust gates all exit 0: fmt, Clippy (all targets/features, warnings
denied), workspace tests (209 passed, 1 ignored; auth_fixtures 17 passed),
deny. Contract check/test exit 0 (21 tests; 22 hashes stable across two
captures). Conformance test/lint/typecheck/coverage exit 0 (top-level 157
passing tests; security child 14 passing tests). Initial new-test typecheck
and exporter Clippy failures were fixed before final gates. Detailed commands,
failure messages, benchmarks and limits: `docs/plans/rust-security-auth-qa.md`.

Operation coverage unchanged: HTTP 111/796, WS 4/26 + 6/24, MCP 88/88.
No instrumented line/branch coverage collected. Proxy table unchanged; no
native route groups. No full-stack E2E or backend comparison performed for
this primitives-only item. All 25 Node SAML fixture verdicts match; the
implementation handoff's untested/unsupported parity deviations remain open.
Passkey registration/options and SAML SP request generation remain separate
items. Rust-to-Node TOTP record/code/URI compatibility is now checked.

`src/`, `mcp-server/`, `web/` and contract fixtures unchanged. No push or
GitHub action. Both Rust test label and database-container name checks return
empty stdout; no test containers remain and no arena container was touched.

## Item 2a-3 handoff: native-route framework and the first native group — 2026-11-25

New module `rust/crates/octipus-api/src/pipeline/` reproduces the Node
request pipeline around a native `/api` route, in Node's hook order
(`src/api/server.ts`, `src/api/http/app.ts`):

- `guards`: non-canonical path (400 `non_canonical_path`), public paths and
  routes, auth guard (401), `admin_denied` (401/403), module guard (404
  `module_off`, module table of `src/modules/*`), rate-limit path rules,
  CORS (`api.corsOrigins` + desktop origins) and security headers.
- `auth`: bearer token, else the first non-empty `session_token=` cookie;
  `SessionManager.validate` against `kv_store` (expiry, user re-read,
  disabled/deleted/remote revoke with the `logout` audit row, 60 s activity
  rewrite keeping the stored key order); `ApiTokenManager.validate`
  (active local owner, revoked/expired, scopes, background `last_used_at`).
- `workspace`: `X-Octipus-Workspace` resolution (owned id/slug, space with
  membership, unknown → default), denied → 404 `workspace_denied` except the
  exempt paths, `SPACE_ROUTES` and `spaceTargetOf` for non-space routes,
  resolution failure → 503.
- rate limits (`mod.rs`): credential, public-form, per-IP baseline
  (`API_RATE_LIMIT_PER_MINUTE`) and per-user quota (`user_quotas`, else
  `api.rateLimitMax`) on the shared `ratecount:*` keys, with Node's headers
  and 429 bodies; `client_ip` with `security.trustedProxies`.
- `audit`: audit shadow — one `api_request` row per POST/PUT/PATCH/DELETE
  under `/api/` (skip list, invite-token masking, resource type, status as
  `set.status ?? 200`, so 422/500 record 200 as in Node), written in the
  background, gated by `multiuser.auditShadow`.
- `settings`: the pipeline's settings resolved like `warmCache`
  (row > registry env var > default), read per request.
- Error shapes: 422 `{"error":"Invalid request data"}`, 500
  `{"error":"Internal server error"}`, JSON as `application/json;charset=utf-8`.

Requests needing Node state Rust does not own yet are handed to Node
unchanged before any rate-limit counter moves: `artifacts.host` configured,
an admin with an active impersonation row, a user without a default
workspace (Node creates it). Without `DATABASE_URL`, `octipus serve` proxies
native groups too.

Proof group: `notifications` (NATIVE-SAFE, 3 operations). The health tag was
not flipped: its scheduler/gateway process-state operations move with 6b
(consistency audit, QA override of this item). New conformance-owned
scenario `notifications-native` (`conformance/src/notifications-scenario.ts`,
last in the run, rows seeded with the new `seedSql`) covers filled inboxes,
filters, paging, the type-filter error, validation (422), mark-read of an own
row, an admin reaching another user's row by id, a non-uuid id, workspace
header default/unknown, anonymous and invalid-token 401s (cookie and bearer)
and the non-canonical 400. It passed against Node before the group went
native. The runner now prints the Rust front's request counters by route
kind (`runs/front-route-kinds.txt`, front-only `FRONT_METRICS_TOKEN`).

### Proxy table

| Route | Owner |
|---|---|
| `/health`, `/metrics` | Rust, native |
| `GET /api/notifications`, `POST /api/notifications/read-all`, `POST /api/notifications/{id}/read` | Rust, native (proxied without `DATABASE_URL` and in the three hand-over cases) |
| every other method or trailing-slash variant of those paths, all other contract operations, every WebSocket | Node, proxied |

### Conformance result

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `npm run baseline` (twice; second after correcting one assertion) | 0 | only `index.json` and the new `30-notifications-native.json` changed; the other 30 recordings are byte-identical |
| conformance | `npm run compare` (Node, run 1 and 2) | 0, 0 | 31/31 match, "No differences from the baseline" |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (runs 1, 2, 3) | 0, 0, 0 | 31/31 match; runs 2 and 3: front counted 27 native responses (21×200, 4×401, 1×400, 1×422) = the 2 `notifications` calls of scenario 11 plus the 25 of `notifications-native`; all other traffic proxied |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | 157 pass (+14 security child); native group `notifications` fully covered |
| rust | `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` / `cargo test` / `cargo deny check` | 0 / 0 / 0 / 0 | 243 passed, 1 ignored; includes 55 `octipus-api` unit tests (guards, auth, workspace, audit, settings, client IP, notifications helpers, positive and negative) and `tests/pipeline_pg.rs` (throwaway Postgres, real migrations: sessions incl. expired/disabled revoke and activity rewrite, API tokens valid/revoked/expired, workspace header owned/unknown/space member/non-member, cross-tenant and admin mark-read, quota and per-IP 429, audit rows and audit-shadow off, CORS, the three hand-overs) |

Coverage: HTTP 112/796 (was 111; `POST /api/notifications/{id}/read`
added), WS 4/26 and 6/24, MCP 88/88. Leftover containers:
`docker ps -a --filter label=octipus-rust-test=1 --filter label=octipus-conformance=1` → empty.

### Deviations (open)

- Settings are read from the `settings` table per native request; Node holds
  them in memory and follows `settings:changed`. Same values, except
  `api.corsOrigins`, which Node fixes at boot while Rust follows a changed
  row without restart. A database error reading settings is a 500 where Node
  would still answer from memory.
- The per-user quota override is read on every request; Node caches it
  in-process for its TTL, so an admin's quota change takes effect sooner.
- A `numeric` value with a fractional zero in notification `metadata`
  (`1.0`) is written back as `1.0`; Node writes `1`. Parsed values are equal.
- Settings numbers in hex/binary/octal notation or `Infinity` read as NaN
  (Node's `Number()` accepts them); no setting is stored that way.
- The non-admin cross-tenant `markRead` refusal is proven by the Rust
  integration test only: the conformance user is the install's first user and
  therefore an admin.

`src/`, `mcp-server/`, `web/` unchanged. No push, no GitHub action.

## Item 2a-3 independent QA — 2026-11-25

Tested implementation `6be1b8c9` on `rust-port`. Scope is this framework item
only. Notifications supersedes the stale health-tag acceptance example per
the item's QA audit: health's process-state operations stay with Node until
6b. Decisions D1–D5 remain unchanged. No production code changed in QA.

### Added tests

- `rust/crates/octipus-api/tests/guard_edges.rs`: four pure guard tests for
  protected HTTP methods, anonymous/member/admin principals, public preflight,
  public form method and segment boundaries, all routed module prefixes,
  enabled/unknown module names, malformed and unreserved percent escapes,
  reserved escapes and Unicode.
- `rust/crates/octipus-api/tests/pipeline_pg.rs`: three isolated Postgres
  tests for bearer/cookie precedence, audit attribution of refused writes,
  cross-tenant mark-read and denied-workspace read-all persistence, all three
  Node hand-overs before quota increments, noncanonical-path precedence,
  concurrent quota boundary (exactly two successes and two 429s), headers,
  SQL-driven expiry and zero-quota disable. Includes an observational
  20-request native inbox read benchmark with no host-speed threshold.
  Container names now include a process-local atomic sequence, so parallel
  tests have separate migrated databases and no shared mutable fixtures.

### Verification

Existing `cargo test` and conformance `npm test` ran before adding tests;
both exited 0. Final gates after test changes:

| Cwd | Exact command | Exit | Evidence |
|---|---|---:|---|
| rust | `cargo fmt --check` | 0 | no diff |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | finished dev profile |
| rust | `cargo test` | 0 | 250 passed, 0 failed, 1 ignored; guard_edges 4/4, pipeline_pg 4/4 |
| rust | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| conformance | `npm test` | 0 | 157 passed, 0 failed; security child 14 passed |
| conformance | `npm run lint` | 0 | checked 37 files; no fixes |
| conformance | `npm run typecheck` | 0 | tsc completed |
| conformance | `npm run coverage` | 0 | notifications 3/3 operations; native-group ratchet passed |
| conformance | `npm run compare` (Node, twice) | 0, 0 | 31/31 recordings match; No differences from the baseline |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0, 0 | 31/31 recordings match; No differences from the baseline |

Both Rust comparisons report 27 native responses in
`conformance/runs/front-route-kinds.txt`: 21×200, 4×401, 1×400, 1×422.
No baseline re-recording. Coverage is contract-operation coverage, not Rust
line coverage: HTTP 112/796 (14.1%), client WS 4/26 (15.4%), server WS
6/24 (25.0%), MCP 88/88 (100%). No Rust line coverage was measured.

Transient authored-test failures, corrected before final gates:

| Cwd | Exact command | Exit | Actual error |
|---|---|---:|---|
| rust | `cargo test -p octipus-api --test pipeline_pg -- --nocapture` | 101 | error[E0433]: cannot find module or crate `uuid` in this scope; used an atomic sequence instead of adding a dependency |
| rust | `cargo test -p octipus-api --test pipeline_pg --test guard_edges -- --nocapture` | 101 | benchmark assertion `left: None`, `right: Some(Native)`; in-process native replies have no RouteKind override (existing native_registry test contract) |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 101 | `error: 6 bindings with single-character names in scope`; renamed concurrent response bindings |

Baseline Rust fmt/clippy/deny checks also exited 0; intermediate and final
fmt checks exited 0. Conformance unit negative-case diagnostics are expected.
Comparison logs contain inherited scenario failures (including obsolete
expert commands); zero diff asserts parity with their recorded results,
not that every inherited scenario succeeds. npm reports its existing
`Unknown env config "store-dir"` warning. No new production defect confirmed.

### Proxy table and remaining work

Proxy table unchanged: `/health` and `/metrics` native; three declared
notifications operations native with documented hand-over/no-DB fallback;
all other contract operations and WebSockets proxied. No health group flip.
Previous 2a-3 deviations remain open; this QA does not approve or fix them.
Added bounded follow-ups before settings native: `8474cc6c` (settings/quota
cache consistency, CORS boot behavior, number parsing and settings outage)
and `bffa0597` (non-admin differential tenancy refusals). Numeric metadata
serialization deviation remains as documented above.

No dedicated Docker tool was returned by discovery; cleanup verified through
registered host shell. Both separate checks exited 0 with empty stdout:
`docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"` and
`docker ps -a --filter label=octipus-conformance=1 --format "{{.Names}}"`.
No arena container touched. `git diff --check` exited 0. Node reference,
MCP reference, web, main Octipus checkout and store checkouts untouched.
No push or GitHub action.

## Item 2b handoff: repository foundation, shared storage, seeds — 2026-11-25

`octipus-db` now holds everything later repositories build on:

- `kv` (moved from `octipus-api/src/pipeline/kv.rs`, which now uses it):
  `get`, `set`, `delete`, `increment(by)`, `expire`, `ttl`, plus `take`
  (`takeRaw`), `set_if_absent` / `set_if_absent_or_equal` (claims) and
  `sweep`, with the statements of `PostgresStorageProvider`.
- `queue`: `push` / `pop(due_by)` / `peek` / `length` / `clear` on
  `kv_queue` with `queueScore` (priority and `notBefore`) and
  `FOR UPDATE SKIP LOCKED`.
- `pubsub`: `channel_identifier` (Node's sanitise + 31-hash in base 36,
  UTF-16 semantics), `publish` (> 7000 bytes spilled to
  `pubsub:spill:<channel>:<ms>:<µs>` for 300 s) and `Subscriber` (a
  `PgListener`; `recv` resolves spills, skips expired ones). No background
  sweep task yet: nothing in Rust owns the storage lifecycle before
  cutover (Node sweeps the same table).
- `seed`: `seed(&PgPool)` runs presets, skills, skill-topic assignments
  and roles in src/index.ts order with Node's rules (preset
  noop/adopt/refresh/backfill + additive parameters with the same
  canonical-JSON SHA-256 hash, skills shipped-field refresh, retired
  assignments deleted, role tool merge without retired ids, `customized`
  gate, `defaultTopic` resync). A failing step is logged and the others
  run, as `seedStep`. CLI: `octipus seed`. `octipus serve` does not seed;
  Node seeds on its own boot until cutover.
- Seed data: `contract/seeds.json`, new contract step `seeds`
  (`contract/scripts/seeds.ts`). Exported inputs come from the code; the
  non-exported `SYSTEM_SKILLS` and `DEFAULT_ASSIGNMENTS` are read back from
  a throwaway DB after the real Node seeds ran (row after boot 1 = insert,
  shipped fields after boot 2 = update path, since `skills.category`
  defaults to `engineering` in the table but `general` in
  `shippedFields`); `RETIRED_ASSIGNMENTS` is parsed from the source text
  with a shape check. Phase 6 keeps the JSON; the capture script goes with
  `src/`.
- Query pattern and transactions: plain `sqlx::query*` on `&PgPool`, JSON
  as text (`$n::jsonb`, `col::text`), transactions via `pool.begin()` /
  `commit()`. No wrapper was added: no caller needs one yet.
- Test helpers: `tests/common/mod.rs` (container + Node command) shared by
  `migrate_pg.rs` and the new `storage_interop.rs`.

Runtime pool connect timeout (Phase 1b deviation): stays documented, not
resolved. sqlx 0.9.1 opens pool connections under the acquire deadline
only (`sqlx-core/src/pool/inner.rs`, `connect` at line 338) and has no
connector hook, so a later connection is bounded by the OS TCP timeout.
Revisit when the first runtime caller needs fail-fast connects.

### Results

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| repo root | `npx tsx --import ./scripts/md-loader.mjs contract/scripts/capture.ts seeds` | 0 | `seeds: {"presets":3,"skills":23,"assignments":53,"roles":16}` |
| conformance | `npm run seeds` (twice) | 0, 0 | `fresh`, `second boot`, `drift`, `cross`: zero diff each (full `snapshot()` of every public table + raw `shipped_hash`; drift round asserts each reseed changed its DB) |
| rust | `cargo test -p octipus-db --test storage_interop` | 0 | 3/3: kv both ways (TTL, increment, take, claims, expiry, sweep), queue both ways (priority, `notBefore`, `dueBy`, raw-string payload), pub/sub both ways incl. spills |
| rust | `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` / `cargo test` / `cargo deny check` | 0 / 0 / 0 / 0 | 261 passed, 1 ignored |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | 160 pass (+14 security child); coverage unchanged (HTTP 112/796, MCP 88/88) |

Leftover containers: none (`label=octipus-rust-test=1`,
`label=octipus-conformance=1`, `name=octipus-contract` all empty).

### Deviations (open)

- Node's `dispatch` reads a spilled message asynchronously, so on the Node
  side a later small message can overtake a spilled one; Rust's
  `Subscriber::recv` delivers in notification order. The interop test
  compares Node-side receipt as a multiset.
- (Resolved in review fix) `Subscriber` no longer holds a query-pool
  connection; see the review-fix note below.
- Canonical hashing prints integral doubles as integers and otherwise uses
  serde's float form; JavaScript differs only for exponents (>= 1e21,
  < 1e-6), which no shipped step contains.
- Seeds use `now()` for `updated_at`; Node sends the client clock. Both
  are normalised timestamps.

Proxy table unchanged. `src/`, `mcp-server/`, `web/` unchanged. No push,
no GitHub action.

## Item 2b QA handoff — 2026-11-25

QA of 427cd297 adds four unit tests, seven isolated Postgres integration tests
and one explicitly run manual storage benchmark. Covers atomic claims/takes/
increments, exact-once queue consumption, locked-head skipping, inclusive
dueBy and FIFO ties, malformed/overflow counter rollback, UTF-8 pub/sub spill
boundaries, missing/expired spills, unsubscribe, and seed failure isolation
with recovery. Node subscriber readiness/read/exit waits now have 30-second
deadlines and kill-on-drop cleanup (test-only Tokio process support).

Verified: rust/ cargo fmt --check, cargo clippy --all-targets --all-features
-- -D warnings, cargo test (272 passed, 0 failed, 2 ignored), cargo deny check:
all exit 0. conformance/ npm test (160 passed plus 14 security child tests),
npm run lint, npm run typecheck, npm run coverage, npm run seeds: all exit 0.
Seed fresh/second boot/drift/cross rounds each give zero diff. Interop 3/3.
Manual benchmark: 100 set/get/push/pop cycles, 400 DB round trips, 1.84196556 s;
exit 0, no machine-dependent assertion or Node speed comparison.

Contract coverage unchanged: HTTP 112/796, client WS 4/26, server WS 6/24,
MCP 88/88. Native group remains notifications; /health and /metrics native;
other groups and WS proxied, static serving unchanged. No Rust instrumented
coverage, full HTTP/WS compare or web E2E run for this storage-only QA item.

Details, exact commands, limits and issue severity:
docs/plans/rust-port-2b-qa.md. Existing implementation deviations stay open
except the unbounded Node-subscriber read. No backend behavior changed;
src/, mcp-server/, web/ unchanged. No push or GitHub action.

Cleanup verified after the final runs: docker ps -a filters
label=octipus-rust-test=1, label=octipus-conformance=1,
name=octipus-rust-db-test-, and name=octipus-contract all returned empty
stdout with exit 0. git diff --exit-code 427cd297 -- src mcp-server web
also returned empty stdout, exit 0.

### Item 2b review fix: subscriber pool isolation (2026-11-25)

Review found that `pubsub::Subscriber::connect` took its `LISTEN`
connection from the shared query pool (`PgListener::connect_with` acquires
and keeps a pool connection). With a small pool a live subscriber starved
queries, including the `kv_store` read that delivers spilled messages, and
`PgPool::close` blocked until the subscriber was dropped.

`Subscriber` now opens its listener in a private one-connection pool built
lazily from the query pool's connect options; `PgListener` reconnects from
that private pool. Regression
`live_subscriber_leaves_a_one_connection_query_pool_usable`
(octipus-db/tests/storage_edges.rs) uses a query pool of size 1 with a live
subscriber and checks a query, spill publish/delivery, and that closing the
query pool does not wait for the subscriber. On the previous code it fails
with `PoolTimedOut`; with the fix it passes.

Verified: rust/ cargo fmt --check, cargo clippy --all-targets --all-features
-- -D warnings, cargo test (273 passed, 0 failed, 2 ignored), cargo deny
check: all exit 0. conformance/ npm test (160 passed plus 14 security child
tests), npm run lint, npm run typecheck, npm run coverage, npm run seeds:
all exit 0; seed fresh/second boot/drift/cross each zero diff. The
"Subscriber pool lifetime" deviation is closed; the runtime connect-timeout,
background sweep, spill ordering, and seed normalisation deviations remain
open. src/, mcp-server/, web/ unchanged. No push or GitHub action; container
filters label=octipus-rust-test=1, label=octipus-conformance=1,
name=octipus-rust-db-test-, name=octipus-contract all empty afterwards.

## Item 2c-1 handoff: octipus-models provider clients — 2026-11-25

Scope: new crate `rust/crates/octipus-models` and failure classification in
`octipus-core`. No route group moved native; the proxy table is unchanged.

- `octipus-core::classification` ports `src/core/errors/classification.ts`:
  `FailoverReason` and `RecoveryAction` with Node's wire strings, the 25-rule
  table in Node's order, the unreachable-endpoint message, and
  `parse_retry_after` (Node's `parseFloat` of seconds).
- `octipus-models` has `Provider` (reqwest) in three dialects. OpenAI-compatible
  chat completions cover `openai`, `gemini`, `deepseek`, `mistral`, `grok`,
  `openrouter`, `moonshot`, `zai` and `meta`; each has a `Provider::preset`
  with Node's base URL. Anthropic Messages is Node's default native path.
  Ollama native is `/api/chat`. Each dialect supports `complete` and `stream`.
  SSE and NDJSON framing tolerates any byte split. `collect` ports
  `collectStream`, including assembly of tool calls with and without ids.
  Tool arguments go through `parse_tool_call_arguments` and
  `repair_truncated_json`. Usage normalisation ports `foldCacheCounters`,
  `normalizeUsage` and Anthropic accounting. HTTP errors are worded as Node's
  clients word them: the OpenAI SDK form `"{status} {error.message}"`, and the
  raw body (first 500 characters) for Anthropic and Ollama. Transport failures
  carry the OS codes the classifier matches on (`ECONNREFUSED`, `ENOTFOUND`,
  `EAI_AGAIN`, `ECONNRESET`, `ETIMEDOUT`).

Tests:
- `octipus-core/tests/classification.rs`: 52-row error mapping table. Each row
  is asserted against its intended reason and compared field by field
  (reason, recovery, message, retryAfterMs) with Node's `classifyError`
  through `tests/classification-peer.ts`.
- `octipus-models/tests/fake_provider.rs`: the conformance fake provider, run
  by `tests/fake-provider-peer.ts`. Matrix: `openai`, `gemini`, `deepseek`,
  `anthropic` and `ollama`, each with `complete` and `stream`. Cases: text, a
  tool call, a tool-result round trip, parallel calls, text plus a call with a
  system prompt, and eight HTTP statuses (429, 401, 403, 402, 400, 404, 500,
  503). Every request must match a scripted rule (no unmatched requests).
  Streamed text must arrive in at least two deltas. Whole and streamed call
  ids must agree.
- `octipus-models/tests/stream_edges.rs`: 17 cases on a raw socket. They cover
  streams cut mid-argument (repaired) or before Anthropic's `message_delta`,
  frames split inside a UTF-8 character, data after `[DONE]`, error and
  garbage payloads mid-stream (OpenAI, Anthropic `error` event, Ollama
  `error` line), unrepairable arguments, empty `choices`, `Retry-After`,
  refused connections, the idle timeout, and the request body of each dialect.

Verified (rust/): `cargo fmt --check`, `cargo clippy --all-targets
--all-features -- -D warnings`, `cargo test` (302 passed, 0 failed,
2 ignored) and `cargo deny check` all exited 0. In conformance/, unchanged by
this item, `npm test` (160 passed plus 14), `npm run lint`,
`npm run typecheck` and `npm run coverage` all exited 0. No containers remain
(filter `label=octipus-rust-test=1`). src/, mcp-server/ and web/ are
unchanged.

Open deviations, recorded but not fixed in this item:
- Transport and parse error messages use reqwest/serde wording (for example
  `error sending request ...`, `expected value at line 1 column 2`), not
  V8/undici wording (`Connection error.`, `Unexpected token ...`). The
  classification is the same because the codes and key phrases are kept. The
  messages differ.
- `collect` does not port `stripJsonThinkingLeak` or the DeepSeek
  chat-template leak recovery. Ollama `thinking` deltas and DeepSeek
  `reasoning_content` are not surfaced.
- Not ported yet:
  - `transformMessagesForProvider` (pairing and id repair).
  - Media content parts.
  - Prompt-cache markers and keys.
  - JSON mode and response format.
  - Thinking budgets.
  - Per-provider request quirks other than OpenAI's o-series and gpt-5
    handling (Mistral, DeepSeek, Grok, OpenRouter and similar).
  - The Anthropic OpenAI-compatible fallback (`ANTHROPIC_NATIVE_MESSAGES=0`).
  - Ollama `/v1` routing, `num_ctx` and `keep_alive`.
  - Embeddings, OCR, image generation, `vertex`, `voyage`, `typesafe`,
    `local-*` and the CLI providers (item 3i).
- No 429 retry (Node's `fetchWithRetryAfter` and the SDKs' `maxRetries`).
  Retry and failover belong to the registry and circuit breaker (item 2c-2).
- API keys are passed in by the caller. Env and vault key resolution
  belongs to the registry (item 2c-2).

## Item 2c-1 QA handoff — 2026-11-25

Tested implementation `bf283429` on `rust-port`. Added seven regression tests
and one opt-in benchmark; no production behavior changed:

- `octipus-models/src/usage.rs`: zero versus absent/invalid usage, null alias
  fallback, cache subset lower bounds, reasoning counters and negative cost.
- `octipus-models/tests/stream_edges.rs`: interleaved sparse tool indices,
  trailing usage-only events with zero counts, multiline SSE with comments,
  invalid whole-response JSON in all three dialects, and the 500-character
  Unicode error-body boundary. Local sockets use ephemeral ports.
- `octipus-models/tests/fake_provider.rs`: extend the complete/stream matrix
  to Mistral, Grok, OpenRouter, Moonshot, ZAI and Meta. Together with the
  original cases, 11 provider presets exercise text, calls, tool round trips,
  parallel calls, system text plus a call and eight HTTP error statuses.
  Each provider asserts all 26 requests matched its isolated fake script.

Verification commands and actual exits (all 0):

| cwd | Command | Evidence |
| --- | --- | --- |
| `rust/` | `cargo test` before test additions | 302 passed, 0 failed, 2 ignored |
| `rust/` | `cargo test -p octipus-core --test classification` | 3 passed, including 52-row Node differential mapping |
| `rust/` | `cargo test -p octipus-models` before additions | 25 passed, 0 failed |
| `rust/` | `cargo test -p octipus-models` after additions | 32 passed, 0 failed, 1 ignored |
| `rust/` | `cargo fmt --check` | No output |
| `rust/` | `cargo clippy --all-targets --all-features -- -D warnings` | Finished dev profile |
| `rust/` | `cargo test` after additions | 309 passed, 0 failed, 3 ignored |
| `rust/` | `cargo deny check` | advisories ok, bans ok, licenses ok, sources ok |
| `rust/` | `cargo test -p octipus-models --test stream_edges benchmark_collect_coalesced_frames -- --ignored --nocapture` | 1 passed; 1024 frames in 17.592623 ms |
| `conformance/` | `npm test` | 160 passed plus 14 security peer tests, 0 failed |
| `conformance/` | `npm run lint` | Checked 39 files; no fixes |
| `conformance/` | `npm run typecheck` | No diagnostics |
| `conformance/` | `npm run coverage` | HTTP 112/796, WS client 4/26, WS server 6/24, MCP 88/88; native notifications gate passes |
| repo root | `git diff --exit-code 9bbccc50 -- src mcp-server web` | Empty output |
| repo root | `git diff --check` | Empty output |
| repo root | `docker ps -a --filter label=octipus-rust-test=1 --format "{{.ID}} {{.Names}}"` | Empty output after full suite |

Full workspace tests ran through the host background runner so the earlier
60-second foreground timeout did not truncate them. Exit markers and complete
logs are local ignored files `rust/target/qa-2c1-{baseline,final}.{exit,log}`.
The benchmark is observational, includes local HTTP transport, has no timing
assertion and makes no Node-relative performance claim. Three ignored tests
are manual benchmarks; the new model benchmark was run explicitly above.
Rust line/branch coverage was not measured. The conformance coverage report
is contract coverage, not Rust code coverage. npm emitted its existing warning:
`Unknown env config "store-dir"`.

No new failing behavior found. Existing fidelity gaps in the implementation
handoff remain open under item `2c-1b` (`eb0f0891`); registry/key/retry work
remains `2c-2`. These tests do not establish full Node provider parity.
No differential recording/compare or full-stack web run was performed in this
provider-only QA item. Proxy table unchanged: health/metrics and notifications
are native; other backend groups remain proxied. No reference directories,
store checkouts, upstream branches or PRs changed. Test containers were removed
by their harnesses; no arena containers were touched.

## Item 2c-1 review fixes — 2026-11-25

Review of `bf283429`/`1aebc484` found two defects, both reproduced and now fixed
in `rust/crates/octipus-models/src/client.rs`:

- Redirects: reqwest's default policy follows cross-origin redirects and strips
  only `Authorization`, so the Anthropic `x-api-key` reached the redirect target.
  The provider client now follows redirects only within the origin of the
  request (at most 10); a cross-origin redirect stops and surfaces as the 3xx
  error, classified like any other non-2xx answer.
- Streaming: a streamed request had no bound before the first byte, so a
  server that never sent headers, or sent an error status with a stalled body,
  held the caller forever. Headers and the error body of a stream are now
  bounded by the request timeout (120 s by default) and fail as `ETIMEDOUT`
  (`network_timeout`, `retry_backoff`); the idle timeout still governs the
  body of a successful stream.

Regression tests in `tests/stream_edges.rs`:
`cross_origin_redirect_does_not_forward_the_key`,
`stream_headers_are_bounded_by_the_request_timeout`,
`stream_error_body_is_bounded_by_the_request_timeout`. Against the previous
`client.rs` the first two hang past 60 s, so they discriminate.

Gates: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`,
`cargo test` (312 passed, 0 failed, 3 ignored) and `cargo deny check` exit 0;
in `conformance/`, `npm test`, `lint`, `typecheck` and `coverage` exit 0.
Deviation: Node's fetch-based clients follow cross-origin redirects; the Rust
client deliberately does not. Proxy table unchanged. Fidelity gaps remain
under `2c-1b`.

## Item 2c-1b handoff: octipus-models request/response fidelity — 2026-11-25

Scope: `rust/crates/octipus-models` only. No route group moved native, so the
proxy table is unchanged: health/metrics and notifications are native, and
every other backend group is proxied. src/, mcp-server/ and web/ are unchanged.

Ported from the Node providers:

- **History repair (`transform.rs`).** `transformMessagesForProvider`: tool-call
  ids normalised (a hash for long ids or ids that are all invalid
  characters), `<think>`/`<thinking>`/`<reasoning>` blocks stripped from
  assistant text, and pairing enforced both ways (orphan results dropped,
  placeholder results added). Gemini uses `sanitizeGeminiHistory` instead.
- **Request bodies (`body.rs`).** One builder per Node provider class:
  `openai`, `deepseek`, `mistral`, `grok`, `moonshot`, `zai`, `meta`,
  `openrouter`, `gemini`, `ollama` (`/v1` and native `/api/chat`), and
  `anthropic` (native Messages, plus the OpenAI-compatible fallback under
  `ANTHROPIC_NATIVE_MESSAGES=0`). Any other name on the Anthropic dialect is
  built as `custom-anthropic`. The builders cover:
  - Media parts: OpenAI `image_url` and `input_audio`, Anthropic image
    blocks, Ollama `images`.
  - Per-provider quirks:
    - `DeepSeek`: forced tool choice coerced to `auto` on reasoning models,
      and `reasoning_content` echoed back (`" "` when empty).
    - Mistral: 9-character tool ids, Magistral reasoning echo, and the
      `prompt_cache_key` affinity key.
    - Grok: the `x-grok-conv-id` header.
    - Moonshot, ZAI and Meta: reasoning echo.
    - `OpenRouter`: Claude rules, the `user` affinity key, provider routing
      with the sticky pin and `require_parameters`, reasoning echo per model,
      and OpenAI-shape `cache_control`.
    - Gemini: schema sanitising and verbatim replay of signed tool calls.
    - `OpenAI`: o-series and gpt-5 token and temperature rules.
  - JSON mode per dialect. Several Node classes omit `response_format` when
    streaming, and so does Rust. Ollama native uses `format: "json"`.
    Anthropic uses `output_config` for a JSON Schema, or a system
    instruction for JSON-object mode.
  - Prompt-cache markers (`prompt_cache.rs`): the volatile split, the install
    tier `sharedEnd` as a UTF-16 offset, TTLs per policy and pacing, history
    and tool breakpoints, tool search with `defer_loading`, the replayed
    thinking binding with its beta header, and the OpenAI retention fallback.
    The fallback retries once without `prompt_cache_retention` or
    `prompt_cache_options` after a 400 and remembers the model.
  - Ollama routing. `/v1` is the default, with `keep_alive` and the
    placeholder key `ollama`. Native `/api/chat` is used for `think: false`,
    JSON mode, or a pinned `context_length`. Native requests carry `num_ctx`,
    and a prompt that does not fit is refused before sending. A native-mode
    stream is answered by one whole call, replayed as chunks.
- **Responses and streams (`wire.rs`).** Reasoning is surfaced as follows:
  - `DeepSeek` and Mistral: `reasoning_content`.
  - Moonshot, ZAI and Meta: streamed reasoning arrives with the finish chunk.
  - Ollama: `/v1` `reasoning`, and native `thinking` when streaming. Node's
    whole native path drops thinking, and so does Rust.
  - Anthropic: thinking and signature blocks are kept in
    `providerRaw.anthropicContent`, both whole and streamed.
  - `OpenRouter`: `reasoning_details` are merged per index or id and kept
    with `reasoning` in `providerRaw`. The upstream provider is pinned.
  - Gemini: the `thought_signature` tool calls go into `providerRaw`.

  `DeepSeek` template leaks are recovered in `complete` and at the stream
  finish. Provider-specific "no choices" messages are kept.
- **Collect (`client.rs`).** `stripJsonThinkingLeak` is skipped in JSON-object
  mode. `DeepSeek` template-leak recovery runs when the stream made no calls;
  when nothing can be recovered the result is `TOOL_CALL_INVALID`.
  `provider_raw` is shallow-merged. `leak.rs` ports `stripJsonThinkingLeak`
  and `deepseek-template-recovery.ts`.
- **Other ports.** `thinking.rs` ports `adjustMaxTokensForThinking` and
  `supportsThinking`. `prompt_cache.rs` also ports `CacheKeyPartitioner`,
  `promptCacheKey` and `cacheAffinityKey`.
- **Serialisation.** `serde_json` now has `preserve_order`, so tool-call
  `arguments` strings and cached prefixes serialise in Node's key order.
  Integral sampling numbers serialise as `1`, not `1.0`.

Evidence:

- `tests/node_parity.rs` together with `tests/provider-peer.ts` and the shared
  `tests/fixtures/provider-parity.json`.
  - 29 body cases. Each runs whole and streamed, so 58 requests. The cases
    cover every provider above, including the Anthropic compat fallback,
    custom Anthropic with Claude and non-Claude models, Ollama in its four
    routes, cache policies and pacing, deferred tools, replayed thinking,
    media, and orphan or missing tool results.
  - Each request's URL, provider headers and body are compared with the
    request Node sends for the same `CompletionOptions`, with `fetch`
    stubbed in Node. The JSON comparison is key-order-insensitive; strings
    are compared exactly.
  - 21 response cases cover whole and streamed replies, reasoning,
    `providerRaw`, leak recovery and errors.
  - 16 collect cases replay Node's own `stripJsonThinkingLeak` and
    `parseDsmlToolCalls` test vectors through `collectStream`, plus the
    reasoning and `providerRaw` merges and id-less fragments.
  - Result: all 66 cases match Node, except three declared deviations (below).
- `openai_retention_is_dropped_after_a_400`: one retry without the field, and
  the field is not sent again.
- Unit tests port Node's vectors for leaks, the tool-choice guard, thinking
  budgets and the prompt-cache key partitioner.
- `fake_provider.rs` runs the Ollama matrix on both routes (`/v1` and native).
  The `stream_edges.rs` native-Ollama cases now pin a context window.

Verified (rust/): `cargo fmt --check`, `cargo clippy --all-targets
--all-features -- -D warnings`, `cargo test` and `cargo deny check` all exit 0.
In conformance/, `npm test`, `npm run lint`, `npm run typecheck` and
`npm run coverage` exit 0. Coverage is unchanged: HTTP 112/796, WS client
4/26, WS server 6/24, MCP 88/88.

Deliberate deviations. Known issues 13 and 14 are fixed in Rust and declared
as `rustDeviation` in the fixture; the test also asserts that Node still
differs:

- 13: a zero-argument Claude tool call streams an empty input. Node throws
  `SyntaxError` on it; Rust parses it as `{}`.
- 14: Node's `collectStream` keeps only the last reasoning chunk; Rust
  concatenates the chunks.

Open deviations, recorded but not fixed:

- Error wording differs from Node in these cases (classification is the same,
  because it is driven by status):
  - Gemini whole: Node keeps `error.message` without the status prefix.
  - custom-anthropic: Node's `extractErrorMessage`.
  - `OpenRouter` 429 and 402: Node rewords them as "OpenRouter rate limit
    (upstream: …)" and "credit exhausted".
  - Rust keeps the 2c-1 wording in these cases.
- Not ported in this item:
  - `applyProviderSettings`, the registry-side settings: reasoning effort,
    Anthropic thinking budgets, Gemini `cachedContent`, `strictSchema`, and
    the call site for `prompt_cache_key`. These belong with the registry
    (2c-2). `adjust_max_tokens_for_thinking` and `prompt_cache_key` are
    ported, but nothing calls them yet.
  - Custom-provider row config: `auth` header or query, `pathOverride` and
    `extraHeaders`. The Rust custom Anthropic provider uses `base + /messages`
    and `x-api-key`.
  - The `litellm`, `custom-openai` and `custom-gemini` providers.
  - The per-request `options.endpoint` override.
  - Log-only paths: `detectTruncation` and `reportInputTransformations`.
  - `stripSignedReasoning`, which belongs to the agent loop.
  - 429 retry and SDK `maxRetries`, which belong to 2c-2.

## Item 2c-1b independent QA handoff — 2026-11-25

Tested implementation `3ce2bac3` on `rust-port`. Added
`rust/crates/octipus-models/tests/fidelity_edges.rs`: six deterministic tests
and one explicitly invoked informational benchmark. Scope is this item only.

Coverage added:

- Happy path: streaming retention fallback removes both lifetime fields,
  retries once, remembers that model and leaves another model unaffected.
- Error cases: unrelated HTTP 400 and retention-naming HTTP 500 preserve the
  provider failure without retry; malformed DSML without structured calls is
  `ToolCallInvalid` with the provider identity.
- Boundaries: empty metadata does not erase a previous value; Unicode
  reasoning fragments concatenate; opaque provider fields shallow-merge,
  including explicit null; structured calls take precedence over DSML-like
  text; only `json_object` exempts thinking-prefix stripping, not `json_schema`.
- Isolation: finite HTTP peers bind ephemeral loopback ports and are joined;
  retention models have test-specific names. No external provider calls.
- Performance: collect 10,000 Unicode reasoning fragments with exact-output
  assertion and no timing threshold. Explicit run measured 11.891787 ms in
  debug mode; this is observational, not a Node comparison.

Acceptance evidence:

1. Existing `node_parity` passed before changes and again inside the final
   workspace run. Its shared fixture has 29 request cases (whole and stream),
   21 response cases and 16 collect cases. Requests compare URLs, headers and
   key-order-insensitive JSON; embedded argument strings compare exactly.
2. Existing response fixtures exercise Ollama, DeepSeek and Anthropic whole
   and streamed reasoning/provider payloads. Native Ollama whole-response
   thinking remains absent, matching Node; the fixture explicitly pins that
   behavior. The Ollama `/v1` whole response does expose reasoning.
3. Node leak vectors pass. Known issues 13/14 remain the three explicitly
   declared fixture deviations, with assertions that Node still differs.
   Added precedence/error/response-format regressions also pass.
4. All four Rust gates pass. Conformance gates also pass.

Commands and actual results (cwd relative to repository):

| cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust/ | `cargo test -p octipus-models --test node_parity` | 0 | 2 passed, 0 failed |
| rust/ | `cargo test -p octipus-models` (baseline) | 0 | 58 passed, 0 failed, 1 ignored across binaries |
| rust/ | `cargo fmt --check` (baseline and final) | 0 | empty output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` (baseline and corrected final) | 0 | Finished dev profile |
| rust/ | `cargo test` (baseline and final) | 0 | Final: 341 passed, 0 failed, 4 ignored across binaries |
| rust/ | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| conformance/ | `npm test` | 0 | tests 160; pass 160; fail 0 |
| conformance/ | `npm run lint` | 0 | Checked 39 files; no fixes applied |
| conformance/ | `npm run typecheck` | 0 | tsc --noEmit, no diagnostics |
| conformance/ | `npm run coverage` | 0 | HTTP 112/796; WS client 4/26; WS server 6/24; MCP 88/88 |
| rust/ | `cargo fmt` | 0 | formatted new tests |
| rust/ | `cargo test -p octipus-models --test fidelity_edges` (initial) | 101 | 5 passed, 1 failed, 1 ignored: test incorrectly expected stripping of mixed business JSON |
| rust/ | `cargo test -p octipus-models --test fidelity_edges` (corrected) | 0 | 6 passed, 0 failed, 1 ignored |
| rust/ | `cargo test -p octipus-models --test fidelity_edges -- --ignored --nocapture` | 0 | 1 passed; 10,000 fragments in 11.891787 ms |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` (first new-test run) | 101 | semicolon_if_nothing_returned in test callback; corrected |

No implementation defect found. Initial failures were in new test code:
changed the JSON vector to a pure thinking prefix followed by visible text,
and added the required callback semicolon. npm emits the existing warning
`Unknown env config "store-dir"`; all npm commands above exit 0.
No Rust line/branch coverage percentage collected; the coverage figures above
measure contract operations, not Rust execution.

Proxy state unchanged: registry marks `notifications` native (three HTTP
operations), alongside `/health` and `/metrics`; other route groups remain
proxied. No live Node/Rust conformance compare or full-stack web E2E rerun in
this QA item. Existing error-wording/custom-provider deviations stay assigned
to 2c-1c; registry-side settings remain in 2c-2.

Cleanup verified through host shell (no dedicated container-list tool exposed):
`docker ps -a --filter label=octipus-rust-test=1 --format "{{.ID}} {{.Names}}"`
and `docker ps -a --filter name=octipus-rust-db-test- --format "{{.ID}} {{.Names}}"`
both exit 0 with empty stdout. No arena containers touched. No push or GitHub
action; Node reference directories unchanged.

## Item 2c-1b review fix: JavaScript JSON semantics — 2026-11-25

Review of `3ce2bac3`/`d7963289` found that embedded tool-call argument
strings were serialised with serde (`1.0`, insertion key order) where Node uses
`JSON.stringify` (`1`, array-index keys first). Fixed at the shared root in
`rust/crates/octipus-models/src/js.rs`:

- `js::stringify` implements `JSON.stringify` over `serde_json::Value`:
  ECMAScript `Number::toString` (shortest round-trip digits, `1e+21`, `1e-7`,
  `0.000001`, `-0` as `0`) and JavaScript own-property order (canonical array
  indices below 2^32 - 1 ascending, then insertion order). Used for every
  argument string Node builds with `JSON.stringify` (OpenAI-family request
  bodies, Ollama native stream/whole replay, DeepSeek DSML recovery), for
  `estimatePromptTokens`, and for the HTTP request body itself, so Rust sends
  the bytes Node sends.
- `js::normalize` gives a `Value` the shape `JSON.parse` gives JavaScript
  (integral numbers as integers, JavaScript key order). Applied to tool-call
  arguments at the two `Completion` exits (`Provider::complete`, `collect`)
  and to argument objects embedded in Anthropic `tool_use.input` and Ollama
  native `tool_calls`.
- `js::number` maps integral doubles beyond 2^53 to the integer of their
  shortest JavaScript digits (`12345678901234567000`), so serde and JavaScript
  print them identically.
- `serde_json` `float_roundtrip` is enabled for octipus-models (feature
  unification makes it workspace-wide): the default parser is not correctly
  rounded and produced a different double than `JSON.parse` for
  `123456789012345680000`.

Evidence: shared fixture gained message set `jsNumbers` (integral floats,
`-0.0`, exponent boundaries, values above 2^53 and 2^64, index-like keys
`2`, `10`, `4294967294` vs non-index `01`, `4294967295`, nested objects and
arrays, plus a string-argument call) and 15 cases: 13 request cases across
OpenAI, Anthropic native and compat, DeepSeek, Mistral, Grok, OpenRouter,
Moonshot, Z.ai, Meta, Gemini, Ollama `/v1` and Ollama native, and 2 Ollama
native response cases (whole and streamed object arguments). The test masks
the clock stamp in Ollama native call ids (`call_<ms>_<n>`). With the source
fix stashed, 28 of 81 cases differ; with it, all match.

| cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust/ | `cargo fmt --check` | 0 | empty output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | no diagnostics |
| rust/ | `cargo test --workspace` | 0 | 344 passed, 0 failed, 4 ignored |
| rust/ | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| rust/ | `cargo test -p octipus-models --test node_parity` (source fix stashed) | 101 | 28 of 81 cases differ |
| conformance/ | `npm test` | 0 | tests 160; pass 160; fail 0 |
| conformance/ | `npm run lint` | 0 | no diagnostics |
| conformance/ | `npm run typecheck` | 0 | no diagnostics |
| conformance/ | `npm run coverage` | 0 | native groups: notifications; coverage.json unchanged |

Known issues 13/14 deviations unchanged. Proxy table unchanged. No test
containers remain (`docker ps -a --filter label=octipus-rust-test=1` empty).

#### Item 2c-1b QA follow-up: shortest-digit tie rounding

QA of 2bd4f70c found `number_to_string` taking digits from Rust's `{:e}`,
which on an exact tie between two shortest round-trip candidates rounds half
up, while ECMAScript `Number::toString` picks the even digit
(`0.16704177856445312`, Rust gave `...313`); 35 of 106240 sampled doubles
differed. Digits now come from `ryu` (round-half-even, already in the lockfile
via serde_json, now a direct octipus-models dependency). A differential probe
of 199977 doubles (random bit patterns incl. subnormals, decimal fractions,
dyadic fractions) against Node `String(x)` gives 0 mismatches. Unit test
`numbers_print_like_javascript` gains tie, `5e-324`, `f64::MAX` cases; the
`jsNumbers` fixture gains tie values in object and string arguments.

| cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust/ | `cargo fmt --check` | 0 | empty output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | no diagnostics |
| rust/ | `cargo test` | 0 | 344 passed, 0 failed, 4 ignored |
| rust/ | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| rust/ | `cargo test -p octipus-models --test node_parity` | 0 | 81 of 81 match |
| rust/ | same, `js.rs` + `Cargo.toml` fix stashed | 101 | 22 of 81 cases differ |
| conformance/ | `npm test`, `npm run lint`, `npm run typecheck`, `npm run coverage` | 0 each | |

No test containers remain.

#### Item 2c-1b QA re-verification of 3b049ea6

Added three deterministic regressions for the shortest-digit tie fix:

- `js::tests::numeric_json_matches_node_for_seeded_bits_and_boundaries`
  compares 200,345 IEEE-754 bit patterns with Node `JSON.stringify`, using
  a fixed xorshift seed, dyadic fractions, signed zero, non-finite values,
  subnormals, maximum finite values, and neighbours of decimal notation and
  safe-integer boundaries. Bit strings give Node exactly the same doubles.
- `numeric_argument_ties_reach_http_peer_as_javascript_bytes` captures a real
  OpenAI-compatible HTTP request and asserts exact embedded argument bytes.
- `collected_numeric_arguments_resend_without_rounding_or_order_drift`
  splits a decimal token across stream chunks, collects the call, and checks
  that its next request retains JavaScript number and property-order semantics.

Both provider regressions include three halfway values, negative zero,
`1e-7`/`1e-6`, `1e20`/`1e21`, the smallest subnormal, a rounded unsafe
integer, and index-like keys. Existing error-path, reasoning, providerRaw,
leak-recovery and cache-retention tests remain green.

Mutation check: temporarily replaced only the ryu digit source with the old
Rust `{:e}` formatter, then restored it before final verification. The numeric
oracle failed at bits `3fc561a000000000` (`0.16704177856445313` versus Node's
`0.16704177856445312`), and both provider regressions failed on the expected
three argument values. No production behaviour changed in this QA stage.

| cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust/ | `cargo test --workspace` (baseline) | 0 | existing suite green before adding tests |
| rust/ | `cargo test -p octipus-models -- --nocapture` | 0 | 70 passed, 0 failed, 2 ignored; 200,345 numeric comparisons match; all 81 Node peer scenarios pass |
| rust/ | `cargo test -p octipus-models numeric -- --nocapture` (old formatter mutation) | 101 | numeric oracle fails; 1 passed, 1 failed |
| rust/ | `cargo test -p octipus-models --test fidelity_edges numeric -- --nocapture` (old formatter mutation) | 101 | 0 passed, 2 failed |
| rust/ | `cargo fmt --check` | 0 | empty output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | no lint diagnostics |
| rust/ | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| rust/ | `cargo test -p octipus-models --test fidelity_edges benchmark_fragmented_reasoning -- --ignored --nocapture` | 0 | 1 passed; 10,000 fragments in 13.493762 ms (informational, no timing assertion) |
| rust/ | `cargo test --workspace` (final, fixed formatter restored) | 0 | 347 passed, 0 failed, 4 ignored |
| conformance/ | `npm test` | 0 | tests 160; pass 160; fail 0 |
| conformance/ | `npm run lint` | 0 | 39 files checked; no fixes |
| conformance/ | `npm run typecheck` | 0 | no type diagnostics |
| conformance/ | `npm run coverage` | 0 | HTTP 112/796, WS client 4/26, WS server 6/24, MCP 88/88; notifications native-group gate passes |

Coverage above measures contract operations, not Rust line coverage (not
measured in this stage). npm emitted its existing warning: `Unknown env config
"store-dir". This will stop working in the next major version of npm.` The
conformance tests also intentionally log error cases; the runner reports zero
failures. No new implementation issue found. Known issues 13/14 deviations,
2c-1c and 2c-2 deferred scope, and the proxy table remain unchanged. No route
group became native. No push or GitHub action performed; Node reference files
unchanged. Both `docker ps -a --filter label=octipus-rust-test=1 --format
"{{.Names}}"` and the corresponding `name=octipus-rust-db-test-` check exited 0
with empty stdout after the final suite.

## Item 2c-2 handoff: octipus-models token counting, circuit breaker, cost, capabilities — 2026-11-25

Scope: the pure, DB-free parts of `src/models` and `src/utils/token-count.ts`
in `rust/crates/octipus-models`. No route group moved native; the proxy table
is unchanged (native: `notifications`, `/health`, `/metrics`).

- `tokens.rs` ports `estimateTokens`, `truncateToTokens` and
  `truncateLinesToTokens` on tiktoken-rs `o200k_base` (js-tiktoken 1.0.21 in
  Node). Node's semantics are kept in UTF-16: the 256-unit split of long
  non-whitespace runs (JavaScript `\s`, including U+FEFF and excluding
  U+0085), lone surrogate halves at a split encoded as U+FFFD, the special-token
  fallback to chars/4 (UTF-16 units), `TextDecoder` replacement and `trimEnd`.
  Node's LRU memo cache is not ported; it does not change counts.
- `breaker.rs` ports `CircuitBreakerRegistry` with an injectable millisecond
  clock: closed/open/half-open, consecutive-failure and error-rate (10 results,
  exclusive window cutoff) opening, half-open probe allowance,
  `CircuitOpenError` wording and `retry in Ns`, status JSON (`|| null`
  semantics, `openedAt` kept after closing, successes counted as of the last
  record), creation-order listing, reset of unknown providers as a no-op.
- `cost.rs` ports `estimateCost`, `billableTokens`, the row choice of
  `CostTracker.pricingModel` (`pick_pricing_model`, applied to the rows its
  query returns) and the row `logUsageWithCost` inserts (`cost_entry`:
  cost source, reported-cost validation, pricing source and snapshot, cache
  savings, `usageAvailable`, funding, metadata merge).
- `capabilities.rs` ports `inferInputsFromFamily` (Gemini's negative lookahead
  as a post-match suffix check; ASCII regex semantics), `detectOllamaInputs`,
  `detectInputs` and `upgradeFlags`.

Tests:
- `tests/models_parity.rs` + `tests/models-peer.ts` + fixture
  `tests/fixtures/models-parity.json`: 378 scenarios against Node; 363 equal,
  15 declared known-issue-16 deviations (Node throws on a special token; the
  test checks Node's error and Rust's chars/4 truncation instead).
  28 token corpus texts (ASCII, German, CJK, emoji ZWJ/modifiers, CRLF code,
  Unicode whitespace, combining marks, RTL/Indic, runs of 256/257/1000
  letters, `=` lines, emoji runs split mid-pair and aligned, CJK run, base64,
  special tokens whole, split across run pieces and inside a piece) with
  counts and `truncateToTokens` at budgets 1/3/5/10/100; 5
  `truncateLinesToTokens` cases; 8 breaker scripts with a pinned clock (one
  output per event); 21 `logUsageWithCost` rows with Node's database replaced
  by one returning the case's `model_config` rows; 55 model ids through the
  family table.
- Mutation checks (each applied alone, then restored): `MAX_RUN` 255 → 10
  diffs; inclusive window cutoff → 1 diff (case `window boundary is
  exclusive`); keeping a stale `reportedCost` metadata key → 1 diff.
- Unit tests in each new module, including the breaker state machine
  (open, half-open probe, half-open failure, error rate, window expiry,
  reset/listing).

| cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust/ | `cargo fmt --check` | 0 | empty output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | no diagnostics |
| rust/ | `cargo test` | 0 | 361 passed, 0 failed, 4 ignored |
| rust/ | `cargo test -p octipus-models --test models_parity -- --nocapture` | 0 | 378 scenarios: 363 equal, 15 declared issue-16 deviations checked |
| rust/ | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| conformance/ | `npm test` | 0 | 160 + 14 passed, 0 failed |
| conformance/ | `npm run lint`, `npm run typecheck`, `npm run coverage` | 0 each | HTTP 112/796; native groups: notifications |

New dependency: `tiktoken-rs` 0.12 (MIT; brings `fancy-regex`, `bstr`,
`rustc-hash`), accepted by `cargo deny`.

Deviation (declared in the fixture, asserted against Node): known issue 16,
`truncateToTokens` throws on special tokens in Node; Rust takes the chars/4
path.

Not ported in this item, moved to new item `2c-3` (`c9fd0c4b`): the DB-backed
`ModelRegistry` (lookup/resolution, env and vault keys, `applyProviderSettings`,
429 retry and breaker-driven failover, extension-model pricing fallback, the
capability boot pass) and the `CostTracker` SQL (pricing-model query,
`cost_log` insert, usage aggregates). The cost-log warn-once log line for
missing cache rates is log-only and not ported. No containers were created.
src/, mcp-server/ and web/ are unchanged.

## Item 2a-3 follow-up `8474cc6c`: settings snapshot and quota cache — 2026-11-25

The native pipeline read the `settings` rows and the `user_quotas` row on
every request. Node does neither: `SettingsService` loads every row at boot
(`warmCache`), then changes a value only when a `settings:changed`
notification arrives (`refreshConfigKey`), and `QuotaManager` caches each
user's effective cap for `QUOTA_TTL_MS` (10 s). The per-request reads made
native requests see changes Node never sees, see them at other times, and
answer 500 during a settings database outage where Node answers from
memory. This item makes the timing Node's.

Settings (`rust/crates/octipus-api/src/pipeline/settings.rs`, `Live`):

- One background task per front listens on `settings:changed`, then loads
  the snapshot (row > registry env var > default), so no change can fall
  between listening and loading. Each event replaces its key's value, as
  `refreshConfigKey` does; a delete publishes the registry default, which
  is applied the same way. A row written without a notification stays
  invisible, as in Node.
- Boot-fixed keys stay at the first snapshot: `api.corsOrigins` (Node's
  CORS plugin is built once in `createServer`) and `security.sessionMaxAge`
  / `security.mobileSessionMaxAge` (`SessionManager`'s constructor; Rust
  uses them for the session index TTL).
- Before a first snapshot exists (settings unreadable since start), a
  native request is handed to Node, which answers from the settings it
  holds. A served snapshot survives a later outage. The private listener
  pool now inherits the query pool's acquire timeout, so an unreachable
  database is noticed within that timeout.
- Barrier: each process has its own listener, so a client could otherwise
  read a native route before the front applied a change Node already
  answered for. After Node answers a non-GET/HEAD/OPTIONS request the
  front proxied, the front publishes on its own channel
  (`octipus-rust:settings-barrier`, Node never listens) and waits, at most
  2 s, until its listener sees that notification. Node publishes before it
  answers and Postgres delivers notifications in commit order, so every
  earlier change has been applied by then.
- A lost listener connection (`Subscriber::try_recv` → `None`, new in
  `octipus-db`) reloads the rows, keeping the boot-fixed values, because the
  events published meanwhile are gone; Node's own connection received them.
- runtime-loader parity: an empty stored string whose registry default is
  empty falls back to the variable (`artifacts.host` with `ARTIFACTS_HOST`).

Quota (`pipeline/mod.rs`, `QuotaCache`): the effective per-minute cap
(override, else `api.rateLimitMax` at the time of the read) is cached per
user for 10 s with Node's `CACHE_MAX` eviction; failed reads are not
cached. A proxied PATCH/DELETE under `/api/admin/quotas/` (Node's
`setOverride`/`clearOverride`) clears the cache after Node answers, so an
admin's change applies to the next request as in Node. As in Node, a
changed `api.rateLimitMax` reaches a user's cached cap only after the TTL
or an override write.

JS number semantics (`js_number`): `Number()` for `0x`/`0o`/`0b` literals
(unsigned only), `Infinity` with an optional sign, and decimal overflow to
±Infinity. Numbers no longer pass through `serde_json::Value`, which cannot
hold Infinity. `API_RATE_LIMIT_PER_MINUTE=Infinity` falls back to 600 like
Node's `Number.isFinite` check; a stored or notified non-finite
`api.rateLimitMax` disables the per-user layer like Node.

### Regression coverage

- Unit (`settings.rs`, `mod.rs`): radix literals, signed radix, empty radix,
  `Infinity` spellings, overflow and underflow; stored/env numbers keeping
  Infinity and radix values; row types `json`/`string` for a number key;
  empty-string env fallback; events changing live keys and leaving boot
  keys, `null` → NaN; reload keeping boot keys; the task state machine
  (outage marks only a missing snapshot down, events need a snapshot,
  barriers only for this front's nonce and never backwards); an unreachable
  database answering `None` without waiting for a settle; quota cache TTL
  boundary, clear, and the 5 000-entry eviction; baseline limit for
  `Infinity`, `1e999`, `0x10`, `0b11`.
- Postgres (`tests/pipeline_pg.rs`, throwaway containers):
  `settings_and_quota_changes_follow_node_timing` — cold boot snapshot; a
  row written without notification stays invisible; a notified change is
  applied before the answer to the write, while the cached cap keeps the
  old default until the admin route clears it; an override written behind
  Node's back shows after the 10 s TTL; CORS unchanged after a row plus
  event, while a front booted later has the new list; a delete event
  restores the registry default; a terminated `LISTEN` backend reloads the
  rows and keeps the boot CORS list.
  `unreadable_settings_since_start_hand_the_request_to_node` (no Docker).
  `router_serves_every_registered_route_natively_with_a_database` takes
  over the generic route-table check; `native_registry.rs` now expects
  `/api` routes over an unreachable database to be handed to Node.
  Existing scenarios that wrote rows directly now write through the
  Node-shaped path (row + notification + proxied write, or the admin
  quota route).

### Verification

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust | `cargo fmt --check` | 0 | no diff |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | finished, no diagnostics |
| rust | `cargo test` | 0 | 387 passed, 0 failed, 5 ignored; `pipeline_pg` 7/7, `native_registry` 7/7 |
| rust | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | 160 + 14 passed; native group `notifications` covered |
| conformance | `npm run compare` (Node) | 0 | 31/31, "No differences from the baseline" |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0, 0 | 31/31 both runs; 27 native responses (21×200, 4×401, 1×400, 1×422), unchanged |

The first full `cargo test` exited 101: `native_registry` still expected
the old contract (unreachable database → native 500). The test was moved
to the new contract as described above; the rerun exited 0. No baseline
re-recording. Container filters `label=octipus-rust-test=1` and
`label=octipus-conformance=1` empty afterwards.

### Proxy table

Unchanged: `/health`, `/metrics` and the three `notifications` operations
native; a native request is now also handed to Node while no settings
snapshot exists; everything else proxied.

### Deviations

Closed from the 2a-3 handoff: settings read per request; `api.corsOrigins`
following a changed row without restart; settings database error → 500;
per-user quota read per request; hex/binary/octal/`Infinity` read as NaN.

Approved by the user on 2026-11-25 (pipeline decision on item `8474cc6c`, "Approve all six as recorded"):

- Writes that do not answer through the front's HTTP proxy (WebSocket
  messages, agents, schedulers, another instance) reach Rust over its
  listener a few milliseconds after Node applied them, the cross-instance
  timing Node itself has; no barrier orders them against the client's next
  request.
- After a lost listener connection Rust reloads the rows and so also picks
  up rows written behind the service's back, which Node only reads at its
  next boot.
- Boot-fixed keys are fixed at each process's own start. If Node and the
  front start on either side of a `api.corsOrigins` or session-age change,
  they differ until both have restarted.
- An admin quota write clears every user's cached cap in Rust (Node: only
  the target's). Rust's and Node's caches fill on their own requests, so
  each answers within its own 10 s window.
- Every proxied write waits for one NOTIFY round trip (at most 2 s with a
  warning if the listener stalls).
- `0x`/`0o`/`0b` literals above 2^53 may round differently (digit fold).

`src/`, `mcp-server/`, `web/` unchanged. No push, no GitHub action.

## Item #31 handoff: non-admin notifications tenancy in differential conformance — 2026-11-25

### Completed scope

The QA follow-up to 2a-3 noted that the notifications conformance scenario
authenticates only as the install admin, so the non-admin refusals had Rust
integration-test evidence (`tests/pipeline_pg.rs`) but no Node differential
evidence. A new conformance-owned scenario `notifications-tenancy`
(`conformance/src/notifications-scenario.ts`, recording
`baseline/31-notifications-tenancy.json`) now seeds a second, non-admin user
`conformance_bob` with his personal workspace, a login session (the
`session:<sha256(token)>` cache row both Node's `SessionManager` and the Rust
front read), a shared space `conf-team` owned by the suite's user and one
unread row each. It records:

- the non-admin's inbox lists only his own row;
- non-admin `POST /notifications/:id/read` on the admin's row answers
  `200 {"success": false}` and the row stays unread (admin `?unread=1` read
  back, DB snapshot);
- `GET /notifications`, `POST /notifications/read-all` and
  `POST /notifications/:id/read` under the denied space header, by id and by
  slug, each answer `404 {"error": "Space not found", "code": "workspace_denied"}`;
- both users' rows unchanged afterwards (API read-back and DB snapshot).

It is a separate scenario so the `30-notifications-native` recording stays as
recorded: re-recording the baseline changed only `index.json` (one new entry)
and added the new file; `00`–`30` are byte-identical. `test/qa.test.ts`
lists the new conformance-owned scenario.

### Verification

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `CONFORMANCE_ONLY=health,auth,model-setup,notifications-tenancy npm run record -- runs/diag-tenancy` | 0 | 5/5 tenancy tests pass on Node |
| conformance | `npm run baseline` | 0 | `git diff --stat baseline` = `index.json` +6 lines; new `31-notifications-tenancy.json` |
| conformance | `npm run compare` (Node, twice) | 0, 0 | "No differences from the baseline" both runs |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0, 0 | "No differences from the baseline" both runs; native 26×200, 6×404, 4×401, 1×400, 1×422 |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | 160 + 14 passed; native group `notifications` covered |
| rust | `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` / `cargo test` / `cargo deny check` | 0 / 0 / 0 / 0 | 392 passed, 0 failed, 5 ignored; deny ok |

The first `npm test` exited 1: `test/qa.test.ts` did not yet list the new
conformance-owned scenario; fixed, rerun exited 0. Container filters
`label=octipus-conformance=1` and `label=octipus-rust-test=1` empty afterwards.

### Proxy table

Unchanged: `/health`, `/metrics` and the three `notifications` operations
native; everything else proxied. The six denied-space refusals are answered
natively by Rust (6×404).

### Deviations

None new. `src/`, `mcp-server/`, `web/` and Rust code unchanged. No push, no
GitHub action.

## Item #31 independent QA handoff — 2026-11-25

Verified implementation commit `e4291f0d` on `rust-port`. Added six deterministic
regression tests in `conformance/test/notifications-tenancy.test.ts` that protect
the recorded evidence: non-admin identity, no membership in the denied shared
workspace, cross-tenant silent false targeting the other user's row, all six
refusals, matching final API read-backs, and both DB rows remaining unread.
Negative cases deliberately corrupt identity, membership, refusal count/status,
success and API/DB state; the evidence assertions must reject each corruption.
These tests protect the baseline, while the live differential runs below exercise
the real endpoints against isolated throwaway databases.

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `npm test` (before additions) | 0 | 160 outer tests passed; nested security runner: 14 passed; zero failures |
| conformance | `npm test` (after first four additions) | 0 | 164 outer tests passed; nested security runner: 14 passed; zero failures |
| conformance | `npm test` (final six additions) | 0 | `tests 166`, `pass 166`, `fail 0`; nested security runner: 14 passed, zero failures |
| conformance | `npm run lint` (twice) | 0, 0 | 40 files checked, no fixes |
| conformance | `npm run typecheck` (twice) | 0, 0 | no TypeScript errors |
| conformance | `npm run coverage` | 0 | HTTP 112/796; WS client→server 4/26; server→client 6/24; MCP 88/88; native notifications gate passed |
| conformance | `npm run compare` (two foreground live Node runs) | 0, 0 | all 32 recordings match, including 5/5 tenancy checks; "No differences from the baseline" |
| conformance | `npm run compare -- runs/node` | 0 | independently checked the intervening background Node recording; zero diff |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (two live runs) | 0, 0 | all 32 recordings match; each run reports native 26×200, 1×400, 4×401, 6×404, 1×422 |
| rust | `cargo fmt --check` | 0 | no formatting differences |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | dev profile finished |
| rust | `cargo test` | 0 | unit, integration and doc-test groups completed without failures |
| rust | `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |

An extra background `npm run compare` launch returned a PID without a terminal
exit status. It is not counted toward the two foreground live-run gates; its
completed recording was separately compared with the command above.
Existing observational benchmarks also ran: 1000 normalization/diff records
took 23.20 ms in the final suite (no timing threshold).

`git diff-tree --no-commit-id --name-status -r e4291f0d -- conformance/baseline`
reports only the new `31-notifications-tenancy.json` and modified `index.json`.
QA did not re-record or modify any baseline or coverage file. Both Docker label
filters (`octipus-conformance=1`, `octipus-rust-test=1`) returned empty stdout
with exit 0 after testing; no arena container was touched.

No new runtime defect found. The documented Node baseline assertion failures
(including legacy `/expert` commands) remain visible and reproduce with zero
diff; they are not passing endpoint assertions. npm emits the existing
`Unknown env config "store-dir"` warning. Proxy table unchanged: `/health`,
`/metrics` and notifications native; other backend traffic proxied. No new
deviations. Reference backend, MCP server and web source unchanged. No push or
GitHub action.

## Item #32 handoff: 2-g1 settings native — 2026-11-25

### Completed scope

Step 1 (commit `33198075`): the new conformance-owned scenario
`settings-native` (`conformance/src/settings-scenario.ts`, recording
`baseline/32-settings-native.json`) covers all 21 operations of the
`settings` tag: the 12 host-bound routes the e2e suite never called
(egress, execution environments ×4, companion maintenance ×3, CLI tools ×4),
non-admin refusals of every admin route (the seeded non-admin of
notifications-tenancy), anonymous access, reads of every value kind,
`SettingsService.set`'s checks (enum, range, safe integer, type, retired),
the `PUT /:key` refusals, batch and reset edge cases, the setup flag, a vault
secret written through Node, and the two cross-group cases the consistency
audit asked for: `security.shellSandbox` written and reset through this group,
read back through `GET /settings/execution-environments` (`legacy.sandbox`,
Node's hot-reloaded config). Baseline re-recorded additively (`index.json` +
the new file; 00–31 byte-identical); two Node compares exited 0.

Step 2, audit verdict (rust-port-consistency.md §4, NATIVE-SAFE): every
native write does what `SettingsService.set` does — the `settings` row
(insert fields of a new key, or value/updated_by/updated_at), the shared cache
key `settings:<key>` (60 s, `Cache.set` text), then NOTIFY on
`channelIdentifier("settings:changed")` with `{key, value, oldValue,
updatedBy}` through `octipus_db::pubsub` (hash and 7000-byte spill ported in
2b) — plus Node's `settings_changed` audit row. Node's subscriber applies the
event to `localCache` and runs its hot-reload handlers. The front then waits
for its own listener (the existing barrier), so the next native read sees the
write as Node's `localCache` does. Secret settings never reach the vault from
Rust: those writes stay with Node (below).

Step 3 (this commit): `rust/crates/octipus-api/src/routes/settings.rs`,
`src/settings_registry.rs`. The registry is captured from Node as data:
`contract/settings-registry.json` (225 definitions, constraints, the boot-schema
check in a form Rust interprets) and `contract/fixtures/settings-validation.json`
(5 454 values run through the real `set` checks, error text included), new
capture step `settings` (`contract/scripts/settings.ts`). The Rust unit test
replays every probe: identical error text for all keys Rust checks. The
settings snapshot (`pipeline/settings.rs`) now also holds `SettingsService`'s
`localCache` (every row, then variable or default per registry key, then each
event). Stored numbers and JSON print as JavaScript does
(`octipus_models::js`, now public). `contract/counts.json` regenerated: it also
lacked the `seeds` counts of 2b, so `npm run contract:test` failed before this
item; it passes now.

Node keeps, decided before the pipeline (no counter moves, body intact):

- the 12 host-bound operations (they spawn processes, inspect the host
  filesystem and PATH, or parse Zod profiles) — they move with the Phase 3
  shell/sandbox work;
- any read naming a system vault secret whose row exists (`getSystemSecret`
  decrypts and updates `access_count`/`last_accessed_at` and writes an audit
  row): `GET /settings` and `GET /settings/category/:c` when one of their
  vault secrets exists, `GET /settings/:key` of such a key; with no row the
  read is native and shows `''` like Node;
- writes and resets of vault-backed secrets (vault write; group 2-g8),
  `artifacts.host` (artifact host parsing), `workspace.rootPath` (host
  filesystem check) and of the 16 keys whose boot-schema check Rust does not
  reproduce (URL formats, unions, custom refinements, object arrays:
  `litellm.proxyUrl`, `ollama.url`, `n8n.url`, `agent.evidenceHooks`,
  `skills.registries`, `security.executionEnvironments`,
  `security.companionMaintenance`, `security.cliKubeconfigs`,
  `security.cliRuntimes`, `security.egressPolicy`, `security.trustedProxies`,
  `plugins.trustedPublishers`, `plugins.revokedKeys`, `plugins.registries`,
  `plugins.marketplace`, `federation.lanCidrs`); a batch containing one of
  them goes to Node whole;
- `PUT` bodies that are not `application/json` of the route's shape, have no
  or a >1 MiB `Content-Length`, and paths with percent escapes.

### Verification

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `CONFORMANCE_ONLY=health,auth,model-setup,notifications-tenancy,settings-native npm run record -- runs/diag-<target>` (node, rust) | 0, 0 | 72/72 settings tests pass on both; subset diff only `vault.access_count` (Node's unlocked read-modify-write; dropped in full runs after the concurrent swarm-flow, `racyPaths`) |
| conformance | `npm run baseline` | 0 | `git status`: `index.json` modified, `32-settings-native.json` new |
| conformance | `npm run compare` (Node, twice) | 0, 0 | "No differences from the baseline" |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0, 0 | "No differences from the baseline"; native 100×200, 1×400, 9×401, 1×403, 7×404, 1×422 (notifications alone: 38) |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | 166 + 14 passed; native groups `notifications, settings`; settings 21/21 |
| repo root | `npm run contract:check` / `npm run contract:test` | 0 / 0 | 21 passed (first run exited 1 on the stale `counts.json`, see above) |
| rust | `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` / `cargo test` / `cargo deny check` | 0 / 0 / 0 / 0 | 396 passed, 0 failed, 5 ignored; includes `settings_registry` probe replay and `pipeline_pg::settings_group_writes_like_node_and_hands_over_what_node_keeps` (row, cache key, NOTIFY payload text, audit row, JS JSON text, read-your-write, refusals, non-admin, setup flag, home default, 11 hand-overs, vault presence before/after a row) |

Coverage: HTTP 124/796 (was 112), WS client→server 4/26, server→client 6/24,
MCP 88/88. Container filters `label=octipus-rust-test=1` and
`label=octipus-conformance=1` empty afterwards.

### Proxy table

| Route | Owner |
|---|---|
| `/health`, `/metrics` | Rust, native |
| 3 `notifications` operations | Rust, native (unchanged) |
| `GET /api/settings`, `GET /api/settings/registry`, `GET /api/settings/category/{category}`, `GET /api/settings/{key}`, `GET /api/settings/setup-status`, `PUT /api/settings/{key}`, `PUT /api/settings/batch`, `POST /api/settings/{key}/reset`, `POST /api/settings/setup-complete` | Rust, native, except the hand-overs listed above |
| `GET /api/settings/egress`, `…/execution-environments` (GET, `PUT/DELETE /{id}`, `POST /{id}/test`), `…/companion-maintenance` (GET, PUT, `POST /test`), `…/cli-tools` (GET, `PUT/DELETE /{name}`), `PUT …/cli-tools-kubeconfig` | Node, proxied (until Phase 3 shell/sandbox) |
| everything else | Node, proxied |

### Deviations (open)

- A Rust write runs Node's hot-reload handlers once (its NOTIFY); a Node
  write runs them twice (the direct call and its own NOTIFY). The handlers
  are idempotent except that each run of a secret key's handler reads the
  vault (`access_count`, itself racy in Node).
- Node learns a Rust write over NOTIFY a few milliseconds after the answer;
  a client calling a Node-served dependant immediately afterwards can still
  see the old value (the mirror of the approved Node→Rust timing; the
  cross-group cases poll).
- A database error during a native write answers 500; Node's handler catches
  it and answers 200 `{error: <message>}`.
- `SettingsService.get` for a key outside the registry (only
  `_system.setupComplete`) reads the row directly; Node memoizes a miss for
  60 s and consults the shared cache first. They differ only for a row written
  behind the service's back.
- New keys are written with an upsert; Node selects, then inserts, so two
  concurrent first writes of one key can make Node answer a unique-violation
  error where Rust writes.
- In installs that hold any settings vault secret, `GET /api/settings` is
  answered by Node (vault reads are Node's until 2-g8).

`src/`, `mcp-server/`, `web/` unchanged. No push, no GitHub action.

## Item #32 settings native — independent QA handoff (2026-11-25)

Verified implementation `681c1621`; added two isolated PostgreSQL API regressions
for UTF-8 NOTIFY spill boundaries and rejected/delegated batch side effects.
Final Rust gates exit 0 (398 passed, 0 failed, 5 ignored); Node and Rust compares
each exit 0 twice with zero diff. Settings contract coverage 21/21; native groups
notifications + settings. Exact commands, initial test-only clippy failure and
its fix, benchmark, coverage limits and cleanup evidence:
[qa-settings-native.md](qa-settings-native.md).

Proxy delta in QA: none. Nine core settings operations remain native subject to
the existing handovers; twelve host-bound operations remain proxied. All six
implementation deviations listed above remain open and unchanged. No baseline
re-recording, production-code changes, pushes or GitHub actions. Reference
`src/`, `mcp-server/` and `web/` unchanged.

## Item #32 settings native — review fix handoff (2026-11-25)

Review finding: `PUT /api/settings/batch` aborted on a storage failure (`?` on
`SettingsService.set`) and skipped later valid entries, where Node catches each
entry and records `errors[key] = error.message`. Fix in
`rust/crates/octipus-api/src/routes/settings.rs`: the batch loop records any
`set` failure per entry and continues; a database error from the settings row
write becomes Drizzle's `DrizzleQueryError` text (`Failed query: <insert|update
statement>\nparams: …`, insert or update chosen like Node's select-first). The
unused `biome-ignore` in `contract/scripts/settings.ts` is removed.

Differential coverage: scenario step `PUT /settings/batch: storage failures`
(NUL bytes, refused by PostgreSQL, before and after a valid write) plus a read
back of the written key. Baseline re-recorded additively with `npm run
baseline` (only `32-settings-native.json` and `index.json` changed: two
exchanges and their audit rows). Old handler against the new baseline: Rust
compare exit 1; fixed handler: Rust compare exit 0 twice, Node compare exit 0
twice, zero diff; native 200 responses 102 (was 100). Rust gates exit 0 (398
passed, 0 failed, 5 ignored); conformance `npm test`, lint, typecheck, coverage
exit 0, settings 21/21.

New deviation: the update-path message carries Rust's clock for `updated_at`
(Node's own `new Date()`), not reachable by a deterministic scenario. Storage
failures of the old-value read, cache key or NOTIFY keep sqlx's message text
(Node: driver/Drizzle text); infrastructure-only. Proxy delta: none.

## Item #33 handoff: 2-g2 persona native — 2026-11-25

### Completed scope

Step 1 (commit `9a00cbfa`): the new conformance-owned scenario
`persona-native` (`conformance/src/persona-scenario.ts`, recording
`baseline/33-persona-native.json`) covers all 10 operations of the `persona`
tag, none of which the e2e suite called: anonymous refusals (the API guard
answers 401 before any route schema, including for an invalid body and for
`GET /persona/presets`), the route schemas (name 1–40 UTF-16 units with an
emoji at both edges, non-string members, array body, the closed appearance
object, fact 4–280, arm `presetId` min 1), every command the routes run
(`use`, `name`, `tone`, `narration`, `say`, `reset`, `arm`) with its refusal
text, fact removal by index under JavaScript `Number` (`abc`, `-1`,
`Infinity`, `1.5`, `99`, `0x0`, `-0`), the arm routes' 400 when the stored
binding differs from the request (role or preset in capitals, extra words,
`off`), roles outside the built-ins (`no-such-role`, `constructor`), and
per-user isolation through the seeded non-admin `conformance_bob` (no profile,
then his own; admin's reads unaffected). Baseline re-recorded additively
(`index.json` + the new file; 00–32 byte-identical); two Node compares exited 0.

Step 2, audit verdict (rust-port-consistency.md §4, NATIVE-SAFE): Node reads
the `profiles` row on every call (`resolvePersonaForUser`, consumers in the
agent service, gateway and rooms) and the preset registry is static files, so
a native write needs no side effect beyond the row; no cross-group case is
needed. One gap in the audit: `ROLE_CONFIGS`, which the arm command checks,
is a Node in-process registry that gains and loses operator and plugin roles
at runtime. Rust therefore answers the arm routes only for built-in roles
(never unregistered) and hands every other role to Node.

Step 3 (this commit): `rust/crates/octipus-api/src/routes/persona.rs`, route
table flip in `lib.rs` (10 routes), hand-over in `routes/mod.rs` generalised
from settings to persona. The preset registry (list order, each preset as the
Zod schema returns it), the built-in role names and the companion appearance
values are captured from Node as data: `contract/persona.json`, new capture
step `persona` (`contract/scripts/persona.ts`); `counts.json` gains its
counts. Writes reproduce `PersonaProfileRepository` (read-modify-write of the
`facts` jsonb, `learnedAt`/`updated_at` as `new Date()` milliseconds,
`ensureProfile` insert from the base preset); responses reproduce
`resolvePersonaForUser` and `renderPromptBlock` (JavaScript `replaceAll`
substitution patterns, ASCII `\bOctipus\b`). The `pipeline_pg` route-table
test now uses a built-in role for `{role}`.

Node keeps, decided before the pipeline (no counter moves, body intact): arm
routes (`PUT`/`DELETE /api/persona/arms/{role}`) whose lowercased role is not
a built-in, paths with percent escapes, and bodies of `PATCH /persona`,
`PUT /persona/appearance`, `POST /persona/facts`, `PUT /persona/arms/{role}`
that are not `application/json`, have no or a >1 MiB `Content-Length`, or do
not parse as JSON.

### Verification

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `CONFORMANCE_ONLY=health,auth,model-setup,notifications-tenancy,settings-native,persona-native npm run record -- runs/diag-<target>` (node, rust) | 0, 0 | all persona tests pass on both; subset diff only the known racy `vault.access_count` |
| conformance | `npm run baseline` | 0 | `git status`: `index.json` modified, `33-persona-native.json` new |
| conformance | `npm run compare` (Node, twice) | 0, 0 | "No differences from the baseline" |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0, 0 | "No differences from the baseline"; native 152×200, 12×400, 20×401, 1×403, 10×404, 16×422 |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | 166 + 14 passed; native groups `notifications, persona, settings`; persona 10/10 |
| repo root | `npm run contract:check` / `npm run contract:test` | 0 / 0 | 21 passed |
| rust | `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` / `cargo test` / `cargo deny check` | 0 / 0 / 0 / 0 | 403 passed, 0 failed, 5 ignored (first `cargo test` exited 101 on the route-table test's `{role}` = `role`, a non-built-in handed to Node; fixed in the test) |

Coverage: HTTP 134/796 (was 124), WS client→server 4/26, server→client 6/24,
MCP 88/88. Container filters `label=octipus-rust-test=1` and
`label=octipus-conformance=1` empty afterwards.

### Proxy table delta

| Route | Owner |
|---|---|
| `GET /api/persona`, `PATCH /api/persona`, `GET /api/persona/presets`, `PUT /api/persona/appearance`, `POST /api/persona/facts`, `DELETE /api/persona/facts/{idx}`, `POST /api/persona/reset`, `GET /api/persona/arms` | Rust, native (was Node), except the hand-overs above |
| `PUT /api/persona/arms/{role}`, `DELETE /api/persona/arms/{role}` | Rust, native for the 16 built-in roles; Node, proxied for any other role |

### Deviations (open)

- Presets and built-in roles are captured data: a preset YAML or built-in
  role added or edited without `npm run contract:capture -- persona` leaves
  Rust on the old set. Node lists presets in `readdir` order of `personas/`,
  which can differ per filesystem; Rust uses the captured order.
- A profile fact whose `key` or `value` is not a string (only non-persona code
  could write one) makes the native read answer 500; Node carries on.
- A database error while writing answers 500 like Node's unhandled error; a
  failed profile read during resolution falls back to the base persona like
  Node's `catch`.
- `learnedAt` and `updated_at` carry Rust's clock (Node's `new Date()`), same
  millisecond precision.

`src/`, `mcp-server/`, `web/` unchanged. No push, no GitHub action.

## Item 33 persona independent QA handoff — 2026-11-25

Verified implementation `24fbcc67` on `rust-port`; added two persona unit
tests and one isolated Postgres lifecycle test spanning all ten operations,
authentication, persistence, tenant isolation, UTF-16 boundaries, invalid
inputs, reset, and documented proxy handovers. A 32-read diagnostic benchmark
has no timing assertion. Exact commands, exits, and evidence are in
[qa-persona-native.md](qa-persona-native.md).

Final Rust gates exit 0: fmt, Clippy with all targets/features and warnings
denied, `cargo test -- --nocapture` (406 passed, 0 failed, 5 ignored), and deny.
Conformance test/lint/typecheck/coverage exit 0; persona coverage 10/10,
overall HTTP 134/796, WS 4/26 + 6/24, MCP 88/88. Both Node compares exit 0.
Rust compare attempts exit 1, 0, 0: first reproduced the already tracked
skills-snapshot shift in recordings 17/18 (item
`2b5f441e-e79e-4731-a419-71f1d7f7c420`), then two clean zero-diff compares.
Persona matched on every attempt. Baseline unchanged. Root reference suite
exits 0 (15121 passed, 236 skipped); root typecheck/lint/catalog and contract
check/test exit 0 (21 contract tests, two captures with 23 hashes unchanged).

Proxy table delta for QA: none. Persona's ten operations remain native with
the implementation handovers (custom roles, escaped paths, unsupported JSON
requests); all other ownership stays as recorded above. Captured-preset and
malformed-fact deviations remain open; no new persona deviation was found.
The native registry still lists notifications, persona, settings. Full-stack
web E2E and performance parity were not re-proven by this bounded QA stage.

Final Rust-test and conformance container label listings are empty.
`src/`, `mcp-server/`, `web/` unchanged. No push, GitHub action, or main
checkout change.

## Item #34 handoff: 2-g3 notes native — 2026-11-25

### Completed scope

Step 1 (commit `68909bf8`): the new conformance-owned scenario
`notes-native` (`conformance/src/notes-scenario.ts`, recording
`baseline/34-notes-native.json`) covers all 22 operations of the `notes`
tag, none of which the e2e suite called: anonymous refusals for every
operation (the API guard answers 401 before any route schema), every route
schema (save body incl. the sha patterns, list query, query body, daily
date pattern, proposal filters, pin and move bodies, to-do lines), the
personal flows (save, update, create-only and `ifSha256` conflicts, capture,
daily notes with archive, `fresh` and `restore`, move with its alias, pin,
archive, restore, hard delete, to-dos from task lines, suggestions), list
filters, search (`%`, `_`, blank), preview and limits (`0`, `-5`, `2.7`,
`9999`, `abc`, repeated), the property query (frontmatter containment, all
sorts, fractional limit), index, tags, the workspace rule (a seeded
user-level note is read in the default workspace, another personal
workspace's note only there), the space scope through the seeded `conf-team`
space (live saves with and without a base, merge, revisions and their
restore, proposals) and isolation through `conformance_bob` (own notes only,
404 on the admin's, `workspace_denied` in the space). Three values vary
Node against Node and are now masked by the normalizer (with harness
cases): to-do anchors (`^todo-<anchor>`, keys `anchor`/`noteAnchor`), the
archived daily note's `-archived-<base36 time>` slug, and a to-do's
clock-derived `sortOrder`/`sort_order`. No earlier recording holds any of
them; the baseline changed additively (`index.json` + the new file, 00–33
byte-identical). Two Node compares exited 0.

Step 2, audit verdict (rust-port-consistency.md §4): personal reads are
NATIVE-SAFE; personal writes need embeddings (2c-3, not ported: the Node
`NoteService` re-indexes in an in-process timer), space notes need the Yjs
`DocHub` (4e) and `doc.proposals` (3j). Two gaps found beyond the audit:
`GET /notes/{id}` writes (`healNoteLines` makes owed to-do ticks through the
note writer) and `GET /notes/{id}/suggestions` runs an embedding search when
an embedding model is configured, so both stay with Node.

Step 3 (this commit): `rust/crates/octipus-api/src/routes/notes.rs`, nine
routes in the native table, notes hand-over in `routes/mod.rs` (now one
`Group` switch for settings, persona and notes), and a scope delegation in
the pipeline: after workspace resolution, a notes request acting in a space
goes to Node before any rate-limit counter moves. Reads reproduce
`PersonalNoteRepo`/`NoteRepository` (owner + personal workspace rule, list
order incl. title-match and lesson ordering, `searchWords`, `parseInt`
limits with NaN reading every row, `bodyPreview`/`plainLine` with
JavaScript `\s`/`\w`/`.` classes and the lookahead/back-reference patterns
rewritten, `listIndex` `movedFrom`, `normalizeDay` incl. `Date.UTC` years
0–99). `regex` (already in the lockfile through octipus-core) is a new
direct dependency of octipus-api. New tests: 5 unit tests (preview cases
checked against Node), one Postgres lifecycle test
(`notes_group_reads_personal_scope_and_hands_spaces_to_node`).

Node keeps, decided before the pipeline (body intact): notes requests whose
path has percent escapes, whose query string has an escape that is not
`%XX` or does not decode to UTF-8, and `POST /notes/query` /
`PATCH /notes/{id}/pin` bodies that are not `application/json`, have no or a
>1 MiB `Content-Length`, or do not parse; after workspace resolution, every
notes request in a shared workspace.

### Verification

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `CONFORMANCE_ONLY=health,auth,model-setup,notifications-tenancy,notes-native npm run record -- runs/diag-notes-<target>` (node, rust) | 0, 0 | all notes tests pass; only diff the then-unmasked to-do anchors |
| conformance | `npm run baseline` (after the normalizer rules) | 0 | `git status`: `index.json` modified, `34-notes-native.json` new |
| conformance | `npm run compare` (Node, twice) | 0, 0 | "No differences from the baseline" |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0, 0 | "No differences from the baseline"; native 220×200, 15×400, 32×401, 1×403, 20×404, 28×422, 2×500 (persona item: 152/12/20/1/10/16/0) |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | 14 + 169 passed; native groups `notes, notifications, persona, settings`; notes 22/22 |
| rust | `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` / `cargo test` / `cargo deny check` | 0 / 0 / 0 / 0 | 412 passed, 0 failed, 5 ignored; deny: advisories, bans, licenses, sources ok |

Coverage: HTTP 156/796 (was 134), WS client→server 4/26, server→client
6/24, MCP 88/88. The first Node compare exited 1 (clock values above, fixed
by the normalizer rules and a `kind=note` preview filter that keeps an
earlier scenario's MCP capture time out of a preview); the first full
`cargo test` exited 101 on the new lifecycle test's own expectation (titles
stay as inserted), fixed in the test. Container filters
`label=octipus-rust-test=1` and `label=octipus-conformance=1` empty
afterwards.

### Proxy table delta

| Route | Owner |
|---|---|
| `GET /api/notes`, `POST /api/notes/query`, `GET /api/notes/index`, `GET /api/notes/tags`, `GET /api/notes/daily`, `PATCH /api/notes/{id}/pin` | Rust, native in the personal scope (was Node); Node in a shared workspace and for the hand-overs above |
| `GET /api/notes/proposals`, `GET /api/notes/{id}/revisions`, `GET /api/notes/{id}/revisions/{revisionId}` | Rust, native 404 in the personal scope (incl. query validation); Node in a shared workspace |
| `POST /api/notes`, `POST /api/notes/capture`, `POST /api/notes/daily`, `DELETE /api/notes/{id}`, `POST /api/notes/{id}/move`, `POST /api/notes/{id}/restore`, `POST /api/notes/{id}/todos`, `GET /api/notes/{id}`, `GET /api/notes/{id}/suggestions`, `POST /api/notes/{id}/merge`, `POST /api/notes/{id}/revisions/{revisionId}/restore`, `POST /api/notes/proposals/{proposalId}/accept`, `POST /api/notes/proposals/{proposalId}/reject` | Node, proxied (unchanged) |

### Deviations (open)

- Scope of 2-g3 narrowed (recorded): personal note writes, `GET /notes/{id}`
  and suggestions stay with Node until embeddings (2c-3) exist; space
  operations until 4e + 3j. Follow-up plan item added.
- Tag ties sort with Postgres `COLLATE "und-x-icu"` where Node uses
  `localeCompare` in its default locale (`de-DE` here); equal for the tags
  checked, needs a Postgres built with ICU (the pgvector images are).
- `bodyPreview` slices in UTF-16 units; a cut through a surrogate pair gives
  U+FFFD where JavaScript keeps a lone surrogate (lines over 560 units or a
  preview cut at an astral character).
- `PATCH …/pin` stamps `updated_at` with Postgres' clock truncated to
  milliseconds (Node: `new Date()` of the Node process).
- A fractional `limit` on `POST /notes/query` answers 500 like Node, without
  running the query.

`src/`, `mcp-server/`, `web/` unchanged. No push, no GitHub action.

## Item #34 notes native — independent QA handoff (2026-11-25)

Started on rust-port at 594695ba with a clean working tree. Only item #34
was tested and extended. Production behavior, contract, baseline, native
registry, Node reference, frontend and MCP source are unchanged.

### Added tests

- rust/crates/octipus-api/src/routes/notes.rs: five unit tests cover malformed
  percent/UTF-8 query escapes, escaped paths and JSON handover, JavaScript
  whitespace, literal SQL wildcard escaping, eight-word search cap, century
  and leap-day/date-shape boundaries, UTF-16 lengths and complete
  astral-character preview truncation, plus an observational benchmark.
- rust/crates/octipus-api/tests/pipeline_pg.rs: one isolated Postgres scenario
  covers 200/201 UTF-16-unit query limits (including 100/101 emoji), auth
  before validation, invalid query/pin bodies, missing-body delegation,
  denied-space pin refusal with every note column unchanged, all nine
  registered notes routes delegated in shared scope, archive visibility
  across list/index/tags/property query, and read-only daily lookups.

### Verification

Rust commands ran in rust/; npm commands in conformance/.

| Command | Exit | Evidence |
|---|---:|---|
| npm test (baseline and final) | 0, 0 | 169 outer tests passed, 0 failed; security subprocess 14 passed, 0 failed |
| cargo fmt --check (baseline and final) | 0, 0 | clean |
| cargo clippy --all-targets --all-features -- -D warnings (baseline and final) | 0, 0 | no diagnostics |
| cargo test (baseline and final) | 0, 0 | final aggregate: 418 passed, 0 failed, 5 ignored |
| cargo deny check (baseline and final) | 0, 0 | advisories ok, bans ok, licenses ok, sources ok |
| cargo test -p octipus-api notes -- --nocapture | 0 | 10 unit tests and 2 Postgres scenarios passed, 0 failed |
| npm run compare (Node, twice) | 0, 0 | all 35 recordings match; "No differences from the baseline" |
| CONFORMANCE_TARGET=rust npm run compare (twice) | 0, 0 | all 35 recordings match; "No differences from the baseline" |
| npm run lint | 0 | Checked 43 files. No fixes applied. |
| npm run typecheck | 0 | no diagnostics |
| npm run coverage (twice) | 0, 0 | notes 22/22; native groups notes, notifications, persona, settings |
| git diff --check | 0 | clean |

cargo fmt also exited 0. Targeted debug-build benchmark:
"notes preview: 1000 long Markdown bodies in 622.462129ms".
Timing is observational, without a flaky threshold; this does not establish
Node/Rust latency parity.

Contract coverage remains HTTP 156/796, WS client-to-server 4/26,
server-to-client 6/24, MCP 88/88. This is operation coverage, not Rust
line/branch coverage (not measured). Coverage and baselines are unchanged.

### Proxy table and deviations

Implementation handoff contains the proxy delta: nine personal-scope notes
routes registered native; shared-scope notes, personal writes, GET-by-id and
suggestions remain with Node. No additional route flipped during QA.
Personal writes, GET-by-id and suggestions wait for 2c-3 (follow-up
0987b669); shared scope waits for 4e + 3j.

No new failure found. Retain implementation's open deviations: ICU collation
required for tag ordering; U+FFFD instead of a lone surrogate when preview
slices through a UTF-16 pair (new test covers a complete pair, not this known
deviation); database-clock pin timestamps; fractional property-query limits
return 500 without executing the query. Zero diff proves recorded scenarios,
not all possible input payloads.

npm emitted the existing warning:
"npm warn Unknown env config "store-dir". This will stop working in the next major version of npm. See `npm help npmrc` for supported config options."
Documented failing reference assertions remain reproduced by both backends;
comparison success does not claim those assertions pass.

After all runs, both commands exited 0 with empty stdout:
docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"
docker ps -a --filter label=octipus-conformance=1 --format "{{.Names}}"
No test container remains. No arena container touched. Dedicated Docker
listing tools were not exposed, so registered shell performed these read-only
checks. No push or GitHub action.

## Item #34 notes native — review fixes (2026-11-25)

The review found two normalisation false negatives in
`conformance/src/normalize.ts`; both are fixed.

- **To-do anchors lost their relationships.** `^todo-<anchor>` in note bodies
  and `anchor` / `noteAnchor` values were all masked to one constant, so a
  to-do pointing at the wrong line compared equal. Anchors are now numbered
  per recording like uuids (`<anchor:N>`), body and key sharing one label,
  and `<anchor:N>` takes part in the DB snapshot's canonical id numbering.
- **Explicit sort orders were hidden.** `sortOrder` / `sort_order` were time
  keys, so any value compared equal. They now have their own rule
  (`clockOrderKeys`): only values of clock magnitude (|v| >= 1e12, the
  `-Date.now()` default from migration 0209 and midpoints between such rows)
  are masked; explicit orders such as `3` or `-1.5` diff.

Negative regression tests in `conformance/test/harness.test.ts`: swapped
to-do anchors diff, cross-table anchor identity in DB snapshots, explicit
sort orders diff while clock-derived ones stay masked.

The Node baseline was re-recorded (`npm run baseline`, exit 0) because the
stored anchor form changed. Only `34-notes-native.json` changed; a script
check confirmed every section (http, ws, tests, provider, DB table
multisets) is identical once `<uuid|id|anchor:N>` labels are stripped, i.e.
the change is label renumbering only. No other recording changed.

Verification (all exit 0): conformance `npm test` (172 pass), `npm run lint`,
`npm run typecheck`, `npm run coverage` (coverage.json unchanged; native
groups notes, notifications, persona, settings); `npm run compare` twice and
`CONFORMANCE_TARGET=rust npm run compare` twice, each "No differences from
the baseline"; rust/ `cargo fmt --check`, `cargo clippy --all-targets
--all-features -- -D warnings`, `cargo test` (418 passed, 0 failed, 5
ignored), `cargo deny check`. Proxy table and open deviations unchanged from
the implementation handoff. No conformance container remains; no push or
GitHub action.

## Item #34 notes native — explicit sort order fix (2026-11-25)

Re-review showed the `clockOrderKeys` rule still hid explicit orders: any
`sortOrder` / `sort_order` with |v| >= 1e12 was masked, so a note-linked task
created or patched with `sortOrder: 1e12` vs `2e12` (Node answers both with
HTTP 200 and stores them verbatim) compared equal in responses and DB
snapshots.

The only clock-derived order is the column default
`-(extract(epoch from now()) * 1000)` (migration 0209); Node never computes
one itself (`sortOrderValue` in src/api/routes/tasks.ts passes the client
value through). The rule now masks only a negative value within one day of
minus the normalising clock (`clockOrderWindowMs`); normalisation runs right
after capture, so defaults written during the recording fall inside the band.
Every other order — positive values, `-1e12`, `-2e12`, values days away from
`-now` — is behaviour and diffs. Ceiling: an explicit order inside the ±1 day
band around `-now` (e.g. a client midpoint between two default rows) is
indistinguishable from the default.

Negative regression tests added in `conformance/test/harness.test.ts`
(`1e12` vs `2e12`, `-1e12` vs `-2e12`, `now` vs `now+1`, values three and
four days from `-now`, `5e15` kept verbatim). The stored baseline was not
re-recorded: its four masked orders are defaults, still masked.

Verification (all exit 0): conformance `npm test` (172 pass, 0 fail),
`npm run lint`, `npm run typecheck`; `npm run compare` twice and
`CONFORMANCE_TARGET=rust npm run compare` twice, each "No differences from
the baseline" over 35 recordings. No Rust source changed since 6f1deecc.
Proxy table and open deviations unchanged. No conformance container remains;
no push or GitHub action.

## Item #34 notes native — normalization edge QA (2026-11-25)

Verified the review fixes at `6f486318` and added eight tests in
`conformance/test/notes-normalize.test.ts`. Both order spellings use a frozen
clock to check the inclusive one-day window and the first millisecond outside
each edge. Explicit orders include positive and negative 1e12/2e12, fractions,
zero and safe-integer extremes; null, boolean, array and object values remain
visible. Normalization-to-diff integration tests reject order drift in HTTP
response shapes and DB snapshots. Anchor tests preserve links across renamed
anchors and reversed DB rows, and reject swapped, duplicate and unknown targets.

Baseline `npm test`: exit 0, 172 passed. An authoring run of `npm test` returned
exit 1 (179 passed, 1 failed), `AssertionError [ERR_ASSERTION]` in the new body
anchor case: the test omitted the harness's `ids: new Map()` context. Corrected
the fixture; no implementation change was needed. The earlier parallel test
invocation rejected too; its rejection details were not retained in that batch.
Final commands and evidence:

| cwd | Command | Exit | Evidence |
|---|---|---|---|
| conformance/ | `npm test` | 0 | `tests 180`, `pass 180`, `fail 0`, no skipped tests |
| conformance/ | `npm run lint` | 0 | 44 files checked, no fixes |
| conformance/ | `npm run typecheck` | 0 | tsc completed |
| conformance/ | `npm run coverage` | 0 | notes 22/22; native-group gate passed |
| conformance/ | `npm run compare` (two fresh runs) | 0, 0 | 35 recordings each; `No differences from the baseline` |
| conformance/ | `CONFORMANCE_TARGET=rust npm run compare` (two fresh runs) | 0, 0 | 35 recordings each; `No differences from the baseline` |
| rust/ | `cargo fmt --check` | 0 | no output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | dev profile finished |
| rust/ | `cargo test` | 0 | Cargo suite completed, including pipeline_pg; aggregate count not captured |
| rust/ | `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |

Global contract coverage: HTTP 156/796, WS client-to-server 4/26,
server-to-client 6/24, MCP 88/88. Coverage report, baseline and native registry
are unchanged (`git diff` exit 0, empty). Existing normalization-plus-diff
benchmark in the final run: 1,000 nested records in 15.59 ms, observational with
no timing threshold. This is not a backend performance-parity measurement.
Nonblocking npm warning: `Unknown env config "store-dir"`.

Proxy table delta: none. Nine personal-scope notes operations remain native;
shared scope and the previously deferred personal operations remain with Node.
Existing ICU, UTF-16 preview, pin clock and fractional-limit deviations remain.
The documented sort-order ambiguity inside the negative-clock window remains;
large-order probes here exercise normalization and DB snapshots, not a new live
API mutation scenario. Rust line/branch coverage and Node/Rust performance parity
remain unmeasured. No new implementation failure was reproduced.

Cleanup checks through registered shell (no dedicated Docker listing tool was
exposed): `docker ps -a --filter label=octipus-conformance=1 --format
"{{.Names}}"` and `docker ps -a --filter name=octipus-rust --format
"{{.Names}}"`, both exit 0 with empty output. No push or GitHub action.

## Item #35 handoff: 2-g4 tasks + recurring-tasks native — 2026-11-26

### Completed scope

- Scenario `tasks-native` (conformance/src/tasks-scenario.ts, commit
  62341331) covers all 27 contract operations of the two groups (tasks 21/21,
  recurring-tasks 6/6): anonymous refusals, every route schema, the personal
  task flows, list pages and filters, one task and its comments under the
  workspace rule and the admin's by-id reach, lists, my work across a space,
  my day, quick-add parse, role agents (turned off only: turning one on starts
  the heartbeat), the space scope through the seeded conf-team space, the
  non-admin conformance_bob, and recurring tasks with each cron form
  (fixed, `*/N` minutes, `*/N` hours, hourly, interval fallback, minute
  overflow), a refused notify target, updates, pause/resume, executions with
  paging and deletes. Baseline changed additively (index.json,
  35-tasks-native.json; 00-34 byte-identical).
- Consistency-audit verdict honoured (rust-port-consistency.md §4): task
  reads and recurring-tasks CRUD only. Every task write stays with Node
  (`tasks.changed`, notification push and task wakeups go through Node's
  in-process gateway; MOVE-WITH-3j/3k). Rust writes no task row, so the §2.1
  obligations (notification rows, `markRoleHeartbeatDue`, NOTIFY
  `octipus_task_wakeups`) do not arise yet; Node's own writes still NOTIFY
  its listeners unchanged.
- Native in octipus-api: `routes/tasks.rs` (GET /api/tasks, /api/tasks/lists,
  /api/tasks/{id}, /api/tasks/{id}/comments, /api/me/work) and
  `routes/recurring_tasks.rs` (all six recurring-task operations, with a port
  of `getNextCronDate` checked against Node's output for 19 expressions).
  The hook cache in Node's HookManager is not refreshed by a Rust write; it
  only serves event fan-out (`trigger()`), and schedule hooks are fired by the
  cron loop from fresh rows with `claimedRow`, so a stale cache entry cannot
  run or skip a recurring task.
- Tests: unit tests in both route modules; Postgres scenario
  `tasks_reads_and_recurring_tasks_native_writes_stay_with_node` in
  tests/pipeline_pg.rs (native ownership, withState/lease/linkedNotes shape,
  ICU list order, isolation, hand-over boundaries, server-owned trigger keys
  kept on PATCH, negative limit/offset behaviour).

### Verification

| Command (cwd) | Exit | Evidence |
|---|---:|---|
| `npm run baseline` (conformance) | 0 | only index.json and 35-tasks-native.json changed; failing list = the documented Node assertions |
| `npm run compare` (conformance, twice) | 0, 0 | "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0, 0 | "No differences from the baseline"; native 200 = 320 |
| `npm run coverage` (with the new registry) | 0 | tasks 21/21, recurring-tasks 6/6; native groups notes, notifications, persona, recurring-tasks, settings, tasks |
| `npm test` / `npm run lint` / `npm run typecheck` (conformance) | 0 / 0 / 0 | 180 + 14 passed, 0 failed |
| `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` (rust) | 0 / 0 | clean |
| `cargo test` (rust) | 0 | 426 passed, 0 failed |
| `cargo deny check` (rust) | 0 | advisories ok, bans ok, licenses ok, sources ok |

Contract coverage: HTTP 178/796 (was 156), WS client-to-server 4/26,
server-to-client 6/24, MCP 88/88. No test container left
(`docker ps -a --filter label=octipus-rust-test=1` and
`label=octipus-conformance=1` empty); no arena container touched; no push,
no GitHub action.

### Proxy table delta

| Route | Before | After |
|---|---|---|
| GET /api/tasks (personal scope; not `view`, `due=today`, non-empty `tz`, repeated keys) | proxied | native |
| GET /api/tasks/lists, /api/tasks/{id}, /api/tasks/{id}/comments (personal scope) | proxied | native |
| GET /api/me/work | proxied | native |
| GET, POST, GET {id}, PATCH {id}, DELETE {id}, GET {id}/executions of /api/recurring-tasks | proxied | native |
| Every task write; GET /api/tasks/my-day, /role-agents; POST /api/tasks/parse; task requests in a space | proxied | proxied (unchanged) |

### Deviations (open)

- Kept with Node besides the writes: `/tasks/my-day` and `?view=next`
  (ranking, src/core/tasks/my-day.ts and next.ts), `?due=today`, any
  non-empty `?tz=` (it remembers the device zone, a settings write),
  `/tasks/parse` (quick-add parser) and `/tasks/role-agents` (role registry,
  item 3a). Follow-up plan item added.
- POST /recurring-tasks stays with Node when `actionConfig` is absent or null
  or names `toolId`, `notifyChannels`, `channelType` or `channelId`
  (`notifyTargetsError` reads module switches and linked chats), or when the
  cron's next run is an invalid date in Node (500 there); PATCH with a cron
  change stays with Node when the hook has `scheduledAt` or the next run is
  invalid.
- List and group names are ordered by Postgres ICU root collation
  (`und-x-icu`) for `localeCompare`; strings equal under ICU but different in
  bytes are ordered by bytes in Rust and kept in insertion order by Node.
  Needs an ICU-enabled Postgres (same as the notes tag order).
- `getNextCronDate` uses the local offset at "now" for the whole computation;
  across a DST change Node re-reads the offset per setter (an hour apart at
  most; equal under TZ=UTC as in conformance).
- Linked notes with equal millisecond link times are ordered physically;
  Node keeps its unordered read's order.
- A recurring task's trigger config that is not a JSON object is read as `{}`
  on PATCH (Node spreads a string's characters); only other code could store
  one.
- Recorded Node bug, not fixed (src/ frozen): GET /api/tasks?due=today always
  answers 500 — tasks.ts passes a `Date` into a raw `sql` fragment
  (scoped.ts `listFilters` `dueBefore`) and postgres-js sends
  `Date.toString()`. The baseline records the 500; the request stays with
  Node. Upstream patch tracked as a plan item (decision needed before any
  outward action).

## Item #34 notes native — saved-recording QA (2026-11-26)

At `b891404d`, retained the existing eight deterministic boundary/anchor tests
from `ce328ee8` and added three tests in
`conformance/test/notes-recording.test.ts`. These exercise normalization,
JSON serialization and the real directory comparator together: both order
spellings detect positive and negative 1e12-to-2e12 changes in HTTP and DB;
default negative-clock orders compare equal; renamed anchors preserve shared
HTTP/DB identity while a dangling DB target produces a difference. Each test
uses isolated temporary directories with cleanup and a frozen clock where needed.

| cwd | Command | Exit | Evidence |
|---|---|---|---|
| conformance/ | `npm test` (baseline) | 0 | 180 passed, 0 failed |
| conformance/ | `npm test` (with new tests) | 0 | 183 passed, 0 failed, 0 skipped |
| conformance/ | `npm run lint` | 0 | 46 files checked; no fixes |
| conformance/ | `npm run typecheck` | 0 | tsc completed |
| conformance/ | `npm run coverage` | 0 | notes 22/22; native-group gate passed |
| rust/ | `cargo fmt --check` | 0 | empty output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | dev profile finished |
| rust/ | `cargo test` | 0 | Cargo suites completed, including pipeline_pg; aggregate count not retained |
| rust/ | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| conformance/ | `npm run compare -- runs/node` | 1 | 18 recording(s) differ from the baseline |

The Node recordings were freshly generated by a background `npm run compare`;
that background invocation did not expose its exit status, so only the explicit
saved-run comparison above supplies a verified compare exit code. Its 36
recordings first differ at `18-chat.json`: trajectory paths contain
`2026-11-25.jsonl` in the baseline and `2026-11-26.jsonl` in the run, and
`sessions.rows[0].native_conversation.acknowledged.id` differs. Later recordings
also contain UUID-label differences. `35-tasks-native.json` includes
`due in 6 days` versus `due in 5 days`. Raw local evidence is in ignored
`conformance/runs/qa-item34-node-1.log` and its `.exit` file.

Acceptance is not established: two clean Node comparisons and two clean Rust
comparisons are missing. The sequential compare job stopped at the first
verified failure; second Node and both Rust comparisons were not run. Existing
calendar follow-up `9469b78f-4bcf-498f-a619-1c3fd89c084f` covers trajectory paths;
new item `5bcdf1de-3853-47fe-9654-fe5a5d820ea3` covers task countdown fixtures.
Repair those in their own scope, investigate remaining label differences, then
rerun all four comparisons. Do not accept this item from unit results alone.

Global contract coverage: HTTP 178/796, WS 4/26 client-to-server and 6/24
server-to-client, MCP 88/88. Existing normalization/diff benchmark measured
1,000 nested records in 38.11 ms (observational, no timing assertion).
Rust line/branch coverage and backend performance parity remain unmeasured.
Nonblocking npm warning: `Unknown env config "store-dir"`.

Proxy-table delta: none; nine personal notes routes remain native and shared
scope remains proxied. Prior deferred personal operations and documented ICU,
UTF-16, pin-clock, fractional-limit and negative-clock-window limitations remain.
No baseline, registry or implementation change. Container listings filtered by
`label=octipus-conformance=1` and `name=octipus-rust` both returned empty, exit 0.
No push or GitHub action performed.

## Item #34 notes native — address-review triage of the saved Node run (2026-11-26)

The review of `273f24bb` found no code defect in item #34; it kept acceptance
blocked on the 18 differing recordings in `conformance/runs/node` (baseline
recorded 2026-11-25, run on 2026-11-26). A full structural diff of the saved
run against the baseline attributes every difference to the calendar date:

- 18-chat, 25-gateway-ws, 26-mcp-tools: `trajectory_runs.jsonl_path` holds
  `2026-11-25.jsonl` vs `2026-11-26.jsonl`, and
  `sessions.rows[0].native_conversation.acknowledged.id` shifts from
  `<uuid:206>` to `<uuid:207>`.
- 19–35: only the cumulative `.sha` of sessions, trajectory_runs, messages,
  cost_log, swarm_nodes, verification_evidence, agent_events and agents, plus
  uuid labels in `audit_log` (`session_id`, `id`, `details.path`). With those
  label fields removed the 570 audit_log rows are identical except for uuid
  labels inside `details.path`.
- 35-tasks-native additionally shows `due in 6 days` vs `due in 5 days`.
- 34-notes-native: every `$.http` entry and every notes table is identical.

So the notes routes introduce no difference. The failures belong to the
existing items 9469b78f (date in trajectory paths and the label cascade it
causes) and 5bcdf1de (task countdown fixtures); both are recorded as
prerequisites of item #34's acceptance. Item #34 stays unaccepted until two
fresh Node and two fresh Rust comparisons exit 0 after those items land. No
baseline, normalizer, registry or Rust change in this step; no push or GitHub
action.

## Items 9469b78f + 5bcdf1de — date-stable recordings; item #34 accepted (2026-11-26)

A baseline recorded on one UTC day now reproduces on another. Four date-bound
values were found; each is fixed at its source in `conformance/`:

- `trajectory_runs.jsonl_path` (`<work>/workspace/trajectories/<UTC date>.jsonl`):
  new pattern `trajectory-date` masks the date in the file name. Because it is
  masked inside DB rows before `normalizeTables` computes colours, the uuid
  label order no longer depends on the date (the cascade into sessions,
  audit_log, messages, agents, cost_log, … labels and table digests).
- Fake provider log: `lastUser` was cut at 160 raw characters before the prompt
  clock line was masked, so the weekday/month name length moved the cut. The
  clock patterns (`long-date`, `http-date`) are now applied before the cut
  (`maskClocks`).
- `agents.metadata.promptComposition`: the worker `Brief` section's size
  includes the clock line. New rule `clockSections` masks chars/tokens of
  `Brief` sections and the totals they add to (`tokens`, `turnTokens`); other
  sections and `prefixTokens` still diff.
- Task countdown (5bcdf1de): fixture due dates are now relative to the run's
  UTC day (`dueIn(6|7|10, hour)`, the same offsets the 2026-11-25 baseline had),
  and the tasks scenario waits past UTC midnight when it would start within
  five minutes of it (`midnightWait`).

Tests: `conformance/test/date-stability.test.ts` (countdown and bucket on five
simulated UTC clocks including both sides of midnight and month/year ends;
a changed due date and a one-day backend clock move still diff; midnight
guard; trajectory-date positive/negative and date-independent DB labels;
clock cut and Brief masking positive/negative) plus a `trajectory-date` case in
`test/harness.test.ts`.

Baseline re-recorded (2026-11-26) because the normalised form changed: the
diff is only `jsonl_path` → `<date>`, uuid label renumbering (every changed
line has a symmetric counterpart), the longer provider `lastUser` cut and the
masked `Brief` counts. `index.json` and `coverage.json` unchanged.

Faked-clock proof (README "Recording on another date"): harness and Node
backend under `scripts/shift-clock.mjs`, Postgres from `scripts/faketime-pg`
(libfaketime), all shifted −2 h so the run happened on 2026-11-25 (trajectory
file `2026-11-25.jsonl`) against the baseline recorded on 2026-11-26:
`npm run record -- runs/node-shifted` exit 0, `npm run compare -- runs/node-shifted`
exit 0, "No differences from the baseline". A first attempt with only the JS
clock shifted showed Postgres/JS skew artifacts (notes order by `updated_at`,
swarm timeline assertion) and is why the DB is shifted too.

Item #34 acceptance, fresh runs on the real clock: `npm run compare` exit 0
twice and `CONFORMANCE_TARGET=rust npm run compare` exit 0 twice, each "No
differences from the baseline" over 36 recordings. Coverage: notes 22/22,
tasks 21/21, MCP 88/88, HTTP 178/796; `npm run coverage` exit 0. Conformance
`npm test` 193/193 and 14/14, lint and typecheck exit 0. Rust: `cargo fmt
--check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo
test` (426 passed) and `cargo deny check` exit 0. No Rust, registry or proxy
change: the item #34 proxy table and deviations stand as recorded above.
Conformance containers: none left (`label=octipus-conformance=1` empty). No
push or GitHub action.

## Item #34 — independent QA after date-stability prerequisites (2026-11-26)

Verified implementation `20fd2bbd` on `rust-port`. Added eight deterministic
regressions in `conformance/test/date-stability-qa.test.ts`: exact midnight
guard cutoff, leap-day and UTC/DST calendar arithmetic, invalid prompt counts,
input immutability, prefix-token and label changes, and four isolated HTTP
integration checks (OpenAI, Anthropic, Ollama chat/generate). Each HTTP check
proves the actual provider log masks clocks before its 160-character cut while
preserving changed task text. HTTP timings are observational, with no flaky
latency thresholds (three requests: 60.19, 7.90, 5.57 and 7.75 ms respectively
in the saved final unit run).

Verification (all exit 0):
- `conformance/: npm test`: 201 passed, 0 failed; nested security suite 14
  passed, 0 failed (baseline before additions: 193 plus 14).
- `conformance/: npm run lint`, `npm run typecheck`, `npm run coverage`.
  Contract coverage: notes 22/22, HTTP 178/796, MCP 88/88,
  WS client-to-server 4/26 and server-to-client 6/24. Native-group gate passed.
  This is contract-operation coverage, not source line/branch coverage.
- `conformance/: npm run compare` twice and
  `CONFORMANCE_TARGET=rust npm run compare` twice: each matched all 36
  recordings, "No differences from the baseline". These are fresh recordings.
  Documented reference-suite assertion failures remain part of the unchanged
  baseline; zero diff does not assert those reference assertions pass.
- `rust/: cargo fmt --check`;
  `cargo clippy --all-targets --all-features -- -D warnings`;
  `cargo test` (426 passed, 0 failed, 5 ignored);
  `cargo deny check` ("advisories ok, bans ok, licenses ok, sources ok").
- Repository root: `npm run catalog:check` ("Catalog is current.") and
  `git diff --check`.

Proxy table delta: none. Nine personal notes routes remain native (list,
query, index, tags, daily, pin, proposals and revision reads with personal
404 semantics). Every space-scope notes request remains proxied. Personal
writes, GET-by-id healing and suggestions remain deferred as previously
recorded. ICU tag ordering, UTF-16 semantics and normalization ceilings remain
unchanged. No new item-#34 defect found. The known midnight guard ceiling
remains: a task scenario taking longer than five minutes could cross midnight.
The optional faked-clock integration proof was not rerun in this QA stage.

Baseline, coverage file, native registry and Node reference unchanged.
No push, GitHub action or access to the user's main Octipus checkout.

Cleanup verified with `docker ps -a` filters
`label=octipus-conformance=1`, `label=octipus-rust-test=1` and
`name=octipus-rust-db-test-`: each exit 0 with empty stdout.
No arena container touched. Raw evidence is in ignored
`conformance/runs/qa34-*.log` and matching `.exit` files.
Coordinator can reconcile prerequisite items 9469b78f and 5bcdf1de and item #34
from this evidence; QA did not change pipeline statuses.

## Item #36 handoff: 2-g5 skills native — 2026-11-26

### Completed scope

- Scenario `skills-native` (conformance/src/skills-scenario.ts, commit
  3ff01914) covers all 26 contract operations of the `skills` group
  (skills.ts, skill-proposals.ts, skill-topic-assignments.ts): anonymous
  refusals, every route schema, the admin-only routes refused for the
  non-admin conformance_bob, list, one skill and usage (session lookups,
  pins, a deleted pin), plain and one-skill exports in JSON and markdown with
  id lists and org/personal/system visibility, the exchange bundle export,
  registry listings (none configured), preview and install from a SKILL.md,
  skill CRUD with owner rules and personal removals, topic assignments
  (filters, create, duplicate, toggle, bulk toggle including a mounted id,
  delete, non-uuid ids) and the proposal routes on missing ids. Baseline
  changed additively (index.json, 36-skills-native.json; 00-35
  byte-identical).
- Consistency-audit verdict honoured (rust-port-consistency.md §4):
  `POST /skills/reload-mounted` stays with Node (MOVE-WITH-3a). Beyond the
  audit, every operation that reads the skill registry's filesystem
  snapshot (src/skills/registry.ts `external` map, `canonicalId`,
  `sourceIds`) stays with Node too, because Rust has no snapshot until 3a:
  GET /skills, GET /skills/{id}, GET/PATCH /skills/usage, DELETE
  /skills/{id}, GET/POST /skills/topics, and a bulk toggle of an
  `external:` id. Without mounts the answers would match; with mounts they
  would not.
- Native in octipus-api (`routes/skills.rs`): GET /api/skills/export and GET
  /api/skills/{id}/export (JSON; `toPortableSkill`, `findByIds` /
  `findVisibleByIds` ordered by id, the anonymous and system branches) and
  the three topic-assignment writes (PATCH /skills/topics/{id}, PATCH
  /skills/topics/bulk/{skillId}, DELETE /skills/topics/{id}) behind the
  admin guard, with Drizzle's returned row shape and millisecond
  `updated_at`. No Node cache holds topic assignments (they are read fresh
  per turn), so a Rust write is visible to Node immediately.
- Tests: unit tests in routes/skills.rs (hand-over rules, portable shape,
  topic body schemas); Postgres scenario
  `skills_exports_and_topic_writes_native_registry_reads_stay_with_node` in
  tests/pipeline_pg.rs (visibility, ordering, admin guard, row shape,
  bulk effect in the table, every hand-over boundary proxied).

### Verification

| Command (cwd) | Exit | Evidence |
|---|---:|---|
| `npm run baseline` (conformance) | 0 | only index.json and 36-skills-native.json changed; failing list = the documented Node assertions (skills-native not in it) |
| `npm run compare` (conformance, twice) | 0, 0 | "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` (twice, final code) | 0, 0 | "No differences from the baseline" |
| `npm run coverage` (with the new registry) | 0 | skills 26/26; native groups notes, notifications, persona, recurring-tasks, settings, skills, tasks |
| `npm test` / `npm run lint` / `npm run typecheck` (conformance) | 0 / 0 / 0 | 201 + 14 passed, 0 failed |
| `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` (rust) | 0 / 0 | clean |
| `cargo test` (rust) | 0 | 430 passed, 0 failed |
| `cargo deny check` (rust) | 0 | advisories ok, bans ok, licenses ok, sources ok |

Contract coverage: HTTP 199/796 (was 178), WS client-to-server 4/26,
server-to-client 6/24, MCP 88/88. A first Rust compare found
`GET /skills/exchange/export` captured by the native `/skills/{id}/export`
route (id `exchange`); fixed by handing that literal path to Node, as Node
matches it first. No test container left
(`docker ps -a --filter label=octipus-conformance=1` and
`label=octipus-rust-test=1` empty); no arena container touched; no push,
no GitHub action.

### Proxy table delta

| Route | Before | After |
|---|---|---|
| GET /api/skills/export (not `format=markdown`, no repeated keys) | proxied | native |
| GET /api/skills/{id}/export (not `format=markdown`; not `exchange`) | proxied | native |
| PATCH /api/skills/topics/{id}, DELETE /api/skills/topics/{id} | proxied | native |
| PATCH /api/skills/topics/bulk/{skillId} (not an `external:` id) | proxied | native |
| GET /api/skills, GET/PATCH/DELETE /api/skills/{id}, POST /api/skills, GET/PATCH /api/skills/usage, GET/POST /api/skills/topics, POST /api/skills/reload-mounted, every /api/skills/exchange/* and /api/skills/proposals/* route, markdown exports | proxied | proxied (unchanged) |

### Deviations (open)

- Registry-dependent reads and writes stay with Node until 3a brings the
  Rust skill snapshot (see above); follow-up plan item added.
- POST /skills and PATCH /skills/{id} stay with Node: `isInPersonWrite`
  needs the principal kind, `actorUserId` and the login session's user
  agent, which the Rust `Principal` does not carry. Follow-up plan item
  added.
- Markdown exports (`skillsToMarkdown`, `skillToMarkdown` with the
  `Content-Disposition` filename) stay with Node; the exchange routes
  (bundle hashing, imports, registry downloads) and the proposal routes
  (learning service, model calls) stay with Node.
- A portable skill keeps an array member only when it is a non-empty JSON
  array; Node would also keep a non-empty string there. Only other code
  could store one.
- Unordered export reads (no ids; anonymous with ids) follow physical row
  order in both backends, as before.
- Recorded Node behaviours, not changed: a skill the admin hid still
  exports by id; the admin cannot delete a non-admin's skill (the registry
  lookup applies the admin's own visibility); the migrated `skills.category`
  default is `engineering` although src/db/schema/skills.ts says `general`.

## Item #36 QA handoff — 2026-11-26

Independent QA of `4a9d58c7` on `rust-port`, limited to the skills item.
Added three unit tests in `rust/crates/octipus-api/src/routes/skills.rs`:
decoded duplicate query keys and encoded markdown handoff; ECMAScript
whitespace versus preserved content; null and non-boolean topic toggles.
Added one isolated Postgres integration test in
`rust/crates/octipus-api/tests/pipeline_pg.rs`: duplicate/Unicode-trimmed
export ids, membership revocation on the same router/session, admin access,
validation/auth refusals leaving every assignment unchanged, bulk false
updates excluding unrelated skills, and empty bulk results.

The integration test also reports a fixed workload of 32 authenticated,
DB-backed export requests. The focused run measured 552.384205 ms total.
There is no wall-clock assertion and no Node-versus-Rust latency conclusion.

### QA verification

Commands run in `conformance/` or `rust/` as indicated. No baseline re-recording.

| Command (cwd) | Exit | Evidence |
|---|---:|---|
| `npm test` (conformance, baseline and final) | 0, 0 | 201 harness tests + 14 security tests passed; zero failures |
| `npm run lint` (conformance) | 0 | 49 files checked; no fixes |
| `npm run typecheck` (conformance) | 0 | no diagnostics |
| `npm run coverage` (conformance, twice) | 0, 0 | skills 26/26; native-group ratchet passes |
| `npm run compare` (conformance, two fresh recordings with collected exit codes) | 0, 0 | `No differences from the baseline` for all 37 recording files |
| `CONFORMANCE_TARGET=rust npm run compare` (conformance, two fresh recordings) | 0, 0 | `No differences from the baseline` for all 37 recording files |
| `cargo test -p octipus-api skills -- --nocapture` (rust) | 0 | 6 unit + 2 Postgres tests passed; benchmark above |
| `cargo fmt --check` (rust, final source) | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust, final source) | 0 | clean |
| `cargo test` (rust, baseline and final) | 0, 0 | final: 434 passed, 0 failed, 5 ignored |
| `cargo deny check` (rust) | 0 | `advisories ok, bans ok, licenses ok, sources ok` |

The first two clippy attempts on the new tests exited 101: first
`this function has too many lines (119/100)`, then `needless_borrow`
after extracting the helper. Both were corrected before the final gates.
The five ignored Rust tests are existing manual/informational benchmarks.
Npm reported `Unknown env config "store-dir"`; it did not fail any command.

Coverage is contract-operation coverage, not instrumented line coverage:
HTTP 199/796, WS client-to-server 4/26, server-to-client 6/24, MCP 88/88.
The registry still lists notes, notifications, persona, recurring-tasks,
settings, skills and tasks as native groups. No line-coverage run was made.

Comparison success means parity with the recorded Node behaviour. The
baseline and current Node/Rust runs retain 17 failing assertions across nine
scenarios (health, tools, experts, legacy skills, messaging, channels,
gateway, expert-routing-flow, expert-registry-parity). In particular, the
legacy skills assertion reports `Expected error for system skill deletion`.
The dedicated `skills-native` scenario passes all 128 assertions, with no
unmatched provider requests. No new skills failure was found.

### QA proxy table and deviations

No proxy-table delta from implementation: only the two JSON export routes
and PATCH/DELETE topic assignment plus PATCH database-skill bulk assignment
routes are native. Registry-dependent routes/reload-mounted, skill
POST/PATCH, markdown, exchange and proposals stay proxied, including the
literal `/skills/exchange/export` and mounted `external:` bulk handoff.
All implementation deviations above remain recorded; follow-ups
`8d0068fe` and `aafe34f8` remain necessary. This QA adds no new deviation.

Only Rust tests and this handoff changed. `src/`, `mcp-server/`, `web/`,
the native registry and conformance baseline are unchanged. No push or
GitHub action was performed; the user's main Octipus checkout was untouched.
Final `docker ps -a --filter label=octipus-conformance=1 --format "{{.Names}}"`
and `docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"`
each exited 0 with empty output: no test containers remain. No arena
container was touched. `git diff --check` exited 0.

## Item #37 handoff: 2-g6 knowledge (read) native — 2026-11-26

### Completed scope

- Scenario `knowledge-native` (conformance/src/knowledge-scenario.ts) covers
  all 9 contract operations of the `knowledge` group
  (src/api/routes/knowledge.ts), reads and the writes that stay with Node:
  anonymous refusals; readiness, stats, search and index while no embedding
  model is configured (200 `configured: false`, 409
  `capability_not_configured`); the `scope` literal and the search body
  schema (422); list paging, zero and zero-padded limits, the purpose filter,
  non-digit and repeated `limit` (Node's answers recorded); the personal
  scope narrowed to the request's workspace (user-level rows, another
  personal workspace by header, never a space's rows), product docs visible
  to everyone, the install scope for the admin (audited) and refused for
  `conformance_bob`; one entry by id (upper-case id, archived note chunk,
  not-a-uuid, escaped id); the cleanup history per scope; space requests;
  delete, cleanup dry run and real run. Baseline changed additively
  (index.json, 37-knowledge-native.json; 00-36 byte-identical). The install
  history counts six runs: the five seeded ones and the scheduled run Node
  records at boot.
- Consistency-audit verdict honoured (rust-port-consistency.md, knowledge
  read 2-g6): reads native; `DELETE /{id}`, `/cleanup` and `/index` stay
  with Node (MOVE-WITH-4c).
- Native in octipus-api (`routes/knowledge.rs`): `GET /api/knowledge`
  (`listAll`, archived-note chunks left out of the entries but counted in
  `total` as in Node), `GET /api/knowledge/{id}` (`readById`),
  `GET /api/knowledge/cleanup-history` (`getCleanupHistory`), each in the
  personal scope (`scopePredicate(…, 'read')`) or the admin's install scope
  with Node's `knowledge_install_access` audit row; and readiness, stats and
  search while the embedding capability is off. The capability is computed
  per request from `model_config` like Node's resolver (enabled install row
  with `topic_roles->>'embedding' = 'primary'` or `embedding` in `topics`).
- Hand-overs to Node: any request acting in a space (space scope and guest
  folders); readiness, stats and search once an embedding model is bound
  (KB self-check, vector search; 2c), or when the capability query fails;
  escaped paths, bad query escapes, repeated query keys, a `limit`/`offset`
  that is not 1–15 plain digits (Node's `parseInt` passes `NaN`, negatives
  and partial numbers to Drizzle); search bodies that are not JSON.
- Conformance harness: `uncoveredHttp` decodes a recorded path with a
  malformed escape as the raw path instead of throwing `URI malformed`
  (harness test added); test/qa.test.ts lists `knowledge-native` as
  conformance-owned.
- Tests: unit tests in routes/knowledge.rs (hand-over shapes, space
  hand-over, `metadata || {}`, scope literal).

### Verification

| Command (cwd) | Exit | Evidence |
|---|---:|---|
| `npm run baseline` (conformance) | 0 | only index.json and 37-knowledge-native.json changed; failing list = the documented Node assertions (knowledge-native not in it) |
| `npm run compare` (conformance, twice) | 0, 0 | "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0, 0 | "No differences from the baseline"; native 409 count 8 = 3 stats + 5 search answered by Rust |
| `npm run coverage` | 0 | knowledge 9/9; native groups knowledge, notes, notifications, persona, recurring-tasks, settings, skills, tasks |
| `npm test` / `npm run lint` / `npm run typecheck` (conformance) | 0 / 0 / 0 | 202 + 14 passed, 0 failed |
| `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` (rust) | 0 / 0 | clean |
| `cargo test` (rust) | 0 | 438 passed, 0 failed, 5 ignored |
| `cargo deny check` (rust) | 0 | advisories ok, bans ok, licenses ok, sources ok |

Contract coverage: HTTP 207/796 (was 199), WS client-to-server 4/26,
server-to-client 6/24, MCP 88/88. The first coverage run exited 1 with
`URI malformed` on the scenario's deliberately malformed `%3` path; fixed in
the harness as above. No test container left
(`docker ps -a --filter label=octipus-conformance=1` and
`label=octipus-rust-test=1` empty); no arena container touched; no push,
no GitHub action.

### Proxy table delta

| Route | Before | After |
|---|---|---|
| GET /api/knowledge, GET /api/knowledge/{id}, GET /api/knowledge/cleanup-history (personal or install scope; not in a space; plain-digit limit/offset) | proxied | native |
| GET /api/knowledge/readiness, GET /api/knowledge/stats, POST /api/knowledge/search (embedding capability off) | proxied | native |
| the same three with an embedding model bound; every /api/knowledge request in a space; DELETE /api/knowledge/{id}; POST /api/knowledge/cleanup; POST /api/knowledge/index | proxied | proxied (unchanged) |

### Deviations (open)

- Capability timing: Node reads an in-process snapshot refreshed on model
  writes, by pub/sub and every minute; Rust reads `model_config` per
  request. Right after an embedding model is bound or removed by another
  process, Rust and Node can disagree for up to Node's refresh interval
  (Rust hands over in the "on" direction, so the window only matters for a
  removal: Rust answers 409 where a stale Node snapshot would still run).
  The resolver also ignores Node's `model:topic:` KV cache.
- Stats with the capability on stay with Node, although they are DB-only:
  no conformance scenario can reach them while the harness configures no
  embedding model. Covered by the 2c follow-up with readiness and search.
- A principal whose user id is not a UUID (Node's `requireUserId` throws)
  gets Rust's generic 500 body; only internal principals have such ids.
- Unordered ties (same `created_at`) follow physical row order in both
  backends, as before.

## Item 37 independent QA handoff — 2026-11-26

Verified implementation `8a72bcf0` on `rust-port`. Added two unit tests in
`rust/crates/octipus-api/src/routes/knowledge.rs` and two isolated PostgreSQL
integration tests in `rust/crates/octipus-api/tests/pipeline_pg.rs`: pagination
and metadata boundaries, personal/workspace/install visibility, mandatory
install audits (including failure to persist), cleanup-history isolation,
schema/auth refusals, proxy ownership, embedding capability transitions and
unknown capability state. The list benchmark is informational, without a
timing threshold. No production code or Node reference change.

All required gates passed: two fresh `npm run compare` and two fresh
`CONFORMANCE_TARGET=rust npm run compare`, exit 0 each, all 38 recordings
matching with `No differences from the baseline`; `npm run coverage`, lint,
typecheck and `npm test`, exit 0 each; `cargo fmt --check`,
`cargo clippy --all-targets --all-features -- -D warnings`, `cargo test` and
`cargo deny check`, exit 0 each. Final Rust totals: 442 passed, zero failed,
five ignored (existing manual benchmarks). Conformance runners report 202
outer passes and 14 security-subprocess passes, zero failures. Knowledge
recording: 92 passing assertions, no crash/unmatched provider request.

Coverage: knowledge 9/9 (all six registered read/search operations plus the
three proxied writes), HTTP 207/796, WS 4/26 and 6/24, MCP 88/88. No Rust
line/branch coverage measured. Baseline files 00–36 are unchanged versus
`f69ae706`; no baseline re-recording. Test-container label and Rust-test-name
inventory checks returned empty stdout after the suites. No push, GitHub
action or arena-container access. Detailed commands, actual exit codes,
test-authoring corrections and benchmark limits: `rust/QA-knowledge-read.md`.

Proxy table delta from implementation: none. Personal/install list, one entry
and cleanup history remain native; readiness/stats/search are native with
embedding off. Space requests, embedding-on answers and all knowledge writes
remain proxied. Existing implementation deviations remain unchanged; no new
deviation found. Follow-up `a1e3b253` still owns embedding-backed conformance
with a fake embedding model. D1–D5 remain fixed.

## Item 37 review fix: decoded NUL in the knowledge query — 2026-11-26

The read-only review of `f5a13405` reproduced an unrecorded mismatch:
`GET /api/knowledge?purpose=%00` reached the native list query, and
PostgreSQL's rejection of a NUL byte in a text parameter produced a Rust
error body that differed from Node's 500 (Node's body embeds the failed SQL
text and its parameters). Rust must not reproduce that disclosure, so the fix
widens the existing exceptional-input delegation instead:
`shape_to_node` in `rust/crates/octipus-api/src/routes/knowledge.rs` now hands
any query whose decoded key or value contains NUL to Node, next to bad escapes,
repeated keys and non-digit paging. Unit assertions cover `purpose=%00`, a NUL
inside a longer value and a NUL key.

The knowledge scenario gained the step `list: NUL purpose`, recorded against
Node; the baseline re-recording is additive: `37-knowledge-native.json` gains
that one 500 response plus the identifier renumbering that its two newly seen
UUIDs cause, `index.json` moves knowledge-native from 92 to 93 tests, and the
baseline files 00–36 are unchanged. The first Node compare after recording showed that
Node's own answer races: `listAll` (src/core/rag/embeddings.ts) runs the page
query and the count query through `Promise.all`, and the error message quotes
whichever rejects first. The new normalization pattern `knowledge-list-sql`
(conformance/src/normalize.ts, with a harness case) masks the quoted SQL after
`Failed to list knowledge entries: Failed query: ` only, so status, error prefix
and every other SQL-bearing body (settings, MCP tools) still compare exactly; the
baseline was recorded again with the pattern in place. The scenarios listed by the baseline run as
having failing assertions are the same pre-existing set as before (their index
entries are unchanged).

Proxy table delta: none beyond NUL-bearing knowledge queries, which are now
proxied. Deviations: none new. The Node SQL-error disclosure stays an
out-of-scope Node observation; follow-up item `6db81c92` audits the same NUL
class in the other native groups (notes, notifications, persona,
recurring-tasks, settings, skills, tasks). Verification: after the final recording, two `npm run compare`
and two `CONFORMANCE_TARGET=rust npm run compare` exit 0 with `No differences
from the baseline`; `npm run coverage` exits 0 (knowledge 9/9); `npm test`,
lint and typecheck exit 0; `cargo fmt --check`, `cargo clippy --all-targets
--all-features -- -D warnings`, `cargo test` (442 passed, 0 failed) and
`cargo deny check` exit 0. Local, git-ignored logs:
`conformance/runs/rv37-*.log`.

## Item #38 handoff: 2-g7 audit native — 2026-11-26

### Completed scope

- Group located via the contract: `GET /api/admin/audit` is the only audit
  operation and carries the `admin` tag (41 operations; src/api/routes/admin.ts).
  No other admin operation is audit-specific, so the item moves this one
  operation. The coverage gate only knew whole tags; `conformance/src/coverage.ts`
  now accepts a registry group `<tag>:<path>` that gates the tag's operations
  at or below that path (whole segments), and a native route of such a
  sub-group must serve one of those operations (tests in
  `conformance/test/native-coverage.test.ts`). The registry lists
  `admin:/api/admin/audit`; the admin tag as a whole stays ungated and proxied.
- Scenario `audit-native` (conformance/src/audit-scenario.ts, 33 tests):
  anonymous 401, non-admin 403 (also with filters and with an unknown
  action), `listRecent` with the limit arithmetic (default, 0, -0, empty,
  non-number, fraction, leading space, exponent, unknown key, space header),
  `findByUser` (wins over `action`, limit, member UUID, unknown, default
  limit 100, cap 1000), `findByAction`, the empty-string fall-throughs, every
  column (inet host/netmask/IPv6/mapped, jsonb details incl. `2.0`, session
  and workspace ids, sub-millisecond timestamp), and Node's own answers
  (negative limit, unknown action, NUL user and action, repeated key, bad
  escape). Seeded rows are dated 2099/2100, after every row the run writes,
  so no recording depends on the order of background audit-shadow inserts;
  the member-UUID and negative-limit steps are narrowed to seeded rows for
  the same reason (the first recording showed the member's own shadow rows
  and, for `limit=-1`, all 908 rows). Baseline change additive
  (index.json, 38-audit-native.json; 00–37 unchanged).
- Consistency-audit verdict honoured (rust-port-consistency.md §4, audit
  2-g7: NATIVE-SAFE, a pure read). The cross-cutting audit-shadow middleware
  the verdict also assigns to this group already exists in
  `rust/crates/octipus-api/src/pipeline/audit.rs` (landed with 2a-3 before
  the first native write group); unchanged here.
- Native in octipus-api (`routes/audit.rs`): `requireAdmin` (401/403
  bodies via `guards::admin_denied`), `Math.min(parseInt(limit||'100')||100,
  1000)`, the three repository queries with Drizzle's row shape
  (`json_build_object`, inet in its output form, `js::normalize` on jsonb).
  Hand-overs to Node: negative limit (Drizzle binds it as is and PostgreSQL
  answers every row; a huge one is Node's bigint error), an `action` outside
  the `audit_action` enum (checked with `enum_range`, unknown answer hands
  over), decoded NUL in a key or value, repeated keys, bad escapes, escaped
  paths.
- Tests: unit tests for the limit arithmetic and the shape hand-overs;
  Postgres integration test
  `audit_log_read_is_native_for_admins_and_hands_node_its_error_answers`
  (native answers, inet/jsonb/timestamp rendering, hand-overs proxied).

### Verification

| Command (cwd) | Exit | Evidence |
|---|---:|---|
| `npm run baseline` (conformance) | 0 | only index.json and 38-audit-native.json changed; failing list = the documented pre-existing set (audit-native not in it) |
| `npm run compare` (conformance, twice, before the Rust change) | 0, 0 | "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` (twice, with the native route) | 0, 0 | "No differences from the baseline" |
| `npm run coverage` | 0 | native groups admin:/api/admin/audit, knowledge, notes, notifications, persona, recurring-tasks, settings, skills, tasks; HTTP 207/796, WS 4/26 and 6/24, MCP 88/88 |
| `npm test` / `npm run lint` / `npm run typecheck` (conformance) | 0 / 0 / 0 | 204 + 14 passed, 0 failed |
| `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` (rust) | 0 / 0 | clean |
| `cargo test` (rust) | 0 | 445 passed, 0 failed, 5 ignored |
| `cargo deny check` (rust) | 0 | advisories ok, bans ok, licenses ok, sources ok |

HTTP coverage is unchanged at 207/796: `GET /api/admin/audit` was already
reached by the mcp-tools scenario (`?limit=50`); this item adds the
group-level scenario behind it. No test container left
(`docker ps -a --filter label=octipus-conformance=1` and
`label=octipus-rust-test=1` empty); no arena container touched; no push,
no GitHub action. Local, git-ignored logs: `conformance/runs/a38-*.log`.

### Proxy table delta

| Route | Before | After |
|---|---|---|
| GET /api/admin/audit (admin, non-negative limit, known or no action, no NUL / repeated key / bad escape) | proxied | native |
| GET /api/admin/audit with the shapes above; every other /api/admin/* operation | proxied | proxied (unchanged) |

### Deviations (open)

- None new. The mcp-tools recording's `GET /api/admin/audit?limit=50` (now
  native on the Rust target) lists rows the run itself wrote, ordered by
  `created_at` with physical order on ties, the same query in both
  backends; it compared clean twice.
- Impersonated requests stay with Node (pipeline `Derived::Impersonating`),
  as for every native group.

## Item 38 QA handoff: audit native boundaries, 2026-11-26

QA started at `1e6f3153` on `rust-port` with a clean working tree. Existing
conformance tests passed (204 plus 14 security checks); existing `cargo test`
passed (445 passed, 0 failed, 5 ignored) before adding tests.

### Added tests

- `rust/crates/octipus-api/src/routes/audit.rs`: two unit tests cover the
  999/1000/1001 cap boundaries, JavaScript numeric prefixes and overflow,
  Unicode whitespace, decoded duplicate keys, malformed escapes, NUL,
  negative limits, and values that must not be decoded twice.
- `rust/crates/octipus-api/tests/pipeline_pg.rs`: one isolated Postgres
  integration test seeds 1006 rows to prove the cap for all three reads,
  descending order, user-filter precedence over an invalid action, empty
  results, empty-user fallthrough, and delegation of HEAD/POST/PUT/PATCH/
  DELETE/OPTIONS. It also benchmarks 32 authenticated audit reads without a
  timing assertion: 861.30672 ms in the focused debug run, observational
  only (not a Node/Rust performance comparison).
- `conformance/test/native-coverage.test.ts`: one unit test requires every
  HTTP method and descendant operation in a tag/path sub-group, keeps
  siblings and foreign tags outside its coverage scope, and rejects a
  native route claiming a foreign-tag descendant.

### Verification

All commands below used the repository's local toolchains. PostgreSQL-backed
checks ran on the selected host: the generic Python/Node test-container
runner does not provide arbitrary PostgreSQL services or a Rust image.

| Command (cwd) | Exit | Evidence |
|---|---:|---|
| `npm test` (conformance, before / after tests) | 0 / 0 | 204 + 14 before; 205 + 14 after; 0 failed |
| `cargo test` (rust, before / after tests) | 0 / 0 | 445 before; 448 after; 0 failed, 5 ignored in each run |
| `cargo test -p octipus-api audit -- --nocapture` (rust) | 0 | 8 unit + 3 integration tests passed; includes the audit benchmark |
| `npm run compare` (conformance, twice) | 0 / 0 | all 39 recordings match; "No differences from the baseline" both times |
| `cargo build --release --bin octipus` (rust) | 0 | rebuilt before Rust comparisons |
| `CONFORMANCE_TARGET=rust npm run compare` (conformance, twice) | 0 / 0 | all 39 recordings match; "No differences from the baseline" both times |
| `npm run coverage` (conformance) | 0 | native audit operation covered, 1/1; HTTP 207/796; WS 4/26 and 6/24; MCP 88/88 |
| `npm run lint` / `npm run typecheck` (conformance) | 0 / 0 | no lint or type errors |
| `cargo fmt --check` (rust, final) | 0 | initial check exited 1 for a new assertion's wrapping; `cargo fmt` fixed it (exit 0) |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust) | 0 | no warnings |
| `cargo deny check` (rust) | 0 | advisories ok, bans ok, licenses ok, sources ok |

`git diff --exit-code c8357e67^ HEAD -- "conformance/baseline/0*.json"
"conformance/baseline/1*.json" "conformance/baseline/2*.json"
"conformance/baseline/3[0-7]*.json"` exited 0 with no output: baseline
files 00-37 are unchanged. No baseline or normalization rule changed in QA.
The registry still lists `GET /api/admin/audit` under
`admin:/api/admin/audit`; the full admin tag remains 1/41 covered, while
this native sub-group is 1/1. Coverage is contract-operation coverage;
instrumented Rust line/branch coverage was not measured.

The 17 recorded assertion failures in the Node reference remain part of the
baseline and reproduce in comparisons; audit-native has 33 checks and zero
failures. npm reports `Unknown env config "store-dir"`; it does not fail
the checks. No new runtime bug or deviation found.

### Proxy table and cleanup

No QA proxy-table delta. Normal admin `GET /api/admin/audit` stays native;
the documented query-shape/error/impersonation handovers and every other
admin operation stay with Node. Cross-cutting audit-shadow middleware is
unchanged.

Both `docker ps -a --filter label=octipus-conformance=1 --format
"{{.ID}} {{.Names}}"` and the same command with
`label=octipus-rust-test=1` exited 0 with empty stdout after all checks.
No arena container touched. No push or GitHub action. Local ignored logs:
`conformance/runs/a38-qa-*.log`; background command exit codes are also saved
as `a38-qa-*.exit`.

### Review follow-up: audit label lookup off the request path

The review noted that the routing decision for `GET /api/admin/audit?action=…`
ran a database lookup of the `audit_action` labels on every request, before
authentication and rate limiting, so anonymous callers could drive database
load. `routes/audit.rs` now reads the label set once per process into a
`tokio::sync::OnceCell` (a failed read is not cached; that request goes to
Node and the next one retries). New test
`audit_action_labels_are_read_once_not_per_denied_request` covers anonymous
requests with known and unknown labels and proves no per-request lookup.

Deviation (recorded): a label added by a migration while the Rust process runs
is unknown to it until restart, so such requests go to Node; the answer is
still Node's, only one hop slower. Postgres cannot drop enum labels, so the
cache never wrongly treats a label as known. No proxy-table delta.

Checks: `cargo fmt --check` 0; `cargo clippy --all-targets --all-features --
-D warnings` 0; `cargo test --workspace` 0 (449 passed, 5 ignored);
`cargo deny check` 0; `CONFORMANCE_TARGET=rust npm run compare` twice, 0 / 0,
"No differences from the baseline". Conformance sources unchanged.

## Item #39 handoff: 2-g8 vault/secrets native — 2026-11-26

### Completed scope

- Scenario `vault-native` (conformance/src/vault-scenario.ts, 113 tests,
  0 failing against Node) covers all 8 operations of the `vault` tag:
  route schemas (422), anonymous 401, admin-only system writes and the
  reserved name (403), create (value required, login fields refused, a
  Login namesake 409, the update-in-place path through `getByName` incl. a
  legacy key version re-sealed, an expired namesake stored beside, an
  undecryptable namesake 500), system / user / workspace owners and scopes,
  list per principal and workspace, update / rotate / delete with their
  not-found answers and cross-user refusals, and what Node keeps (Logins,
  API connections, certificate inspection, telephony names, `expiresAt`,
  ids Postgres refuses, a list carrying an API connection). A natively
  rotated and a natively re-created system secret are read back through
  Node (`GET /settings/litellm.apiKey`, masked only when Node decrypts it).
  The first Node compare pair differed in the admin list's `accessCount` of
  system rows (reads by earlier concurrent scenarios, the same race as
  `racyPaths.vault`); the scenario now resets the system rows' counters
  first, re-recorded. Baseline change additive (index.json,
  39-vault-native.json; 00–38 unchanged).
- Consistency-audit verdict honoured (rust-port-consistency.md §4, vault):
  create, update, rotate and delete of the ten `TELEPHONY_SECRET_NAMES` go
  to Node — by body name before the pipeline, by credential id after
  authentication (`vault::node_scope`, authenticated callers only, so no
  anonymous database load). Delete is forwarded too although Node resets
  nothing on delete (the verdict names it). Login-token sessions need
  nothing.
- Native in octipus-api (`routes/vault.rs`): list, create, update, rotate,
  delete as SQL over `vault` and `audit_log` (credential_created /
  _accessed / _updated / _deleted rows as Node writes them; advisory lock
  and duplicate check of `store`). Values sealed with
  `octipus_security::vault::VaultKeys` (new `seal_for_row`: rotate and the
  legacy re-seal keep the value untrimmed, as Node). Keys derived once per
  process from `MASTER_KEY` (`Native::vault_keys`, PBKDF2 off the runtime
  threads).
- Tests: 3 unit tests (hand-over shapes, ids/bodies, schema members), 1
  security unit assertion (trim vs seal), Postgres integration test
  `vault_writes_are_native_and_node_keeps_logins_connections_and_telephony`
  (ciphertext decrypted with Node's scheme after create / legacy re-seal /
  rotate / update, audit rows, reserved 403, hand-overs proxied, list beside
  an API connection or an operator connection file proxied, double delete).
  `router_serves_every_registered_route_natively_with_a_database` fills the
  vault `{id}` with a UUID (a non-UUID id is Node's).

### Verification

| Command (cwd) | Exit | Evidence |
|---|---:|---|
| `npm run baseline` (conformance) | 0 | only index.json and 39-vault-native.json changed; failing list = the pre-existing set (health, tools, experts, skills, messaging, channels, gateway, expert-routing-flow, expert-registry-parity) |
| `npm run compare` (conformance, twice, before the Rust change) | 0, 0 | "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` (twice, vault native) | 0, 0 | "No differences from the baseline"; front counters native 200 397→440, 400 15→28 vs item 38 |
| `npm run coverage` | 0 | native groups incl. vault (8/8); HTTP 212/796, WS 4/26 and 6/24, MCP 88/88 |
| `npm test` / `npm run lint` / `npm run typecheck` (conformance) | 0 / 0 / 0 | 205 + 14 passed, 0 failed |
| `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` (rust) | 0 / 0 | clean |
| `cargo test` (rust) | 0 | 453 passed, 0 failed, 5 ignored |
| `cargo deny check` (rust) | 0 | advisories ok, bans ok, licenses ok, sources ok |

No test container left (`docker ps -a --filter label=octipus-conformance=1`
and `label=octipus-rust-test=1` empty); no arena container touched; no
push, no GitHub action. Local, git-ignored logs: `conformance/runs/a39-*.log`.

### Proxy table delta

| Route | Before | After |
|---|---|---|
| GET /api/vault (no repeated key, workspaceId empty or a UUID, no API connection on the caller's or, for an admin, system rows, no operator connection file) | proxied | native |
| POST /api/vault (not a Login, not a telephony name, no non-empty expiresAt, workspace scope only with a UUID workspaceId) | proxied | native |
| PATCH /api/vault/{id} (UUID id, no non-empty expiresAt, not a telephony row) | proxied | native |
| DELETE /api/vault/{id}, POST /api/vault/{id}/rotate (UUID id, not a telephony row) | proxied | native |
| PUT /api/vault/{id}/login, PUT /api/vault/{id}/api-connection, POST /api/vault/{id}/api-certificate; the shapes above | proxied | proxied (unchanged) |

### Deviations (open)

- None in answers. Recorded assumptions: the list, the create collision
  check and the "existing entry" lookup carry no ORDER BY in Node either,
  so both backends answer in physical row order (same as earlier groups).
- The API-connection hand-over is broader than Node's rule: any active row
  whose metadata has an `apiConnection` key (valid or not) sends the list
  to Node, so Rust never has to port `apiConnectionSchema` for the list.
- `MASTER_KEY` is read once per Rust process, as Node's `initializeVault`.
- Impersonated requests stay with Node (pipeline `Derived::Impersonating`),
  as for every native group. Telephony writes move with 4d.

## Item #39 independent QA handoff — 2026-11-26

Verified `4d603c93` on `rust-port`, initially clean. Baseline conformance
tests: 205 harness checks plus 14 Node/Rust security checks, zero failures.
Baseline `cargo test`: 453 passed, zero failed, five ignored.

### Added tests

- `rust/crates/octipus-api/src/routes/vault.rs`: two unit tests check all
  ten telephony names and similar-name controls, UTF-16 surrogate-pair
  length boundaries, absent/empty/null fields and mixed array rejection.
- `rust/crates/octipus-api/tests/pipeline_pg.rs`: one isolated PostgreSQL
  integration test checks create/update/rotate/delete delegation for all
  ten telephony names, unchanged ciphertext/activity/access counts after
  delegated requests, native anonymous 401s, metadata-only native lists
  with no encryption/value fields, and no credential audit writes for
  refused or read-only operations. Informational benchmark: 16 authenticated
  metadata reads took 346.487286 ms in the focused debug run. No timing
  assertion; this is not a Node/Rust performance comparison.

Reviewed the native vault handlers against `src/api/routes/vault.ts` and
`src/security/vault.ts`, including schema validation, scope inference,
existing-name updates, legacy re-sealing, trim-versus-rotate semantics,
audit events, reserved names, login failures and proxy ownership. No new
runtime defect found. No production behavior, baseline or normalization
change made in QA.

### Verification

Commands use cwd `conformance/` for npm and `rust/` for Cargo. The selected
host ran PostgreSQL-backed checks: `run_test_container` supports Python/Node
images, not Rust images or arbitrary PostgreSQL services. Local ignored logs
and actual exit-code files: `conformance/runs/qa39-*.log` and `qa39-*.exit`.

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` (before / after) | 0 / 0 | 205 + 14 passed each run; zero failed |
| `cargo test` (background baseline / final) | 0 / 0 | 453 / 456 passed; zero failed, five ignored each run |
| `cargo test -p octipus-api vault -- --nocapture` | 0 | five unit and two PostgreSQL integration tests passed; benchmark above |
| `npm run compare` (twice) | 0 / 0 | 40/40 recordings match each time; `No differences from the baseline` |
| `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0 / 0 | 40/40 recordings match each time; `No differences from the baseline` |
| `npm run coverage` | 0 | vault 8/8; all registered native groups meet coverage gate |
| `npm run lint` | 0 | no lint errors |
| `npm run typecheck` | 0 | no type errors |
| `cargo fmt` | 0 | formatted the added tests before final checks |
| `cargo fmt --check` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | clean |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `git diff --check` (repo root) | 0 | no whitespace errors |
| `git diff --exit-code -- src/ mcp-server/ web/ conformance/baseline/ rust/crates/octipus-api/native-routes.json` (repo root) | 0 | reference, baseline and registry unchanged |

The initial foreground `cargo test` call returned the tool error
`Error: Execution timed out after 60000 ms`; no process exit code was
available from that call. Background baseline and final executions above
completed with captured exit 0. This timeout is not counted as a test pass.

Coverage is contract-operation coverage: HTTP 212/796 (26.6%), WS 4/26
client-to-server and 6/24 server-to-client, MCP 88/88. No instrumented Rust
line/branch coverage measured. Vault-native baseline has 113 checks and
zero failures; the 17 existing Node assertion failures across nine other
recordings remain visible and match in all four comparisons. npm warns
`Unknown env config "store-dir"`; checks still exit 0. PostgreSQL migration
NOTICE messages are informational.

### Proxy table, deviations and cleanup

No QA proxy-table delta. Registry retains vault's five native operations
(list/create/update/delete/rotate) with the implementation's conditional
handovers; login settings, API connections and certificate inspection
remain Node-owned. Telephony writes remain Node-owned until 4d. Expiry,
invalid-id/query/body and connection-bearing-list handovers stay as recorded
in the implementation handoff above. No new deviation.

Both `docker ps -a --filter label=octipus-conformance=1 --format
"{{.ID}} {{.Names}}"` and the same command with
`label=octipus-rust-test=1` exited 0 with empty stdout after all checks.
No arena containers touched, no push and no GitHub action. Continue with
the next coordinator-selected item; the remaining Node-only vault features
still require their later port before vault becomes wholly native.

## Phase 2 gate handoff (item #40) — 2026-11-26

Phase 2 is closed at `28f23b81`. The gate passed: the full conformance suite
shows zero differences from the committed baseline twice against Node and
twice through the Rust front with every Phase 2 native group served by Rust.
The full-stack web E2E project and `eval:decisions` are green on the Rust
target, and every Rust and conformance quality gate exits 0. The gate itself
changed no code, baseline, normalisation rule or registry entry.

### Completed scope

- 2a security (`octipus-security`): vault seal/open byte-compatible with
  Node, JWT, session cookies, password hashes, TOTP, passkeys, SAML; the
  native-route framework with its first group (notifications).
- 2b repositories and seeds: shared storage foundation, repositories added
  per route group as each went native.
- 2c models (`octipus-models`): provider clients with request/response
  fidelity, token counting, circuit breaker, cost, capabilities.
- 2d `octipus-mcp`: all 88 MCP tools, compact toolset, stdio and HTTP
  transports, auth, deadline/retry key and the agent bridge client; the
  black-box copy of `mcp-server/test` passes against the Rust binary.
- Phase 2 exit groups native (items #32–#39): settings, persona, notes,
  tasks + recurring-tasks, skills, knowledge (read), audit, vault. Section 5
  names "profiles": the contract has no `/api/profiles`; the user profile
  surface is the `persona` tag, which is what 2-g2 made native.

### Verification

Run on `28f23b81` with a clean tree. Commands from `conformance/` unless
marked `rust/`. Local, git-ignored logs: `conformance/runs/g40-*.log`, exit
codes in `g40-*.exit`.

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` | 0 | 205 + 14 passed, 0 failed |
| `npm run lint` | 0 | |
| `npm run typecheck` | 0 | |
| `npm run coverage` | 0 | every registered native group fully covered (table below) |
| `npm run compare` (run 1, run 2) | 0, 0 | 40/40 recordings match; "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` (run 1, run 2) | 0, 0 | 40/40 recordings match; "No differences from the baseline"; front counters native 671 requests (200: 440), proxied 640 |
| `BACKEND=rust npm run fullstack -- --reporter=dot --workers=12` | 0 | 83 passed (current project size since the stub-suppression fix) |
| `BACKEND=node npm run decisions` | 0 | companion-authority 30/31 correct, equals baseline |
| `BACKEND=rust npm run decisions` | 0 | companion-authority 30/31 correct, equals baseline |
| `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | 70 tests, 70 pass |
| `npm run test:mcp-server` (Node build) | 0 | 70 tests, 70 pass |
| `cargo fmt --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo test` (rust/) | 0 | 456 passed, 0 failed, 5 ignored |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |

The baseline's pre-existing failing suite assertions (health, tools,
experts, skills, messaging, channels, gateway, expert-routing-flow,
expert-registry-parity) reproduce identically on both targets. After the
runs, `docker ps -a --filter label=octipus-conformance=1` and
`--filter label=octipus-rust-test=1` are empty; no `octipus-arena-*`
container was touched. No push, no GitHub action.

### Coverage

Contract operations with at least one scenario: HTTP 212/796 (26.6 %),
WebSocket client-to-server 4/26, server-to-client 6/24, MCP tools 88/88.

| Native group | Covered / total |
|---|---|
| notifications | 3/3 |
| settings | 21/21 |
| persona | 10/10 |
| notes | 22/22 |
| tasks | 21/21 |
| recurring-tasks | 6/6 |
| skills | 26/26 |
| knowledge | 9/9 |
| vault | 8/8 |
| admin (only `GET /api/admin/audit` registered native) | 1/41, the registered operation covered |

### Proxy table (state at the Phase 2 gate)

`native-routes.json` registers 61 operations: 59 in ten groups plus the
top-level `/health` and `/metrics`. Each native operation hands specific
request shapes back to Node, as listed in the per-item handoffs.

| Route | Owner |
|---|---|
| `/health`, `/metrics`; static web dist | Rust, native |
| notifications (3 ops) | Rust, native |
| settings: 9 core ops | Rust, native; host-bound ops (egress, execution-environments, companion-maintenance, cli-tools, kubeconfig) proxied until Phase 3 |
| persona (10 ops) | Rust, native; arms for non-built-in roles proxied |
| notes: personal-scope reads, query, index, tags, daily, pin; personal revisions/proposals 404 | Rust, native; note writes, `GET /notes/{id}`, suggestions and every space request proxied |
| tasks: personal list, lists, `{id}`, comments, `/me/work`; recurring-tasks CRUD + executions | Rust, native; every task write, my-day, `view=next`, `due=today`, `tz`, parse, role-agents proxied |
| skills: exports (non-markdown), topic PATCH/DELETE, bulk topics | Rust, native; registry-dependent reads/writes, POST/PATCH skill, exchange, proposals, markdown exports proxied |
| knowledge: list, `{id}`, cleanup-history; readiness, stats, search with the embedding capability off | Rust, native; capability-on, space, delete, cleanup, index proxied |
| `GET /api/admin/audit` | Rust, native; every other `/api/admin/*` proxied |
| vault: list, create, update, rotate, delete | Rust, native; Logins, API connections, certificates, telephony names, `expiresAt` proxied |
| everything else under `/api`, `/v1`, `/a`, `/__artifacts__`, `/gateway`, `/federation`, `/ws` | Node, proxied |

### Groups and operations the audit forced to wait

From `docs/plans/rust-port-consistency.md` and the item handoffs:

- **Task writes** — MOVE-WITH-3j: Node's handlers publish `tasks.changed`
  on the in-process gateway hub, which has no cross-process relay.
- **Space notes and note writes** — space writes wait for 4e + 3j (in-memory
  Yjs DocHub); personal writes, `GET /notes/{id}` and suggestions wait for
  embeddings (2c-3).
- **`POST /skills/reload-mounted`** and registry-dependent skill routes —
  in-process skill registry, until 3a brings the Rust skill snapshot.
- **Knowledge with an embedding model bound** — waits for the 2c embedding
  follow-up (no scenario reaches it while the harness binds none).
- **Vault telephony secrets** — Node resets telephony clients in process;
  forwarded until 4d.
- **Settings host-bound groups** — shell/sandbox, Phase 3.
- **Scheduler and queue consumers** — Node cannot disable them (D8 patch,
  PR #591); claim-based, so Phase 2 is unaffected; single ownership moves in
  item 3d.

### Deviations (open)

No new deviation from the gate. The per-item deviations recorded in the
handoffs of items #32–#39 remain open, in summary: settings hot-reload runs
once on a Rust write and twice on a Node write, NOTIFY-delayed visibility in
Node, and a DB error answering 500 where Node answers 200 `{error}`; persona
presets and built-in roles are captured data; ICU (`und-x-icu`) collation
for notes tags and task lists where Node uses `localeCompare`; UTF-16 preview
cuts through a surrogate pair give U+FFFD; Rust/Postgres clocks for
`updated_at`/`learnedAt`; knowledge capability read per request vs Node's
snapshot; skills portable-array and principal-kind hand-overs; impersonated
requests stay with Node for every native group; Node bug `GET
/api/tasks?due=today` 500 recorded in the baseline (upstream PR #596 under
D9). Companion decisions are checked against the Rust-migrated schema, not a
native check, until Companion goes native in Phase 3.

Next: Phase 3 per section 5, with the per-group protocol unchanged
(scenarios recorded against Node, audit verdict, native, Rust compare zero
diff twice, coverage gate, handoff).

## Phase 2 gate independent QA handoff (item #40) — 2026-11-26

Verified `b4f17a15e2929a48c3d005a6c266aea88aed8127` on a clean
`rust-port`. `git show --stat --oneline b4f17a15` exits 0 and shows only
135 inserted lines in this plan. No new runtime behavior was introduced by
that commit; QA adds no duplicate unit or integration tests for this
documentation-only gate. Existing boundary, isolation, invalid-input,
proxy-hand-over and observational benchmark tests were exercised instead.

### Independent verification

Commands use cwd `conformance/` unless marked otherwise. Background commands
capture the actual process exit status immediately after each command in
git-ignored `conformance/runs/qa40-*.exit`, with stdout/stderr in the matching
`.log`. The initial `npm test`, coverage, fmt, clippy and deny checks returned
their exit codes directly through the shell tool.

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` | 0 | outer summary: 205 passed, 0 failed; Node security subprocess: 14 passed, 0 failed |
| `npm run lint` | 0 | no lint findings |
| `npm run typecheck` | 0 | no type errors |
| `npm run coverage` | 0 | HTTP 212/796; WS 4/26 + 6/24; MCP 88/88; native coverage gate passes |
| `npm run compare` (twice) | 0 / 0 | each: 40/40 recordings match; `No differences from the baseline` |
| `CONFORMANCE_TARGET=rust npm run compare` (twice) | 0 / 0 | each: 40/40 recordings match; `No differences from the baseline` |
| `BACKEND=rust npm run fullstack -- --reporter=dot --workers=12` | 0 | `83 passed (17.7s)` |
| `BACKEND=node npm run decisions` | 0 | `node: companion-authority 30/31 correct, equals baseline` |
| `BACKEND=rust npm run decisions` | 0 | `rust: companion-authority 30/31 correct, equals baseline` |
| `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | 70 passed, 0 failed |
| `npm run test:mcp-server` | 0 | Node build: 70 passed, 0 failed |
| `cargo fmt --check` (`rust/`) | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` (`rust/`) | 0 | clean |
| `cargo test` (`rust/`) | 0 | summed test summaries: 456 passed, 0 failed, 5 ignored |
| `cargo deny check` (`rust/`) | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `git diff --exit-code -- src/ mcp-server/ web/ conformance/baseline/ rust/crates/octipus-api/native-routes.json` (root) | 0 | reference, baseline and registry unchanged |
| `docker ps -a --filter label=octipus-conformance=1 --format "{{.ID}} {{.Names}}"` (root) | 0 | empty stdout |
| `docker ps -a --filter label=octipus-rust-test=1 --format "{{.ID}} {{.Names}}"` (root) | 0 | empty stdout |

### Findings and limits

No new regression found. Every comparison reproduces the same 17 failing
Node-baseline assertions; a successful comparison proves parity with those
failures, not that those individual assertions pass. Companion's known
30/31 result remains a schema-backed Node check for the Rust target until
the native Companion port. The 83-test web selection is not the entire
stubbed web suite. Contract-operation coverage is not instrumented Rust
line/branch coverage; none was measured. Existing benchmarks ran without
timing thresholds; this QA does not establish Node/Rust performance parity.
Live-model smoke evals and the root reference suite were not rerun in this
bounded gate QA.

Warnings reviewed: npm reports `Unknown env config "store-dir"`;
the web build reports `[SOURCEMAP_BROKEN]` for
`@tailwindcss/vite:generate:build`; PostgreSQL migration NOTICE messages are
informational. These checks still exit 0. The native runner was used because
these checks need the installed Rust toolchain, browser and disposable
PostgreSQL services; the Python/Node-only container runner is not a substitute
for this stack. No dedicated Docker tool was discovered, so cleanup was
verified with the registered shell's read-only label-filtered inventory.

Proxy table, native-group coverage and all open deviations remain exactly
as recorded in the Phase 2 gate above: 61 registered operations with
conditional Node hand-overs, all other traffic proxied. No baseline,
normalisation, production code or registry change. No outward Git action,
no arena-container operation and no test container left behind. This QA
closes only item #40; the coordinator selects the next Phase 3 item.

## Item #41 handoff: 3a octipus-agent loop library — 2026-11-26

### Completed scope

New crate `rust/crates/octipus-agent` (library only; no route, gateway or
binary uses it yet, the WebSocket gateway goes native in 3j):

- `runner.rs` — `Agent::run`, the loop of `src/core/agent-worker.ts`: input
  guard (block = refusal without a model call, warn = security reminder in the
  turn's volatile tier), steering drained at the loop top, tool-output soft cap,
  proactive (`min(100k, 0.8 × window)`, > 10 messages → 0.6 × window, keep 10)
  and regular (0.8 × window, keep 20) compaction, pre-flight token budget,
  fatal-connection / context-overflow (cut tool outputs to 2000, compact to
  0.5 × window, keep 6, retry) / transient (classification or Node's message
  heuristics, ≤ 3 retries, backoff doubling) recoveries, replan when guidance
  arrived during the call, sequential tool execution, failure streak (nudge at
  4, tools off at 8), output guard + swarm-scaffolding strip, and the graceful
  no-tools summary with deterministic recap at the iteration limit. Each steer
  grants one iteration, as `steer()` does in Node.
- `compaction.rs` — `serializeConversation`, `extractFileOperations`,
  `buildSummarizationPrompt`, `calculateTotalTokens`, `truncateOldestToolOutputs`,
  `compactMessages` (atomic blocks, user anchor), `createSummaryMessage`,
  `summaryBudgetTokens`, `createLLMSummary` (map-reduce condense over ≤ 8
  chunks, keyword fallback) and `compactMessagesWithSummary`.
- `envelope.rs` — `truncateKeepingEnvelope` (an untrusted envelope a cut runs
  through is closed before the marker).
- `guards.rs` — `guardInput`, `buildSecurityReminder`, `guardOutput`,
  `stripSwarmScaffolding`, `FailureStreakDetector` and its two messages.
- `steering.rs` — cloneable steering handle (queue + iteration grants).
- `prompt.rs` — the 16 built-in role templates compiled in verbatim with
  `include_str!` from `src/core/agent/roles/<role>/prompt{,.lite}.md`, the four
  guidance blocks prepended as `getRoleConfig` does, `stripSecurityPreamble`,
  `formatCriticalRules`, `buildTopicHint` (JavaScript `toFixed(2)` ties),
  `buildPreHookVolatileParts` (clock injected), `assembleSystemPrompt`,
  `splitHookedRolePrompt`. The guidance constants are copies;
  `tests/prompt_sources.rs` parses the Node template literals and fails on drift.

### Verification

Run on `651d6b9b` plus this change. Logs (git-ignored): `conformance/runs/i41-*.log`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo test` (rust/) | 0 | 488 passed, 0 failed, 5 ignored (456 before; +20 unit, +8 loop, +3 snapshot, +1 source parity) |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | no conformance file changed |

`tests/agent_loop.rs` runs every case against the conformance fake provider
(started through `octipus-models/tests/fake-provider-peer.ts`, every request
must match a scripted rule): tool round trip, iteration limit with a no-tools
summary request, failure streak nudge then tools off, summary compaction
reaching the next request, context-overflow cut and retry, transient retry /
fatal surfacing, steering injected by a running tool with the granted
iteration, input block / warn reminder / output-guard replacement, and the
budget refusal. Snapshots in `crates/octipus-agent/tests/snapshots/`:
`general_full`, `general_lite`, `general_critical_rules`,
`root_turn_volatile_tier`, `quiet_turn_volatile_tier`. No container was
created; `docker ps -a --filter label=octipus-rust-test=1` and
`--filter label=octipus-conformance=1` are empty. No push, no GitHub action.

### Proxy table

Unchanged (no route went native in this item).

### Deviations (open)

- The full root-runner composition (delegation policy, memory, context hooks,
  learned skills, persona hook, plan/inline-UI/toolshim recoveries, wall-clock
  races, quotas and spend budgets, persistence, events, delegation) is not in
  this item; each arrives with the item that owns it. `Agent::run` composes
  only the static role prompt plus `buildPreHookVolatileParts`.
- Compaction has no `compact:before` hook and no cache-reading continuation
  summary yet (hooks item, session-compaction port).
- Tool results are the handler's text (errors verbatim); Node's tool-executor
  formatting, spill and untrusted wrapping arrive with the tool-executor item,
  as does unwrapping envelopes in the iteration-limit recap.
- JavaScript UTF-16 slices that would split a surrogate pair are floored to
  the char boundary; regex `\s` uses the Unicode set where JavaScript's differs
  slightly (U+FEFF); `\b` is kept ASCII as in JavaScript.
- Node counts `estimateTokens("[]")` for an assistant message carrying an
  empty `toolCalls` array; Rust messages cannot tell empty from absent and count 0.
- Like Node, `AuthFailed` (recovery `ROTATE_CREDENTIAL`) is retried three
  times in the loop; kept for parity.
- Role prompt files are compiled from `src/`; Phase 6 must move
  `src/core/agent/roles/*/prompt*.md` next to the crate before deleting `src/`.
- The composed prompt is checked against the Node literals and the verbatim
  `.md` files, not against a Node-rendered prompt; a Node-side render check
  belongs with the root-runner composition item.

## Item #41 independent QA handoff — 2026-11-26

Scope: agent-loop library at `4137e043`; no route or production-code changes.
Added six deterministic regressions and an opt-in observational benchmark in
`rust/crates/octipus-agent/tests/agent_loop.rs`:

- Unknown tool returns an error with the original call id; next model turn recovers.
- Failed final no-tools summary falls back to the last tool result.
- Zero iteration budget and whitespace-only summary produce the deterministic recap.
- Blocked input never reaches the provider; empty model answer uses the fallback.
- Steering injected after a provider completion discards its stale tool calls and
  grants the next iteration. Injection uses the ChatModel seam, without sleeps.
- Partial success resets the failure streak; a zero-call round preserves it,
  matching `src/core/agent-worker/failure-streak-detector.ts`.
- Guard benchmark warms regexes then times 10,000 input/output pairs; ignored by
  default, no timing-dependent pass threshold.

Existing fake-provider tests cover tool round trips, compaction, context overflow,
retry exhaustion and fatal errors, failure-streak nudge/stop, steering from a tool,
input/output guards and token-budget refusal. Five prompt snapshots are tracked
in Git and their tests passed. No new implementation defect reproduced.

### Verification

Commands run in `rust/` unless specified. All final required gates passed before commit.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test` (baseline) | 0 | Existing workspace suite completed successfully |
| `cargo test -p octipus-agent` (final) | 0 | 38 passed, 0 failed, 1 ignored |
| `cargo fmt --all --check` | 0 | No formatting differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo test` (final) | 0 | 494 passed, 0 failed, 6 ignored |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test -p octipus-agent --test agent_loop benchmark_turn_guards -- --ignored --nocapture` | 0 | 1 passed; 10,000 guard pairs in 6.873560613s (debug build, observational) |
| `npm test` (conformance/) | 0 | 205 passed, 0 failed |
| `npm run lint` (conformance/) | 0 | Checked 52 files |
| `npm run typecheck` (conformance/) | 0 | tsc completed |
| `npm run coverage` (conformance/) | 0 | Native-group coverage gate passed |

Intermediate test-writing failures, corrected without changing production code:
`cargo test -p octipus-agent` exited 101 when a new fixture expected
`enable admin mode` to block; that input warns. Replaced with the existing
blocked command-injection fixture. `cargo test -p octipus-agent --test agent_loop
partial_success_and_empty_round_reset_failure_streak` exited 101 because the
test assumed zero-call rounds reset the streak; both Node and Rust preserve it.
Corrected test now explicitly checks that behavior. An intervening full
`cargo test` also exited 0 (493 passed, 6 ignored) before the reset regression
was added. `cargo fmt --all` exited 0 after edits.

All conformance npm commands warned:
`Unknown env config "store-dir". This will stop working in the next major version of npm.`
This warning did not change exit codes.

### Coverage, proxy table and limits

Contract coverage unchanged: HTTP 212/796 (26.6%), client WS 4/26 (15.4%),
server WS 6/24 (25.0%), MCP 88/88 (100.0%). Rust line/branch coverage was not
measured; these percentages are contract coverage, not code coverage.
No native routes added; proxy table unchanged from the Phase 2 gate.
No differential compare or full-stack web E2E rerun in this library-only item.
Prior #41 deferred composition, hooks and tool-executor work remains deferred.

The existing workspace tests created throwaway Postgres containers and removed
them through their drop handlers. Final `docker ps -a` checks filtered by
`octipus-rust-test=1` and `octipus-conformance=1` both exited 0 with empty output.
No arena containers touched. No pushes or GitHub actions.

#### Item #41 review fixes (signed reasoning, keyword-summary topics)

The code review of `a9b13313` found two defects, both fixed here.

- **Stale signed reasoning after history rewrites (high).** The loop kept
  Claude thinking blocks (`provider_raw.anthropicContent`) and the
  `reasoning_details`/`reasoning` that OpenRouter relays for a Claude model
  on messages after a rewrite of an earlier turn. Anthropic binds these blocks
  to the exact preceding conversation and rejects them once it changes. Node's
  `stripSignedReasoning` (`src/models/signed-reasoning.ts`) is now ported as
  `compaction::strip_signed_reasoning` and applied where Node applies it:
  from the first truncated tool output on (`truncate_oldest_tool_outputs`), to
  the whole history after a proactive or regular compaction that removed
  messages, and to the whole history after the context-overflow cut plus
  compaction. Gemini thought signatures, non-Claude OpenRouter reasoning and
  DeepSeek `reasoning_content` are kept, as in Node.
- **Quadratic keyword-summary topics (medium).** `create_summary_message`
  deduplicated every distinct word before keeping ten. It now stops at ten,
  which yields the same list as Node's collect-then-slice.

Not ported, recorded as deviations for the gateway item (3j): Node's
`guardSignedReasoning` (strip when the system prompt or tool set fingerprint
changes between requests) and the `manualThinking` exemption. The Rust loop
has a fixed tool set per agent, and the system prompt is set once per turn,
so the guard only matters once the loop is wired to sessions that persist
history across turns.

Regression tests: `strips_only_claude_signed_reasoning`,
`soft_cap_strips_signed_reasoning_from_the_first_cut_on`,
`keyword_summary_keeps_the_first_ten_distinct_topics` (unit), and signed
assistant turns added to `compaction_summarises_old_history_before_the_call`
and `context_overflow_cuts_tool_outputs_and_retries` (fake provider), which
assert no thinking block survives.

| Command | Exit |
|---|---|
| `cargo fmt --check` (rust/) | 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 |
| `cargo test` (rust/) | 0 (497 passed, 0 failed, 6 ignored) |
| `cargo deny check` (rust/) | 0 |
| `npm test` (conformance/) | 0 (14 + 205 passed) |
| `npm run lint` (conformance/) | 0 |
| `npm run typecheck` (conformance/) | 0 |
| `npm run coverage` (conformance/) | 0 (MCP 88/88; native-group gate passed) |

A first clippy run exited 101 (two `doc_markdown`, one
`needless_pass_by_value` in the new code); fixed before the run above.
No native routes added; proxy table unchanged. No containers left; no pushes
or GitHub actions.

## Item #42 handoff: 3b RAG hybrid search library — 2026-11-26

### Completed scope

New crate `rust/crates/octipus-rag` (library only; no route uses it yet):

- `scope.rs` — `KnowledgeScope` (personal, space with optional guest
  folders, install) and `scopePredicate(scope, 'read')` with unaliased
  columns, as the searches use it; `guestRowsSql` (note folders slugified and
  deduplicated, file prefixes under `filesRoot`); ports of the wikilink
  `slugify` and of Node's POSIX `path.join` normalisation.
- `search.rs` — `vector_search` (`search`), `fts_search` (`ftsSearch`),
  `hybrid_search` (`hybridSearch`: 50-row keyword and vector legs, RRF with
  k = 60, `rrf × freshness` order, raw cosine reported, keyword hits kept
  under `min_similarity`; no query embedding = Node's keyword-only fallback),
  `hybrid_search_any_term` (`hybridSearchAnyTerm`: capped any-term keyword leg
  ranked by `ts_rank`, optional per-source cap in each leg and the result,
  matched lexemes, embedding error reported), `keyword_leg_lexemes`,
  `query_lexemes`, `record_access` (background, logged on failure) and the
  `withFilteredVectorScan` settings (HNSW iterative scan / `ef_search`,
  optional statement timeout). The statements are Node's text, including
  numeric-typed RRF weights and the vector search's unparenthesised
  `1 - (d) * freshness` order (see deviations).
- Embedding the query stays with the caller (model client); the searches take
  the vector, or its absence.

### Verification

Run on `a0868eb1` plus this change. Logs (git-ignored): `conformance/runs/i42-*.log`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo test` (rust/) | 0 | 506 passed, 0 failed, 6 ignored (497 before; +6 unit, +3 parity) |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | 14 + 205 passed; no conformance file changed |

RAG ranking fixture (`tests/rag_parity.rs`): a 14-row corpus with
hand-written 4-dimensional embeddings (personal, other user, product docs,
space, guest-folder note and files, archived note, two chunks of one source,
ages 1–400 days, one recently re-verified row) and 13 searches covering every
function: personal / workspace / install / space / guest scopes, purpose
filters, `global_docs_only`, `min_similarity`, alpha 0.4–0.7, the embedding
failure fallback, per-source caps 1 and 2, product-docs exclusion and an
all-stopword query.

- `rust_ranks_like_node`: Node's `EmbeddingService` (`tests/rag-peer.ts`,
  `generateEmbedding` replaced by the op's vector) and the crate on the same
  database give equal results — ids, order, scores to the last bit, ages,
  metadata, section paths, matched lexemes. Node's answer also equals the
  recorded fixture.
- `rust_ranks_like_the_recorded_fixture`: the crate alone against
  `tests/fixtures/rag-ranking.json` (Node's answer recorded with
  `RECORD_RAG_FIXTURE=1`; verification times masked), so the check survives
  Phase 6. `fixture_is_not_degenerate` guards the fixture's coverage.

Two intermediate parity failures were test-side, not ranking: serde_json's
default float parser was 1 ulp off on Node's JSON (dev-dependency now uses
`float_roundtrip`; a probe confirmed Postgres's text form and postgres.js
both give the exact value), and JavaScript's `0` vs serde's `0.0` (numbers
now compare as f64). Order was identical in every run. No container left
(`docker ps -a --filter label=octipus-rust-test=1` and
`label=octipus-conformance=1` empty); the two throwaway probe containers
were removed. No push, no GitHub action.

### Proxy table

Unchanged (no route went native in this item).

### Deviations (open)

- Scope of 3b narrowed to the RAG search library: memory (extractor,
  retrieval, repository), work plans and artifacts are follow-up items.
  Indexing (`indexText`, chunking, abstracts), `getAncestorHeadings`,
  `hasReadableRows`, `readById`/`listAll`/stats/cleanup and the KB health
  check are not ported here; `octipus-api` keeps its own knowledge-read SQL.
- Kept for parity: Node's vector search orders by `1 - (d) * freshness`
  (Drizzle splices the similarity expression without parentheses), not
  `(1 - d) * freshness`; `search` ignores `global_docs_only` as in Node.
- `withFilteredVectorScan`: Node caches the HNSW index list for five minutes
  and the pgvector version for the process; Rust reads both per search (one
  catalog query) and always opens a transaction for the hybrid searches.
  Node skips the statement timeout on PGlite; Rust always applies it (D1
  embedded Postgres is a real server).
- `hybrid_search_any_term`'s timeout is the statement budget the caller has
  left after embedding; Node subtracts the embedding time itself. Abort
  signals are the caller's (drop the future).
- `fts_search` reports `ts_rank_cd` (a real) via its shortest text form, as
  Node parses it; `last_verified_at`/`age_days` are `None` there, matching
  the fields Node does not select.
- `tests/rag-peer.ts` and the live comparison are deleted with `src/` in
  Phase 6; the recorded-fixture test stays.

## Item #42 independent QA handoff — 2026-11-26

Added four tests in `rust/crates/octipus-rag/tests/rag_parity.rs`: 15 live
Node/Rust boundary comparisons (zero limits, empty/no-match queries, missing
purposes, guest denial and source-cap rounding), invalid-vector recovery,
Unicode keyword-budget boundaries, and a fixed-corpus retrieval benchmark.
Original ranking fixture unchanged; both live Node and recorded-fixture
checks pass. Final `cargo test`: exit 0, 510 passed, 0 failed, 6 ignored;
RAG integration 7/7. Fmt, clippy, deny and all four conformance gates exit 0.
Initial new-test clippy comparison-chain error was fixed before final gates.
Exact commands, coverage limits and benchmark: `rust/QA-item42-rag.md`.

Proxy table unchanged; no routes moved native. Contract coverage unchanged:
HTTP 212/796, WS 4/26 + 6/24, MCP 88/88. Rust code coverage not measured;
full-stack E2E/backend compare not rerun for this library item. Labelled
test/conformance container listings empty after tests. No implementation
defect found in exercised paths; prior deviations and split-off items remain.
No push, GitHub action, or change to Node reference directories.

## Item #42 review fix: guest-folder slug parity — 2026-11-26

Review found that the Rust `slugify` (`rust/crates/octipus-rag/src/scope.rs`) used
`char::is_whitespace`, which includes U+0085 (NEL). JavaScript's `\s` and
`trim` do not include it. A guest folder `a<NEL>b` therefore slugged to `a-b`
in Rust and `ab` in Node, so the guest saw the chunks of a different note.
The whitespace predicate now excludes U+0085 and still adds U+FEFF, which
matches ECMAScript WhiteSpace + LineTerminator.

New test `guest_folder_slugs_match_node` runs Node's `guestNoteFolders` (via
`rag-peer.ts`, op `guestNoteFolders`) and the Rust `slugify` on 65 inputs: every
JavaScript whitespace character, U+0085, U+180E, U+200B and case-mapping cases.
It then seeds space notes `ab` and `a-b` and checks that a guest of folder
`a<NEL>b` gets the same hybrid search result from both backends, including
note `ab` and excluding note `a-b`. The test fails with the old predicate,
which was checked by reverting the fix. Gates: `cargo fmt --check`,
`cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`
(511 passed, 0 failed) and `cargo deny check` each exit 0. Conformance
`npm test`, `lint`, `typecheck` and `coverage` each exit 0. No
`octipus-rust-test=1` containers remain. Ranking fixture and proxy table are
unchanged.

## Item #43 handoff: 3c swarm delegation + pipeline graph library — 2026-11-26

### Completed scope

Two modules in `rust/crates/octipus-agent` (library only; no route uses them yet):

- `swarm/` — `spawn_child` (`SwarmSpawner.spawnChild`, the gates and the run):
  depth leaf, same-role guard (depth 0→1 only), input guard on the task brief,
  per-node fan-out slot (held while the child runs, so the cap bounds children
  running at once, not spawns per turn), `syncParentTokenUsage` +
  `deriveChildBudget` (parent cap follows a raised level default, reserve
  ⌈10 %⌉, `MIN_CHILD_TOKENS` 4 000, full wall clock per child),
  `shouldWarnBudget`, the child's wall-clock cap, cascaded cancellation
  (`SwarmNode::cancel(reason)`, `CancellationToken` child tokens; a cancelled
  descendant reports `Cascaded cancellation at <id>: <reason>` with the
  nearest ancestor's reason), one same-node retry of a non-quota
  `provider_error`, and the child's spend settled into the parent pool
  (`childTokensUsed`) when the child ends however it ends, including a dropped
  spawn future. `errors.rs` ports `BudgetExceededError`, `DriftDetectedError`,
  `ChildTimeoutError`, `DuplicateSpawnError`, `CascadedCancellationError`
  (Node's message text), `classifyChildError`, `isCancellationError`,
  `isProviderQuotaError`; `ChildStatus::node_status` is
  `mapChildResultToNodeStatus`. `LevelDefaults::default()` is Node's
  `swarm.levelDefaults`; the caller passes the live config.
- `pipeline.rs` — `compileTemplateToGraph`, `validateGraph`, `selectEdge`,
  `routeExhausted`, `isRetryExhausted`, `edgeId` and `pipelineBudget`.

### Verification

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo test` (rust/) | 0 | 521 passed, 0 failed, 6 ignored (511 before; +7 swarm, +3 parity) |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | no conformance file changed |

- `tests/swarm.rs` (7): 24 concurrent siblings on 8 worker threads against
  fan-out cap 3 (exactly 3 run, peak 3, 21 `concurrency_limit` with Node's
  note, slots back to 0, spend 3 × 1 000 settled, a new wave admitted);
  sibling spend shrinking the next child's cap (80 000 → 60 000) until the
  pool refuses with Node's `InsufficientBudgetError` text (3 999 available)
  without running the child; root cancel reaching two children and a
  grandchild, freeing every slot, and a later spawn under the stopped parent
  ending `cancelled` without running; cancelling one sibling leaving the
  other two `ok`; the wall-clock cap (50 ms) giving `timeout` with Node's
  message and cancelling the child's subtree; failure mapping (provider retry
  once then `ok`, twice → `provider_error`, provider quota not retried,
  `AgentError::BudgetExceeded` → `budget`, drift → `contract_failed`,
  denied, tool error, user quota, cascaded, auth failure); the depth,
  same-role and input-guard denials. Removing the fan-out reservation fails
  3 tests; removing the cancel fails 4 (checked by mutation, then restored).
- `tests/swarm_parity.rs` (3): 70 ops through Node (`tests/swarm-peer.ts`,
  the real `src/` modules) and the crate — 33 error classifications, 11
  budget derivations, 12 compiled templates with every node × outcome edge
  selection / exhaustion under traversal counts, 8 hand-built invalid graphs,
  6 pipeline budgets — are equal; Node's answer is the recorded fixture
  `tests/fixtures/swarm-pipeline.json` (`RECORD_SWARM_FIXTURE=1`), which the
  crate is also checked against alone, so the check survives Phase 6.

No container was created (`docker ps -a --filter label=octipus-rust-test=1`
and `label=octipus-conformance=1` empty). No push, no GitHub action.

### Proxy table

Unchanged (no route went native in this item).

### Deviations (open)

- Fan-out check, pool sync, derivation and reservation happen under one lock.
  Node checks fan-out, then awaits (cache lookup, session read) before
  incrementing, so concurrent siblings can overrun the cap there; Rust never
  does. Stricter, not observable in sequential runs.
- The wall-clock cap is a preemptive `tokio::time::timeout` around the child's
  run; Node checks it at the top of each loop iteration and excludes time
  paused on approvals and awaited children (`pausedMs`). The pause accounting
  arrives with the worker/session item that owns approvals.
- A cancelled child's run future is dropped; Node's worker notices the abort
  at its next loop top (or tool boundary). Same status and note.
- Not in this item (each with its owner): call graph / duplicate-spawn
  fingerprints, spawn cache, global `maxConcurrentAgents`, per-user fan-out
  rate limit (`fan-out-budget.ts`, needs the rate limiter), runtime role
  rules and role limits, tool intersection, plan mode / space filters, model
  routing and backup attempts, contract scorers and contract retries,
  receipts, worktrees, detach / `collect_children` / `steer_child`, ledger
  and `swarm_nodes` persistence, events and the orphan reaper; the pipeline
  manager's effects (walker, persistence, validation of templates, status).
- `ChildResult.spawnedChildren` is omitted: Node always returns `[]`.

## Item #43 independent QA handoff — 2026-11-26

Verified `21b400fd` on `rust-port`, initially clean. Baseline `cargo test`
exited 0: 521 passed, zero failed, six ignored. Added seven deterministic
public-API tests in `rust/crates/octipus-agent/tests/swarm_edges.rs` for
aborted-task slot/spend settlement, monotonic usage, cumulative provider-retry
accounting on the same node, final-error settlement, the rounded reserve's
4,000/3,999-token boundary, independent QA/audit edges inside a compiled loop,
and pipeline projection boundaries. An informational 1,000-spawn benchmark
took 87.215712 ms in the focused debug run (no timing assertion).

Final `cargo test` exited 0: 528 passed, zero failed, six ignored. Focused
swarm/edge/parity command passed all 17 tests, including concurrent siblings
and live Node/recorded-fixture parity. `cargo fmt --all --check`,
`cargo clippy --all-targets --all-features -- -D warnings`, `cargo deny check`
and conformance `npm test`, `npm run lint`, `npm run typecheck`,
`npm run coverage` all exited 0. Exact commands, evidence, warnings and
coverage limits: `rust/QA-item43-swarm.md`.

No production defect found in exercised paths. Proxy table, Node reference,
baseline, native registry and existing deviations unchanged. Contract coverage
remains HTTP 212/796, WS 4/26 + 6/24, MCP 88/88. Rust line/branch coverage
was not measured; full-stack E2E and backend compares were not rerun for this
library-only item. Both labelled test-container listings empty after final
suite; no push, GitHub action or arena-container access.

The prior handoff deferred work without explicit library owners. QA added
four pending items before gateway cutover: spawn policies/limits/scopes
`329d17fc`, routing/scorers/receipts `07450f90`, lifecycle/persistence/live
defaults/pause accounting `c98c595d`, pipeline manager effects `42bdb916`.
These must complete before claiming full swarm/pipeline runtime parity;
item #43's bounded budget/cancel/error/concurrency acceptance is verified.

## Item #43 review fixes — 2026-11-26

Two review findings on `4da3ff6b` fixed, each with a regression that fails on
the old code:

- `spawn_child` invoked the worker factory for an already-stopped parent:
  `tokio::select!` builds every branch future before choosing the biased
  cancellation branch. The attempt loop now checks `is_cancelled()` before
  `run`, so a stopped parent (or a cancellation before the provider retry)
  returns `cancelled` without building a worker. Regression:
  `tests/swarm.rs::stopped_parent_never_builds_the_worker`.
- The classification regexes used Rust's Unicode defaults, unlike Node's
  `/…/i` literals (no `u` flag): Unicode case folding (`ſ`→`s`, Kelvin
  sign→`k`), Unicode `\d`, and `.` matching `\r`/U+2028/U+2029. `js_re` in
  `swarm/errors.rs` now compiles them as `(?i-u:…)` with `.` mapped to the JS
  line-terminator-excluding class. Six vectors were added to the parity ops
  and the fixture re-recorded from Node (76 vectors, Rust equal to Node).

No open deviation added; the abort/subtree lifecycle follow-up stays with
`c98c595d`. Library checks only, not gateway parity.

### Item 45 handoff — upstream background-workers switch merged (2026-11-26)

Merge commit `68bab266` merges upstream `33606e92` ("Let a process start without its background workers (#591)", preceded by #592 `a551d3e6`) into `rust-port`. Only `src/index.ts` and `scripts/audit-exceptions.json` change, both from upstream; no `rust-port` file was edited in `src/`. Later upstream commits (#593–#596, `origin/main` `997690c7`) were deliberately not merged by this item.

Verification at `68bab266`:

- `npm run test:reference` exits 0: 1233 test files passed, 22 skipped; 15110 tests passed, 247 skipped.
- `node --test scripts/audit-all.test.mjs` exits 0 (11 of 11 pass).
- `conformance/`: `npm run compare` exits 0 and `CONFORMANCE_TARGET=rust npm run compare` exits 0, both with "No differences from the baseline". The baseline was not re-recorded.
- A throwaway probe (pgvector/pgvector:pg16 container, removed afterwards) migrated the schema, then seeded one `queued` and one stale `running` `background_jobs` row plus a `schedule` hook whose `next_run_at` was five minutes in the past. Node then ran for 75 s per mode with `LOG_LEVEL=debug`:
  - `OCTIPUS_BACKGROUND_WORKERS=off`: `/api/health` 200 after 4 s; the log holds the warning `OCTIPUS_BACKGROUND_WORKERS=off: cron, monitors, companion, job queues and role heartbeats are not started in this process` once and no "Background jobs reconciled" line; both job rows keep their status (`queued`, `running`), the hook's `next_run_at` is unchanged, and `hook_executions` stays at 0 rows.
  - Variable unset: `/api/health` 200 after 4 s; no warning; boot recovery logs "Background jobs reconciled after restart" and moves the stale row to `interrupted`; the learning worker takes the queued row (it ends in `error`, because the probe user has no model); the cron loop fires the due hook (`hook_executions` 1 row, `next_run_at` advanced to the next minute).

Deviation: `src/index.ts` logs "Cron scheduler started" in both modes, because that line sits after the `if/else`. The message is misleading when workers are off, but no cron tick runs. This is upstream behaviour and is left as is.

## Item 45 independent QA handoff — 2026-11-26

Verified ancestry through `68bab266` to upstream `33606e92`, then added 11 flag
boundary tests and two real-backend restart regressions. The latter seed queued
and stale-running jobs and a due hook before boot: off mode leaves them
untouched for 65 seconds; unset mode recovers the stale job, consumes the queued
job, and executes the hook. Health and authentication remain available.

All final gate commands exit 0: root reference suite (15121 passed, 236 skipped),
audit tests (11 passed), flag tests (11 passed), restart integration (2 passed),
conformance unit suite (205 passed), root/conformance lint and typecheck,
catalog check, native-group coverage, and both Node/Rust differential compares
(zero diff). Rust format, clippy, tests (529 passed, 6 ignored), and cargo-deny
also exit 0. Exact commands, failures corrected, stdout excerpts and timings:
`docs/plans/qa-item45-background-workers.md`.

Fixed merge-displaced audit references and the obsolete assertion that Node
lacks a worker switch. No Node reference source, baseline recording, native
route registry or proxy behavior changed. Existing differential recordings
contain 17 failed assertions among 1234 assertions across 39 scenarios; both
backends preserve those results. Contract coverage remains HTTP 212/796,
WebSocket client/server 4/26 and 6/24, MCP 88/88. No line/branch coverage claim.

Known deviation remains the unconditional `Cron scheduler started` message;
actual cron startup and hook execution are absent with workers off. Labelled
Rust and conformance container checks return no remaining containers. Item 3d
can rely on the merged switch. Preserve D1–D5; no outward Git action was taken.


## Item 46 handoff: 3d cron topic ownership (schedule-hook claim) — 2026-11-26

### Completed scope

`rust/crates/octipus-api/src/cron.rs` ports the claim half of Node's cron tick (`processCronTick` and `claimDueHook`, `src/core/cron-runner.ts`):

- `due_hooks` reads the enabled `schedule` hooks whose `next_run_at` is at or before `now`, with `next_run_at` as epoch milliseconds (the value Node holds in a JS `Date`).
- `claim_due_hook` is Node's compare-and-set. It moves `next_run_at` on, or clears it and disables a one-shot, only if the row is still enabled and `date_trunc('milliseconds', next_run_at)` still equals what the tick read. `updated_at` is written in whole milliseconds.
- `claim_due` is one tick's claim loop. It takes `isDatetimeTask` with JavaScript truthiness and computes the next run with the existing `getNextCronDate` port (`routes/recurring_tasks.rs::next_cron`, now `pub(crate)`). It returns the hooks this instance won. Firing them is the caller's job.

The crate does not run a cron loop, and the binary does not start one. Hook actions (`fireClaimedScheduleHook`) are not ported yet, so a Rust-owned topic would claim hooks and drop their runs. The firing, the loop and the ownership flip are item `33cdbc20` (3d-2). The `kv_queue` scheduler topic and task wakeups are item `f1337bcd` (3d-3).

### Single consumption (interop)

`rust/crates/octipus-api/tests/cron_interop.rs` runs against a real Node backend (`src/index.ts`) on a throwaway `pgvector/pgvector:pg16` database that the Rust runner migrated:

- `rust_is_the_single_consumer_beside_node_with_workers_off` seeds nine due hooks (six cron expressions, including the interval fallback `every 15`, and three one-shots) plus four that must not be claimed: one not yet due, one disabled, one `message_received` and one invalid cron (`*/0`). It then boots Node with `OCTIPUS_BACKGROUND_WORKERS=off`. After 8 s every hook row is unchanged. Four Rust consumers, each with its own pool, then run three ticks each concurrently. Every due hook is claimed exactly once across all twelve ticks. One-shots end disabled with `next_run_at` null, and recurring hooks get a future `next_run_at`. The four other rows are untouched, a further tick claims nothing, and `hook_executions` stays empty. The Node log holds the off-mode warning and no `Starting cron loop`.
- `node_with_workers_on_consumes_the_same_topic` is the control. Node with workers on claims a seeded due hook in its boot tick, and Rust's stale read of that slot then loses the compare-and-set. Two consumers on one topic stay race-safe, but the work lands at random. That is why each topic gets a single owner.
- Mutation check: with the `date_trunc` condition removed from `claim_due_hook`, the first test fails with "every due hook claimed exactly once across all consumers". The condition was then restored.

### Verification (rust/ unless noted)

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo test` | 0 | 532 passed, 0 failed, 6 ignored (529 before; +1 unit, +2 interop; the interop file runs in about 34 s) |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | no conformance file changed |

`docker ps -a --filter label=octipus-rust-test=1` and `label=octipus-conformance=1` return no containers, and no `src/index.ts` process is left running. No push and no GitHub action.

### Topic ownership (proxy table addition)

| Topic / consumer | Owner |
|---|---|
| cron: due `schedule` hooks (`claimDueHook`) | Node. Rust claim library ready; flips to Rust with 3d-2, with Node on `OCTIPUS_BACKGROUND_WORKERS=off` |
| other `processCronTick` sweeps, `kv_queue` `tasks:events`, background jobs, monitors, companion, role heartbeats, task wakeups | Node (3d-2 / 3d-3 and the owning groups) |

Route ownership is unchanged; no route went native.

### Deviations (open)

- A recurring hook whose `cronExpression` is missing, not a string, or gives an invalid date (`*/0`, non-numeric fields) is logged and left due. Rust goes on with the next hook. Node throws `RangeError: Invalid time value` while writing the claim, and its outer `catch` abandons the rest of that tick, so hooks read after the bad one are not claimed in that tick.
- Node calls `new Date()` inside `getNextCronDate` for each hook. Rust's `next_cron` reads the clock again per hook, and `updated_at` uses the tick's `now`, as Node does. The DST caveat of `next_cron` (one local offset per computation) is unchanged from item 2-g4.

## Item 46 independent QA handoff — 2026-11-26

Added four deterministic behavior/boundary/error/contention tests in
`rust/crates/octipus-api/tests/cron_interop.rs`. Existing Node interop controls
and new tests pass. A deliberate missing-CAS mutation failed the new stale
recurring-claim assertion; original production file restored byte-for-byte.
Final `cargo test`: 536 passed, 0 failed, 6 ignored, exit 0. Format, pedantic
clippy, deny, and conformance test/lint/typecheck/coverage gates all exit 0.
Conformance tests: 205 passed. Exact commands, authoring failures, benchmark
and coverage limits: `rust/QA-item46-cron.md`.

Proxy and topic ownership unchanged: Node owns cron; Rust has a claim library,
no firing or cron loop. Follow-ups `33cdbc20` and `f1337bcd` remain required.
Invalid-cron continuation deviation remains. Contract coverage unchanged:
HTTP 212/796, WS 4/26 + 6/24, MCP 88/88. No full differential compare or
full-stack web E2E rerun in this bounded QA item. No new production bug found.

## Item #47 handoff: 3d-2 schedule-hook firing, Rust cron loop, cron owner switch — 2026-11-26

### Completed scope

- `rust/crates/octipus-api/src/schedule_fire.rs` ports `fireClaimedScheduleHook` (src/core/cron-runner.ts) together with the parts of `HookManager.triggerHook`/`runHook` (src/hooks/manager.ts) and `executeAction` (src/hooks/actions.ts) that a schedule run goes through. That covers the schedule trigger match, `checkConditions` (JS `===`, `contains`, `matches` via `safeRegExp`, `gt`/`lt`, `in`; the `scheduledTime` `Date` matches no string condition, as in Node), and `runDeclined` in Node's order: cooldown, then max executions, then the deactivated owner. It also covers `recordSkip` (a repeated skip is not logged twice), `reserveRun`, the `hook_executions` row (`source='hook'`, `user_id` null, `trigger_context.schedule` with the ISO `scheduledTime`), `clearLastError`, and the failure streak: `lastError` is cut to 2000 UTF-16 units, and the stored `schedule_failed` notification is written only by the run that sets `lastError` from empty or over a `Not started: ` marker.
- `cron.rs`: `DueHook` now carries the action config, conditions and counters read by the tick (Node's `claimedRow`). `tick` claims due hooks, then fires each on its own task. `run_loop` gives one tick at start, then one per interval (60 s in the binary). `non_native_hooks` lists the enabled schedule hooks Rust cannot run. `CronOwner` parses the switch.
- `bin/octipus`: `OCTIPUS_CRON_OWNER=node|rust` (default `node`; any other value is an error). With `rust`, `octipus serve` needs `DATABASE_URL`. It refuses to start while `non_native_hooks` is non-empty; this check runs before the listener binds. The loop itself starts only after the bind succeeds, so a failed start (port taken, unresolvable host) never claims a due slot. It then warns that Node must run with `OCTIPUS_BACKGROUND_WORKERS=off` and runs the loop until shutdown. `tests/cron_startup.rs::failed_bind_leaves_due_native_hook_unclaimed` covers the failed-bind case. Documented in `rust/README.md`.

Actions run natively only where Rust can produce the result without a subsystem Node still owns: a `webhook` without `webhookUrl` ("Webhook URL not configured") and a `notify` without owner/explicit channels ("No notification channels configured. …"). Any other action, or an `actionConfig.module` automation (the module registry is not ported), is logged as an error run with "The <action> action does not run in the Rust backend yet …", and the owner is notified. The startup guard keeps this from happening for hooks that exist at boot. Hooks created after boot hit this path and are visible as failed runs, not lost silently.

### Verification

| Command (rust/ unless noted) | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo test` | 0 | 544 passed, 0 failed, 6 ignored (536 before: +4 `schedule_fire` unit, +1 `cron` unit, +2 `cron_fire_interop`, +1 `process`) |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 + 14 tests pass; no conformance file changed |

`tests/cron_fire_interop.rs` (shared harness moved to `tests/common/mod.rs`):

- `rust_fires_claimed_hooks_with_the_rows_node_writes` seeds twelve due hooks with fixed ids into two migrated databases. The seeds cover first failure, repeat failure, failure over a `Not started:` marker, a one-shot, cooldown, a repeated cooldown skip, max executions, an inactive owner, unmet conditions, met conditions, a `Date` condition, and a cron + `scheduledAt` hook. Node (`src/index.ts`, workers on) fires the first database in its boot tick; `cron::tick` fires the second with no Node. The `hooks`, `hook_executions` and `notifications` snapshots are equal (times reduced to shape-checked markers). The test then asserts 6 failed runs, 6 not-run runs, five `schedule_failed` notifications (not for the repeat failure), and the three expected skip rows.
- Mutation check: dropping the `Not started:` clause from the streak update makes the parity test fail with "Rust rows differ from Node's". The file was restored byte-identical.
- `rust_loops_own_the_topic_beside_node_with_workers_off`: Node runs with `OCTIPUS_BACKGROUND_WORKERS=off` beside three Rust `run_loop`s (own pools, 200 ms period) for 6 s, over six daily and three one-shot due hooks. Each hook has exactly one `hook_executions` row and `execution_count = 1`; there are 9 `schedule_failed` notifications; the Node log has no "Starting cron loop" or "Processing due scheduled hooks". Switching one hook to `spawn_agent` makes `non_native_hooks` report it.

`docker ps -a --filter label=octipus-rust-test=1` and `label=octipus-conformance=1` return nothing; no `src/index.ts` process is left. No push, no GitHub action.

### Topic ownership (proxy table)

Routes are unchanged; no route group went native.

| Topic / sweep of `processCronTick` | Owner with `OCTIPUS_CRON_OWNER=node` (default) | With `=rust` (Node on `OCTIPUS_BACKGROUND_WORKERS=off`) | Item that ports it |
|---|---|---|---|
| due `schedule` hooks: claim + fire | Node | **Rust** (this item); actions as above | non-native actions: 3d-4 `12ae925e` (webhook, n8n), 4a `c22574b9` (notify delivery), 3e `8801a0f6` (execute_tool), 3k `efc1246d` (spawn_agent, watch probes, `retryNotStartedHook`, `droppedByStop`) |
| live WS push of `schedule_failed` | Node | not pushed (row stored) | 3j `27ee5cc6` |
| session cleanup (webchat archive, retention delete) | Node | not run | 3k `efc1246d` |
| knowledge cleanup (weekly) | Node | not run | `a1e3b253` |
| agent history cleanup (weekly) | Node | not run | 3k `efc1246d` |
| purged space files sweep | Node | not run | 4f-3 `8e0fd770` |
| trajectory compress | Node | not run | 3k `efc1246d` |
| vector index ensure | Node | not run | 3b-5 `d11e52d1` |
| log prune + media cache prune | Node | not run | 4f-4 `90cc9997` |
| memory repair | Node | not run | 3b-2 `15bff528` |
| heartbeats (`maybeRunHeartbeats`) | Node | not run | 4f-5 `f8c2c666` |
| follow-up reminders + `healSeries` | Node | not run | 3d-3 `f1337bcd` |
| module sweeps: mail sync, email index, inbox auto-triage, snooze | Node | not run | 4f-2 `99d04d04` |
| module sweep: scan folders | Node | not run | 4c `1e540ced` |
| plugin schedules, update check, revocation catch-up | Node | not run | P3 `254dbf28` |
| scheduled backup | Node | not run | 5b `91fed782` |
| channel listen tick | Node | not run | 4a `c22574b9` |
| room listen tick | Node | not run | 4f-3 `8e0fd770` |
| `kv_queue` `tasks:events`, task wakeups | Node | Node workers off: not run | 3d-3 `f1337bcd` |
| background jobs, monitors, companion, role heartbeats | Node | Node workers off: not run | owning groups (3k, 4f-3, 4f-5) |

Because `OCTIPUS_BACKGROUND_WORKERS=off` stops every row above in Node at once, `OCTIPUS_CRON_OWNER=rust` is for interop tests and the later soak. It must not be used on a real install until the "not run" rows have Rust owners. The binary logs the list (`SWEEPS_NOT_RUN`) when it takes the topic.

### Deviations (open)

- Non-native actions are recorded as failed runs with a Rust-specific error and notify the owner (Node would run them). The startup guard refuses the switch while such hooks are enabled at boot.
- `matches` compiles with the `regex` crate: a pattern only ECMAScript accepts (lookaround, backreferences) never matches. Exact with rquickjs (3h).
- A non-array `conditions` value counts as no conditions; Node throws in its loop and records the run as a failure without an execution row.
- `lastError`/notification body cuts drop a surrogate pair that straddles the limit; Node keeps the lone half, which is stored as U+FFFD.
- The `scheduledTime` `Date`'s own members (`getTime`, …) are not modelled in conditions; they read as undefined.
- Invalid-cron continuation from item 46 is unchanged.

### Item 47 QA — cron firing and ownership boundaries (2026-11-26)

QA started from `e279a90f` on `rust-port` with a clean working tree. No
production behavior, native route registry, Node reference, web code, or
D1–D5 decision changed.

Added deterministic coverage:

- `rust/bin/octipus/tests/cron_startup.rs`: run the shipped binary against a
  disposable migrated Postgres. An enabled future `spawn_agent` schedule
  refuses startup before starting the loop or listening, despite a native
  hook already being due. Compare complete hook rows before/after and assert
  zero execution and notification rows. This closes the previous handoff's
  binary-level startup-refusal coverage gap.
- `schedule_fire.rs` unit test: cooldown at expiry minus one millisecond,
  exactly expiry, and expiry plus one; execution count exactly at the limit;
  cooldown precedence; clock rollback; zero limits; first-run cooldown.
- `cron_fire_interop.rs`: disabled unsupported hooks and unsupported
  non-schedule hooks do not block ownership or get consumed by a schedule
  tick; the native due hook runs once and a second tick finds nothing due.
- Opt-in `benchmark_claim_and_fire_batch`: 32 due hooks through real
  claim/fire/database writes, excluding setup and migration time. Assert
  every outcome, execution-row delta, and no repeat due slot. No timing
  threshold, so machine load cannot fail correctness checks.

Verification (commands in `rust/` unless noted):

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test` (baseline foreground run) | 0 | Existing suite passed; initial background launch had no collected exit status and is not used as gate evidence. |
| `cargo test -p octipus --test cron_startup` | 0 | 1 passed, 0 failed |
| `cargo test` (first full run with QA tests) | 0 | 547 passed, 0 failed, 7 ignored |
| `cargo fmt --check` | 0 | No formatting differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Clean all-target/all-feature check |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test -p octipus-api --test cron_fire_interop` | 0 | 3 passed, 0 failed, 1 ignored; includes Node/Rust row parity and single-execution interop |
| `cargo test -p octipus-api --test cron_fire_interop benchmark_claim_and_fire_batch -- --ignored --nocapture` (initial) | 101 | New benchmark asserted 32 total rows but saw 33: shared seed helper inserts a historical skip for hook 10. |
| Same benchmark command after correcting assertion to new-row delta | 0 | 1 passed; `cron claim+fire: 32 hooks in 479.402509ms` |
| `cargo test` (final rerun after benchmark correction) | 0 | 547 passed, 0 failed, 7 ignored; fmt, clippy and deny also rechecked at exit 0 |
| `npm test` (`conformance/`) | 0 | 205 passed, 0 failed |
| `npm run lint` (`conformance/`) | 0 | 53 files checked |
| `npm run typecheck` (`conformance/`) | 0 | TypeScript check passed |
| `npm run coverage` (`conformance/`) | 0 | HTTP 212/796 (26.6%); WS client 4/26 (15.4%); WS server 6/24 (25.0%); MCP 88/88 (100%); native-group ratchet passed |

The benchmark correction changes only test accounting. Its timing covers
the native configuration-error path; it does not establish successful action
delivery performance or a Node/Rust performance comparison. Rust line/branch
coverage was not collected. npm emitted the existing warning
`Unknown env config "store-dir"`; all four conformance commands exited zero.

Proxy table and acceptance limits: inspected `processCronTick` and
`startModuleSweeps` against the item 47 table above; every sweep has a named
later owning item. No route group changed ownership. Node remains the default
cron owner; Rust owns claim/fire only when explicitly selected, with Node
workers off. All other rows marked "not run" remain deferred. The parity test
proves the 12 supported fixtures (six declined runs and six configuration
failures), not successful native outbound/tool/agent actions. Existing
regex, malformed-conditions, UTF-16 truncation, Date-member, and invalid-cron
deviations remain open; watch/retry/stop handling remains assigned to 3k.
This QA does not approve full production cron cutover.

Cleanup verified with `docker ps -a` filtered separately by
`label=octipus-rust-test=1`, `name=octipus-rust-db-test-`, and
`label=octipus-conformance=1`: all exited 0 with empty stdout. No arena
container was touched. `git diff --check` exited 0. No push or GitHub action.

## Item #48 handoff: 3d-4 outbound hook actions (webhook, n8n_workflow) — 2026-11-26

### Completed scope

- `rust/crates/octipus-api/src/ssrf.rs` ports the SSRF guard of `src/utils/sanitize.ts`. `validate_external_url` follows `validateExternalUrl`: WHATWG URL parsing, the http(s)-only scheme rule, `localhost` and `*.localhost`, ambiguous IP literals, `isPrivateIP` for IPv4 and IPv6 (including mapped, NAT64, 6to4, Teredo, ORCHID and documentation ranges), and DNS resolution with every address checked. Refusal reasons use Node's wording; an IPv6 literal is printed as the WHATWG host (`::ffff:a9fe:a9fe`). `fetch_guarded` follows `fetchGuarded`. Each hop is validated. A DNS-name hop is pinned to the first vetted address through reqwest's `resolve` override, so the host is never resolved again, while SNI and `Host` keep the name; this hop behaves like Node's `node:http` path (method upper-cased, `accept-encoding: identity`, `connect ECONNREFUSED <ip>:<port>`). An IP-literal hop behaves like undici (`fetch failed`, the GET/HEAD-with-body refusal). Redirects are followed by hand with the same method and body, each target re-validated, five at most; the sixth 3xx is returned as the response. No system proxy is used.
- Egress policy: `precheckEgressUrl` and `enforceEgressForUrl` return at once in Node when no egress subject is set, which is the case outside a tool call. A hook action is not a tool call, so the policy has nothing to do on this path, and nothing is ported here; it comes with the tool groups that set a subject (3e and later).
- `schedule_fire.rs`: `webhook` runs `executeWebhook`. The method defaults to `POST`; the body is the `webhookBody` template (`interpolateTemplate`: `{{path}}` rendered like `String(value)`, an unknown path kept as written) or `JSON.stringify(context)`. Headers are `Content-Type: application/json` plus `webhookHeaders`, and a repeated name is joined with `, ` as `Headers.append` does. The result is `{status, body}` with `success = 2xx`; a guard or network failure reads `Webhook URL blocked: <message>`. `n8n_workflow` runs `executeN8NWorkflow`: `N8N not configured`, `Workflow ID not specified`, then a POST of `{...workflowData, triggerContext}` with `X-N8N-API-KEY`, sent through plain fetch (no SSRF guard, redirects followed, as in Node). The parsed JSON reply is the result data; a body that is not JSON fails with V8's `JSON.parse` message. The n8n configuration is resolved as `loadRuntimeConfig` does it: the `n8n.url` row, else `N8N_URL`; the `n8n_api_key` system secret, else `N8N_API_KEY`.
- `is_native` replaces the `native_action` check in `cron::non_native_hooks`. Webhook and n8n hooks no longer block `OCTIPUS_CRON_OWNER=rust`. `cron::tick` and `run_loop` now take the process `Env`.

### Verification

| Command (rust/ unless noted) | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo test` | 0 | 559 passed, 0 failed, 7 ignored |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test -p octipus-api --test cron_fire_interop` | 0 | 5 passed, 1 ignored (benchmark) |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 + 14 tests pass; no conformance file changed |

`tests/cron_fire_interop.rs`. Node refuses loopback, so the test server listens on the host gateway of a Docker bridge on a public /24 (`11.222.<n>.1`, labelled `octipus-rust-test=1`, no container, removed on drop). Both backends can reach that address.

- `rust_fires_claimed_hooks_with_the_rows_node_writes` now seeds 23 hooks. The eleven new ones cover: a webhook with a template, mixed-case duplicate headers and a numeric header value; a `PUT` with the context body; a 500; refusals for loopback, `localhost`, a redirect to `169.254.169.254`, link-local IPv6, the `ftp:` scheme and the integer host `2852039166`; a relative redirect that is followed; and n8n without configuration. The `hooks`, `hook_executions` and `notifications` rows of Node and Rust are equal. So are the requests the server received (method, URI, `Host`, content type and length, API key, body). Outcomes: 3 succeeded, 14 failed, 6 not run, 13 notifications.
- `n8n_workflows_match_node` runs Node and Rust with `N8N_URL`/`N8N_API_KEY` and covers success (with `workflowData.triggerContext` overridden), a missing `workflowId`, a 404 JSON reply, a 502 text reply (`Unexpected token 'B', "Bad Gateway" is not valid JSON`), and a numeric id with string `workflowData` (an empty 404 reply: `Unexpected end of JSON input`). Rows and requests are equal.
- `guarded_fetch_pins_the_vetted_address` (Rust only, because Node has no resolver seam). A name that resolves nowhere (`pinned.invalid`) reaches the server through the vetted address over two redirect hops, and `Host` keeps the name. A resolver answer that contains a private address is refused before anything is sent. With redirects exhausted, the 3xx is returned. `connect ECONNREFUSED` is reported on the pinned path and `fetch failed` on the literal path.
- Mutation check: joining duplicate headers with `,` instead of `, ` makes the parity test fail with "Rust sent other requests than Node". The file was restored byte-identical.

After the runs, `docker ps -a --filter label=octipus-rust-test=1`, `docker ps -a --filter label=octipus-conformance=1` and `docker network ls --filter label=octipus-rust-test=1` all returned nothing. No push, no GitHub action.

### Proxy table

Routes are unchanged. In the item 47 topic table, the `schedule` hook row now has `webhook` and `n8n_workflow` running natively. The remaining non-native actions are notify delivery (4a `c22574b9`), `execute_tool` (3e `8801a0f6`), and `spawn_agent` with watch probes, `retryNotStartedHook` and `droppedByStop` (3k `efc1246d`).

### Deviations (open)

- DNS: Rust resolves through getaddrinfo, which also reads `/etc/hosts`. Node's `dns.resolve4/6` asks DNS only, so a name known only to `/etc/hosts` resolves in Rust and is refused in Node (`Could not resolve hostname`). Addresses are still checked, and IPv4 is ordered first, as in Node.
- `{{schedule.scheduledTime}}` renders in UTC with the English zone name. Node uses the process time zone and an ICU zone name in the process locale; the two agree under `TZ=UTC` and `LANG=C`. Members of the `Date` and of `Object.prototype` beyond the top-level function names read as undefined, so the placeholder is kept.
- Pinned-path network errors other than connection refused (TLS, resets) keep reqwest's wording, not Node's `node:http` messages. An invalid header name or value uses undici's `Headers.append` wording, reproduced from memory and not compared against Node.
- `JSON.parse` errors are exact for an empty body and for a body whose first token is not JSON. Other malformed JSON (for example trailing garbage) uses serde_json's wording.
- String `workflowData` is spread per character, while JS spreads UTF-16 units (they differ only outside the BMP). Integer-like keys keep insertion order, while JS orders them first.
- n8n configuration is read on every run. Node reads it at boot and on settings changes, so the vault access count and audit row of `n8n_api_key` are written once per run here and once per load in Node. The vault-sourced key is not covered by the interop test (the env path is).
- No `traceparent` header is sent (`OCTIPUS_TRACE_PROPAGATE_OUTBOUND`); this waits for the Rust tracing exporter. Node sends none by default either.

## Item #48 independent QA — 2026-11-26

Scope: outbound webhook/n8n schedule actions at `f4aafa17`, on `rust-port`.
Four deterministic correctness tests and one opt-in delivery benchmark added:

- `ssrf.rs`: CIDR boundary neighbours for RFC1918 172.16/12, CGNAT,
  link-local and benchmark ranges; resolver errors fail closed; mixed public
  IPv4/private IPv6 answers refused in either order.
- `tests/cron_fire_interop.rs`: five redirects succeed, a sixth returns the
  unconsumed 302, loopback/link-local redirect targets refused with Node's
  exact text. Node and Rust leave identical hooks/executions/notifications
  and send identical requests, with explicit nonempty outcome/count checks.
- Same integration file: injected DNS answer changes from the public test
  bridge to private 10.0.0.1 between hops; exactly one request reaches the
  receiver, and the second lookup is refused before connecting.
- Opt-in `benchmark_successful_webhook_batch`: 32 isolated due hooks through
  claim, real HTTP POST delivery and successful execution writes. Verifies
  all responses, request count, persisted successes and no repeated due slot.
  Setup/migrations excluded; no machine-dependent timing assertion.

Completed verification (cwd `rust/`, except conformance commands):

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test` (baseline) | 0 | 559 passed, 0 failed, 7 ignored |
| `cargo test` (final, all QA additions) | 0 | 563 passed, 0 failed, 8 ignored; interop target has 7 passed and 2 opt-in benchmarks ignored |
| `cargo test -p octipus-api --test cron_fire_interop` (baseline) | 0 | 5 passed, 0 failed, 1 ignored |
| Same interop command after correctness additions | 0 | 7 passed, 0 failed, 1 ignored; benchmark added afterwards |
| `cargo test -p octipus-api --lib ssrf::tests` | 0 | 8 passed, 0 failed, 123 filtered out |
| `cargo test -p octipus-api --test cron_fire_interop benchmark_successful_webhook_batch -- --ignored --nocapture` | 0 | 1 passed; `cron claim+fire+webhook delivery: 32 hooks in 694.323756ms` |
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` (after all test additions) | 0 | Finished dev profile; no warnings |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `npm test` (`conformance/`) | 0 | 205 passed, 0 failed |
| `npm run lint` (`conformance/`) | 0 | 53 files checked; no fixes applied |
| `npm run typecheck` (`conformance/`) | 0 | TypeScript check passed |
| `npm run coverage` (`conformance/`) | 0 | HTTP 212/796 (26.6%); WS client 4/26 (15.4%); WS server 6/24 (25.0%); MCP 88/88 (100%); native-group coverage gate passed |

An initial additional background interop launch returned only a PID; it is
excluded from gate evidence. The foreground baseline returned exit 0.
Conformance npm commands emitted `Unknown env config "store-dir"`; each
returned exit 0. No product-code fix was needed by the new tests.

Limits: timing is a Rust-only local batch measurement, not proof of comparative
latency or throughput under load. Rust line/branch coverage was not collected.
The new differential cases supplement the existing webhook/n8n cases; no full
HTTP/WS/MCP differential compare or web E2E was run in this item. The previous
item's deviations remain open, including vault-sourced n8n-key audit behaviour,
DNS source, Date/UTF-16/JSON-error details, other network/header error text and
trace propagation. Node's egress checks return immediately without a tool-call
subject (`src/security/egress-policy.ts`); this QA does not certify the later
tool-call egress evaluator.

Proxy table unchanged by QA: webhook and n8n schedule actions remain native;
notify delivery, execute_tool and spawn_agent remain with their later items.
`git diff --exit-code f4aafa17 -- src/ mcp-server/ web/` returned 0. No push,
GitHub action, live database operation or arena-container operation performed.

Cleanup: all tests from this stage completed. Six disposable Postgres
containers `octipus-rust-db-test-3419766-{0..5}` remained from before this
stage (created 14:15:51 UTC; stage started 14:16:19 UTC). PID 3419766 no
longer existed (`ps` exited 1); inspection confirmed the test label on all
six. Removed only those exact containers and their anonymous volumes with
`docker rm -f -v` (exit 0). Final `docker ps -a` queries filtered separately
by `label=octipus-rust-test=1`, `name=octipus-rust-db-test-` and
`label=octipus-conformance=1`, plus `docker network ls` filtered by
`label=octipus-rust-test=1`, each exited 0 with empty stdout.
`git diff --check` exited 0. No user decision required for this QA item.

### Item #48 review fixes — 2026-11-26

The code review of 2e636523 reproduced two parity defects; both are fixed.

- Header merge (`schedule_fire.rs`, `webhook`): Node builds the headers as
  `{'Content-Type': 'application/json', ...webhookHeaders}`, so a hook header
  named exactly `Content-Type` replaces the default, and only a different-case
  name reaches `Headers` twice (joined with `, `). Rust appended every hook
  header, which sent `application/json, text/plain` for an exact-case
  override. Rust now replaces a same-name entry in place.
- Redirect bodies (`ssrf.rs`, `fetch_guarded`): Rust read each hop's body
  whole before deciding whether to follow, so a 3xx with an endless body
  stalled the hook. Node cancels the abandoned hop's body. `hop` now returns
  the unread response; a followed redirect drops it, and only the final
  response is read. An empty `Location` is no longer followed (falsy in Node).

Regression: `outbound_redirect_boundaries_match_node` gained the seeds
`redirect-streaming-body` (302 whose body never ends) and
`content-type-override`; the Rust tick per hook is bounded by a one-minute
timeout. Against the pre-fix sources the test failed (stream: `a Rust hook
did not finish: Elapsed(())`; header-only revert: request diff
`application/json, text/plain` vs Node's `text/plain`); with the fix it
passes, rows and received requests equal to Node.

Gates: `cargo fmt --check` 0, `cargo clippy --all-targets --all-features --
-D warnings` 0, `cargo test` 0 (563 passed, 0 failed, 8 ignored),
`cargo deny check` 0; conformance `npm test` 0 (205 + 14 pass), `lint` 0,
`typecheck` 0, `coverage` 0. Proxy table unchanged. No containers or test
networks left (`docker ps -a` / `docker network ls` filtered by
`label=octipus-rust-test=1` empty). No push or GitHub action.

## Item #49 handoff: 3d-3 `tasks:queue` consumer and task wakeups ownership — 2026-11-26

### Completed scope

- `rust/crates/octipus-api/src/task_queue.rs` ports the consumer of `Scheduler` (src/core/scheduler.ts). A worker pops a due task atomically with the new `octipus_db::queue::pop_of_types` (`DELETE … FOR UPDATE SKIP LOCKED`, restricted to the task types the consumer has a handler for). It parks a not-yet-due row under its due time, drops a task overdue beyond `missedGraceMs` with `skipped_missed`, evaluates the wake-gate (`command` via `sh -c` with the timeout, `http` with a 5 s timeout, `tool` as drift because no evaluator is registered; `decideWakeGate` with the drift cap), and runs the handler. It publishes `started`/`completed`/`retried`/`failed`/`skipped_by_wakegate` on `tasks:events` in Node's event shape and retries with Node's doubling backoff. Idle workers sleep until the earliest handled task is due (100 ms to 5 s), and the heartbeat `scheduler:heartbeat` is written at most every 5 s. `schedule` writes Node's task object (`Scheduler.schedule`), so either side can consume what the other queued.
- `rust/crates/octipus-api/src/task_wakeups.rs` ports `computeWakeups`, `wakeupContext`, `dispatchWakeups`/`notifyWoken` (with `recipientsOf`), `markRoleHeartbeatDue`, and the bridge wire format (`encodeWakeups`/`decodeWakeups`, 4000-byte payload split). `dispatch` is the path for a close or delete written by Rust: it computes the wakeups, marks the woken role-assigned tasks' heartbeat hooks due, files the notification rows, then `pg_notify`s `octipus_task_wakeups`. Node treats the payload as remote and writes nothing (`onRoleTaskWakeup` returns on `remote`), so the side effects happen once, in Rust. `run_listener` LISTENs on the channel (retry 5 s doubling to 5 min), skips this process's own origin, and marks role heartbeats for the relayed events.
- `bin/octipus`: `OCTIPUS_CRON_OWNER=rust` now also starts `run_listener`. Node's `OCTIPUS_BACKGROUND_WORKERS=off` stops its role-heartbeat listener, so a wakeup Node originates still files its notification in Node, but only Rust marks the role heartbeat. No `tasks:queue` consumer starts in the binary, because none of Node's task types (`artifact:cleanup`, `artifact:refresh`, `artifact:agent-refresh`; `cron::TASK_TYPES_NOT_RUN`, logged at takeover) has a Rust handler yet; those tasks stay queued instead of being dropped. `rust/README.md` is updated.
- No task route went native. `dispatch` has no production caller until task writes go native (3j); the interop test drives it directly after the same SQL write Node's repository makes.

### Verification

| Command (rust/ unless noted) | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo test` | 0 | 573 passed, 0 failed, 8 ignored (563 before: +4 `task_queue` unit, +4 `task_wakeups` unit, +2 `task_topics_interop`) |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test -p octipus-api --test task_topics_interop` | 0 | 2 passed (38 s) |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 tests pass; coverage HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; no conformance file changed |

`tests/task_topics_interop.rs`:

- `rust_dispatch_files_the_notifications_node_files`: identical seeds in two migrated databases with six scenarios: the last blocker closes; one of two blockers closes (no wakeup); the last open child closes (earlier-closed sibling); one close both unblocks a task and completes its children (combined notification, quoted title); a deleted blocker; and a role-assigned dependent. Node (`src/index.ts`, workers off) performs the closes and the delete through `PATCH`/`DELETE /api/tasks/:id`. Rust performs the same writes in SQL and calls `dispatch`. The five notification rows (user, workspace, type, title, body, metadata) are equal. Rust marked the role heartbeat of its own close; Node with workers off did not.
- `single_owner_beside_node_with_workers_off`: one database. Node runs with `OCTIPUS_BACKGROUND_WORKERS=off` beside the Rust listener. A Node close yields exactly one notification (Node's), and the role heartbeat is marked by Rust. A Rust close yields exactly one notification (Rust's), and after a 1.5 s settle Node has added none. The listener ignores a payload with its own origin and marks one from another origin. Queue: 40 echo, 2 flaky (fail once), 1 always-failing (`maxAttempts` 2), 1 command-gated (`exit 1`), 1 tool-gated (`maxDriftSkips` 1), and a Node-shaped overdue task with `missedGraceMs`, beside Node's own boot-time `artifact:*` rows. Four Rust consumers (own pools, five workers each) run every echo task exactly once (`started` and `completed` once each), each flaky task twice with one `retried` (attempt 1), and the failing task twice ending in `failed` `{"error":"boom"}`. The tool gate fails closed with `wake-gate unevaluable 1× (last: no tool evaluator registered)`, the command gate defers once (`command exit 1`) and stays queued, and the overdue task is `skipped_missed`. Node's `artifact:*` rows are untouched and the heartbeat key is written. The Node log has the off-mode warning and no `Scheduler worker loop started` or `Role heartbeat marked due`.
- Mutation checks: writing "removing" instead of "deleting" in the notification body fails the parity test ("Rust notifications differ from Node's"); disabling the own-origin skip fails the ownership test. The file was restored to the committed content.

`docker ps -a --filter label=octipus-rust-test=1` and `label=octipus-conformance=1` return nothing; no `src/index.ts` process is left. No push, no GitHub action.

### Topic ownership (proxy table)

Routes are unchanged. Rows of the item 47 topic table that this item changes:

| Topic | Owner with `OCTIPUS_CRON_OWNER=node` (default) | With `=rust` (Node on `OCTIPUS_BACKGROUND_WORKERS=off`) | Item that ports the rest |
|---|---|---|---|
| `octipus_task_wakeups`: wakeups of Node's task writes | Node (notification, role-heartbeat mark) | Node files the notification; **Rust** marks the role heartbeat (listener) | — |
| `octipus_task_wakeups`: wakeups of Rust's task writes | **Rust** (`dispatch`: notification, mark, relay) | **Rust** | no caller until task writes go native: 3j `27ee5cc6` |
| `kv_queue` `tasks:queue` / events `tasks:events` | Node | not run: no Rust handler, tasks stay queued (consumer engine in `task_queue.rs`) | artifact cleanup / refresh / agent refresh handlers with their group (3k `efc1246d`) |
| follow-up reminders + `healSeries` (cron sweep) | Node | **Rust** (`reminders::sweep`, each tick from `cron::run_loop`; ported by 3d-5 `0ec8354b`) | — |

### Deviations (open)

- A Node-originated wakeup's role heartbeat is marked by the Rust listener after the NOTIFY round trip, not synchronously in Node's dispatch. A cron tick that claims the hook in between can see the mark land after its claim, the case Node's `remote` rule avoids. Wakeups are a shortcut and the heartbeat still runs on its schedule.
- Rust consumers pop only handled task types; Node pops any task and drops one without a handler.
- `pop_of_types` uses `pg_input_is_valid` (PostgreSQL 16 or newer, the shipped `pgvector/pgvector:pg16`).
- A task scheduled in a Rust process is noticed by that process's idle workers within at most 5 s; Node wakes its idle workers at once.
- `recipientsOf` counts only active local accounts; federated (remote) members are not recipients until federation is ported.
- The live WebSocket push of the stored notification and Node's `onTaskClosed` listeners (chat notice of a taken task) are not run for Rust-originated closes (3j, 4a).
- Unchanged: Node's in-memory reactions to remote wakeups have no Rust counterpart, because Rust has no in-memory subscribers yet.

## Item #49 independent QA — 2026-11-26

QA scope is the scheduler queue engine and task-wakeup ownership at `ef9290a4`.
No route, production queue consumer, Node reference file, or D1–D5 decision
changed. All new Rust source changes are test code.

### Regression coverage

- `rust/crates/octipus-db/tests/typed_queue.rs`: malformed JSON, scalar and
  foreign task rows remain byte-for-byte intact; empty type lists consume
  nothing; quoted type names are bound as data; peek is non-destructive;
  due bounds are inclusive; another queue stays untouched; a locked head is
  skipped without losing FIFO tie order after rollback; closed pools return
  errors. Each test owns a migrated throwaway PostgreSQL database.
- `rust/crates/octipus-api/tests/task_topics_interop.rs`: a legacy row with a
  due queue score but future `scheduledAt` is parked rather than run or
  dropped as missed. Invalid dates retain Node's due semantics, null/absent
  drift fields receive defaults, and a consumer with no handlers leaves
  tasks alone. Duplicate relays mark one hook, never postpone an already-due
  hook, never file notifications, respect disabled hooks and task ownership,
  and propagate database failures. Own-origin and malformed messages do not
  access the database. The Node/Rust single-owner test now waits for an
  observed bridge-probe role heartbeat instead of assuming LISTEN is ready
  after a fixed one-second sleep.
- `rust/crates/octipus-api/src/task_wakeups.rs` unit tests: exact-fit and
  one-byte-short NOTIFY frames, UTF-8 byte accounting with an escaped Unicode
  origin, batching, empty events, the 200 UTF-16-unit origin boundary, and
  missing/invalid wire fields without dropping a valid sibling event.
- Explicit opt-in benchmark `benchmark_typed_pop_behind_foreign_rows`:
  128 FIFO typed dequeues behind 128 foreign rows took **1.304976137 s** in
  this run. It checks results and untouched foreign rows, with no timing
  threshold. This is observational Rust queue timing, not Node/Rust
  performance parity.

### Ownership and limits

The item #49 topic table above still applies: Node owns `tasks:queue` /
`tasks:events` by default. With Rust cron ownership and Node workers off,
the binary starts no scheduler consumer until artifact handlers are ported
(3k); queued artifact tasks remain intact. Node files notifications for its
own task writes and Rust's bridge marks their role heartbeats. Rust dispatch
files and marks its own wakeups before relay; production task-write callers
remain deferred to 3j. Follow-up reminders and `healSeries` remain 3d-5.

The listed implementation deviations remain open, including PostgreSQL >=16
for `pg_input_is_valid`, asynchronous Node-to-Rust heartbeat marking, the
five-second idle-worker wake bound, federation recipients, and deferred
in-memory/WebSocket effects. No new production defect was demonstrated by
these regressions. Rust line/branch coverage was not measured; the reported
conformance coverage counts contract operations rather than Rust code lines.

### Independent verification

All commands below ran in this QA stage. Rust commands use `rust/`;
npm commands use `conformance/`. The initial focused interop baseline ran
before test changes. The first full workspace invocation compiled the
original tests; the final invocation compiled all added regressions.

| Command | Exit | Observed result |
|---|---:|---|
| `cargo test -p octipus-api --test task_topics_interop` (initial) | 0 | `2 passed; 0 failed` |
| `cargo test` (first invocation) | 0 | Summed crate summaries: 573 passed, 0 failed, 8 ignored |
| `cargo test -p octipus-db --test typed_queue -- --include-ignored --nocapture` | 0 | `3 passed; 0 failed`; benchmark timing above |
| `cargo test -p octipus-api --test task_topics_interop` (after relay/readiness additions) | 0 | `3 passed; 0 failed` |
| `cargo test -p octipus-api --lib task_wakeups::tests` | 0 | `6 passed; 0 failed; 135 filtered out` |
| `cargo test -p octipus-api --test task_topics_interop consumer_parks_legacy_future_rows_and_defaults_node_drift_fields` | 0 | `1 passed; 0 failed; 3 filtered out` |
| `cargo fmt --check` | 0 | Clean, before and after additions |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Clean, before and after additions |
| `cargo test` (final) | 0 | Summed crate summaries: **579 passed, 0 failed, 9 ignored**; interop `4 passed; 0 failed`, typed queue `2 passed; 0 failed; 1 ignored` |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok`, before and after additions |
| `npm test` (initial and final) | 0 / 0 | `tests 205`, `pass 205`, `fail 0` both times |
| `npm run lint` (initial and final) | 0 / 0 | `Checked 53 files`; no fixes applied |
| `npm run typecheck` (initial and final) | 0 / 0 | No TypeScript errors |
| `npm run coverage` (initial and final) | 0 / 0 | HTTP 212/796 (26.6%), WS client 4/26 (15.4%), WS server 6/24 (25.0%), MCP 88/88 (100%); native-group gate passed |

Six new default tests and one opt-in benchmark were added. Existing eight
ignored tests remain ignored by the default workspace invocation; the ninth
is the new benchmark, which was explicitly run successfully above. No full
HTTP/WS/MCP differential compare was rerun in this item; Node/Rust parity
evidence here is the task-topic interop suite. No native route group changed.

Non-blocking npm warning: `Unknown env config "store-dir". This will stop
working in the next major version of npm.`

After all runs, `docker ps -a --filter label=octipus-rust-test=1 --format
"{{.Names}}"`, the corresponding `label=octipus-conformance=1` query, and
`docker network ls --filter label=octipus-rust-test=1 --format "{{.Name}}"`
each exited 0 with empty stdout. Test guards removed their containers and
networks; no arena container was touched. No push or GitHub action occurred.

## Item #49 review fix: command wake-gate timeout — 2026-11-26

Review found that `evaluate_wake_gate` passed a stored `timeoutMs` straight to
`Duration::from_secs_f64`. A gate with `timeoutMs: 1e308` panicked there; the
popped task was lost and the worker task ended. Node passes the value to
`setTimeout`, which fires after 1 ms for any delay outside `1..=2^31-1` ms
(including NaN and negatives). `task_queue::node_timer_delay` now applies the
same bound before the conversion, so no stored number can panic.

Regressions: the unit test `gate_timeouts_follow_node_set_timeout_bounds`
covers 1e308, 2^31, 0, 0.5, -1, NaN and in-range values. The interop test
`huge_gate_timeout_neither_panics_nor_stops_the_worker` runs one worker over a
1e308-gated task followed by a plain task. On the old code it fails with the
`core/src/time.rs` panic and a stopped worker. With the fix the plain task
runs, and the gated task either ran or was deferred back onto the queue.

Verification (cwd `rust/`): `cargo fmt --check` 0, `cargo clippy
--all-targets --all-features -- -D warnings` 0, `cargo test` 0 (581 passed,
0 failed, 9 ignored), `cargo deny check` 0. Conformance (cwd `conformance/`):
`npm run test` 0, `lint` 0, `typecheck` 0, `coverage` 0 (MCP 88/88,
native-group gate passed). Afterwards the `octipus-rust-test=1` and
`octipus-conformance=1` container queries and the test-network query were
empty. No arena container was touched, and no push or GitHub action happened.

Open deviation: Node coerces a non-numeric `timeoutMs` (for example the string
`"100"`) through `setTimeout`. Rust treats a non-number as absent (5000 ms).
Producers only store numbers.

## Item #50 handoff: 3e-1 tool executor core + filesystem tool group — 2026-11-26

### Completed scope

Item #50 named the executor and all nine wave-1 groups. This stage delivers the
executor core and the `filesystem` group; the rest of wave 1 is split into
items 3e-2 to 3e-6 (`7ed3caee`, `7f70f8dc`, `bd859d92`, `bff8a89d`,
`2bea9267`), each with acceptance criteria.

New crate `rust/crates/octipus-tools` (library; no route uses it yet):

- `lib.rs`: `ToolGroup` (Node's `BaseTool`), `Handler` (`registerTool`
  declarations), `parameter_schema` (`createParameterSchema`),
  `missing_required_params` and `call`, which answers an unknown name and a
  missing required argument as a result `{ error }`, as Node does, and
  otherwise runs the handler. `ToolError::NotExecuted` is Node's
  `ToolNotExecutedError`; `ToolError::Failed` is any other thrown error.
- `format.rs`: `stripBinaryBlobs`, `boundedLevenshtein`, `resolveToolName`
  (bare sub-name, then edit distance 2, a tie only hinted),
  `stripWorkStreamMeta`, `sanitizeToolOutput` (with `JSON.stringify` from
  `octipus_models::js`), `FILE_CHANGE_TOOLS`, and `model_text`, the tool
  message text of `buildToolMessages` without spill and envelope.
  `agent_tools` hands a group to `octipus_agent::Agent`, with calls on the
  blocking pool.
- `workspace_fs.rs`: `WorkspaceFS.forAgent` for a personal workspace
  (`<rootPath>/users/<user>/workspaces/<segment>/files`, `additionalPaths`,
  `/tmp/assistant-` and `$TMPDIR/assistant-`, `projectPath`) and the
  two-phase `resolve` (lexical check, then real path of the nearest existing
  ancestor).
- `paths.rs`: Node's POSIX `path.resolve`, `relative`, `dirname`, `basename`
  and `isInside` on strings. `diff.rs`: `computeLineDiff`.
- `filesystem.rs`: all eleven handlers (`read_file` with Node's encodings,
  `write_file`, `edit_file`, `append_file`, `list_directory`, `file_info`,
  `create_directory`, `delete_file`, `copy_file`, `move_file`,
  `search_files`). Covered: session-directory anchoring and the
  `redirected` notice, the first-segment project escape, `projectPath`, the
  sandbox refusal, the `__workStream` diff, Node's fs error texts
  (`ENOENT: no such file or directory, open '…'`, `copyfile 'a' -> 'b'`),
  the `rm` option type error, and libuv's sorted `readdir`.

### Verification

Run in this stage on `0eeb1acc` plus this change. Logs (git-ignored):
`conformance/runs/i50-*.log`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo test` (rust/) | 0 | 590 passed, 0 failed, 9 ignored (581 before: +5 unit, +3 `filesystem_parity`, +1 `agent_runtime`) |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | 14 + 205 tests pass; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; no conformance file changed |

The Rust-runtime harness for the tool scenarios:

- `tests/filesystem_parity.rs::rust_matches_node` runs 113 calls through
  Node's own filesystem handlers (`tests/filesystem-peer.ts` captures them
  at registration, so they run without the database-backed middleware) and
  through the crate. Each side gets a fresh copy of one fixture tree at the
  same path. The 113 answers are equal, and so are the trees afterwards
  (every entry under the data root and the `/tmp/assistant-` scratch
  directory: kind, bytes, link target). The calls include both `tools.ts`
  e2e calls verbatim (`read_file /etc/hostname`, `list_directory /tmp`; both
  refused as outside the workspace, as in the `08-tools` baseline). Node's answers are recorded in
  `tests/fixtures/filesystem.json` (`RECORD_FS_FIXTURE=1`), and
  `rust_matches_the_recorded_fixture` replays them without Node, so the
  check outlives `src/`. `fixture_is_not_degenerate` requires a result and
  a failure for every handler.
- `tests/agent_runtime.rs` runs `filesystem__write_file` and a refused
  `filesystem__read_file` through `octipus_agent::Agent` against the
  conformance fake provider. The tool messages are Node's executor text,
  with the work-stream metadata stripped and the refusal verbatim.
- Before the `readdir` sort was added, the parity test failed on op 21
  (entry order). That shows the comparison catches ordering defects.

The `08-tools` route scenarios (`GET /api/tools…`,
`POST /api/tools/:id/tools/:name/execute`) stay proxied. The execute route
needs the permission/audit middleware (3e-2), and the listing needs every
group's manifest. No route went native, and no new differential recording
was made.

No container was created, and `/tmp/assistant-octipus-tools-*` is removed by
the tests. `docker ps -a` filtered by `octipus-rust-test=1` and
`octipus-conformance=1` is empty. No push, no GitHub action.

### Proxy table

Unchanged.

### Deviations (open)

- `BaseTool.executeWithMiddleware` (permission check, approval, audit rows,
  `tool:before`/`tool:after`, action recovery, egress subject, module and
  capability gates) and the executor's spill, untrusted envelope, transcript
  rows and `file_change` events are not ported. `call` runs the required-
  parameter check and the handler. This work belongs to 3e-2.
- Filesystem: no SSH execution environment, no space roots, leases or
  agent-configuration refusal, and no RAG auto-index of written prose files.
- `findProjectRoot` has no 60 s per-process cache: Rust always sees the
  current markers, where Node can answer from a cache up to a minute old.
- `withFileMutationQueue` is one process-wide lock in Rust, not one lock
  per path (marked `ponytail:`).
- `search_files` compiles patterns with `fancy-regex`. It accepts lookaround
  and backreferences like JavaScript. Where the two dialects differ (`\d`
  Unicode vs ASCII, a lone `{` that JavaScript treats as a literal), Rust may
  refuse or match differently.
- `utf16le`/`ucs2` reads replace lone surrogates with U+FFFD, where Node
  keeps them in the string. A non-string truthy `encoding` gets a
  best-effort message.
- `file_info.created` falls back to `ctime` when the file system reports no
  birth time.

## Item #50 independent QA handoff — 2026-11-26

Added eight tests for executor parameter/output boundaries, workspace/user
isolation, symlinked missing descendants, concurrent appends, a read benchmark,
15 additional Node/Rust handler calls, and binary-tree oracle sensitivity.
Fixed the test oracle's lossy UTF-8 tree representation: distinct invalid
bytes now remain distinct. The new regression fails with the old oracle
(`cargo test -p octipus-tools --test filesystem_parity
tree_comparison_preserves_invalid_utf8_bytes`, exit 101), then passes with
the byte-preserving oracle. No production code changed.

Baseline `cargo test`: exit 0, 590 passed, 9 ignored. Final: exit 0, 598 passed,
0 failed, 9 ignored. Format, pedantic clippy, cargo-deny, conformance tests
(205 + nested 14 passed), lint, typecheck and coverage each exit 0. HTTP
coverage remains 212/796, WS 4/26 + 6/24, MCP 88/88. The original 113 calls
and 15 added calls match Node's responses and resulting trees; the recorded
response fixture is unchanged. Evidence, exact commands, benchmark and limits:
`rust/QA-item50.md`; full-run logs under `conformance/runs/qa50-*.log`
(git-ignored). Both test-container label queries are empty after the runs.

Proxy table unchanged: `/api/tools*` stays proxied. QA accepts the documented
reduced executor-core/personal-filesystem scope, not the entire original wave 1
or native execute-route acceptance. Follow-ups 3e-2 through 3e-6 were verified
in the pipeline plan; middleware, shell/egress, git, DB-backed tool groups and
plan/task-state remain theirs. Existing filesystem deviations above are still
open and are not approved as final cutover deviations. No new route went
native, no baseline was re-recorded, no full-stack web run was claimed, and no
push or GitHub action was performed. Continue with 3e-2 before exposing native
filesystem execution over HTTP.

## Item #50 review fixes — 2026-11-26

The code review found two blocking defects; both are fixed with regression
tests that fail on the previous code (exit 101) and pass now.

- Dangling-symlink escape (`workspace_fs.rs`, `resolve`). A link whose target
  is missing was treated as a missing path: `existsSync`/`Path::exists`
  follows the link, sees nothing, and the link name was re-attached under its
  canonical parent, so the path passed the root check while `write_file`
  followed the link and created the file outside the workspace. `resolve`
  now also computes where a write lands (`followed_path`: lstat-based walk
  that follows dangling links, up to 40 hops) and refuses when that lies
  outside the root and every extra prefix. The returned path is unchanged,
  so `delete_file`/`move_file` still act on the link itself (fixture op 110
  keeps matching Node).
- Same-inode copy data loss (`filesystem.rs`, `copy_or_move`). `fs::copy`
  truncates the destination before reading, so copying a file onto itself,
  a hard link or a symlink to it emptied the source. Rust now returns
  success without copying when source and destination share dev/inode,
  which is what libuv's copyfile does (checked: Node `copyFileSync` onto the
  same path, a hard link and from a symlink leaves the bytes intact).

Deviation closed (2026-11-30): Node's `WorkspaceFS` had the same
dangling-link escape (#598). Upstream PR #599 (`0764e9a1`) fixed it and is
merged into `rust-port`; both backends refuse those paths. Deleting a
dangling link that points outside the workspace is refused, consistent with
refusing a live link that points outside.

Evidence: `cargo fmt --check`, `cargo clippy --all-targets --all-features --
-D warnings`, `cargo test` (600 passed, 0 failed, 9 ignored), `cargo deny
check` each exit 0; conformance `npm test`, `lint`, `typecheck`, `coverage`
each exit 0. Proxy table unchanged: `/api/tools*` stays proxied.

### Item #50: code review by the root coordinator (2026-11-26)

The pipeline's Code Review stage for item #50 was refused twice by the provider ("flagged for possible cybersecurity risk", known issue #12), so the root coordinator did the review. Before the refusal, the stage had found one blocking defect, recorded in its saved progress: a dangling symlink whose target text contains another symlink followed by `..` passed the resolver, and `write_file` then wrote outside the workspace.

**Root cause:** `followed_path` resolved a link's target as text, so `inner/..` collapsed lexically back into the workspace. The kernel follows `inner` first and then applies `..` to the real path. The earlier fixes on this item (dangling links in `c0603de1`, the 32-level walk cap in `d1c33827`) dealt with single cases of the same weakness.

**Fix (`b1911184`):** `followed_path` now resolves the path one component at a time, as the kernel does: a symlink is replaced by its target's components, and `..` removes the last component of the real path resolved so far. Missing components are appended as-is. On a symlink loop or an unreadable link it fails closed with `/`, so the path is refused instead of falling back to the lexical path. The regression test `dangling_link_targets_resolve_dotdot_physically` covers the `inner/..` escape, a two-link loop, and a dangling link inside the workspace that stays allowed. It fails on the previous follower.

**Node:** Node's `followedPath` had the same weakness (#598). Upstream PR #599 (`0764e9a1`, with the 32-level cap fix) fixed it and is merged into `rust-port` (2026-11-30).

**Review of the remaining scope:** the path `resolve` returns is unchanged and still matches Node, so delete and move act on the link itself. Writes go to that returned path; a dangling link anywhere in it is now checked by the component walk. A file being replaced between the check and the write (check-then-use race) remains possible, as in Node, and is out of scope for this item.

**Checks (all at `b1911184`):**

| Command | Cwd | Exit | Result |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 602 passed, 0 failed, 9 ignored |
| `npm run test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | |

Verdict: no open blocking finding. The item proceeds to QA.

## Item #51 handoff: 3e-2 tool executor middleware + native filesystem execute route — 2026-11-26

### Completed scope

`octipus-tools` now runs a tool call the way Node's registered `execute` does
(`BaseTool.registerTool` + `executeWithMiddleware`), and
`POST /api/tools/filesystem/tools/{name}/execute` is served by Rust.

- `permissions.rs`: the rule engine (`permission-rules.ts`: parse, deny → allow
  → ask order, `*`/exact/prefix matchers, the default rules, the `TypeError` a
  prefix rule throws on a non-string value) and `PermissionManager.check`
  (stored `skill_permissions` DENY first, rule engine, `dangerous` guard,
  manifest default, expiry, the conditions `session`, `workspace`,
  `path_pattern`, `command_pattern` with `safeRegExp`, `time_window`,
  `rate_limit` on `kv_store`, the `cli-native` legacy id).
- `middleware.rs`: `dispatch` = unknown name, credential boundary
  (`assertNoCredentialTemplates`), required parameters, permission check,
  `routeApprovalFor` for a personal caller (shared workspace without space
  scope → deny, `routeApproval`, remote-trigger deny), deny → policy refusal,
  unattended ASK → `ApprovalBlockedError`, the `permission_granted` audit row,
  read-only actions straight to the handler, mutations through the recovery
  journal with the permission recheck (`beforeExecute`), and the run log's
  `tool:after` row (`run_events`) for session calls, errors included.
- `recovery.rs`: `ActionRecovery.run` for one process — per (user, session,
  resource) lock, `reviewPending` (pending rows, `reconcileApproved` with
  `recoveryActionIds`, plan bookkeeping, `actionsConflict`, automatic review
  from `preferences.autoApproveRecovery` with its audit row, else
  `RecoveryReviewRequiredError` with `describeActions`), the `started` row
  with Node's `argument_hash`, and `finish` (completed / uncertain /
  not_executed).
- `spill.rs`: `spillToolOutput` + `previewFor` (no envelope): 50 000 UTF-16
  units threshold, `safeId`, owner-only file under `.octipus/tool-output/`.
- `ToolGroup::permissions` (manifest permissions); filesystem declares its four.
- `octipus-api`: `routes/tools.rs` (body schema, 401, not-found answer,
  `api-<Date.now base36>` agent, `mcp-bridge` metadata, the principal's
  workspace and its `files_dir`, `{ result }` / 400 `tool_execution_failed` /
  409 `approval_required`), hand-over in `routes/mod.rs`, and
  `Settings::permission_rules` fixed at the first snapshot like Node's boot-time
  `initPermissionRules`. Registry sub-group
  `tools:/api/tools/{toolId}/tools/{toolName}/execute`.

### Verification

Run on `0801d0cc` plus this change. Logs (git-ignored): `conformance/runs/i51-*.log`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 612 passed, 0 failed, 9 ignored (602 before: +10) |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test -p octipus-tools --test executor_parity` | `rust/` | 0 | 3 passed: live Node peer, recorded fixture, fixture coverage |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | 14 + 205 pass; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; gate accepts the new sub-group |
| `CONFORMANCE_TARGET=rust npm run compare` (1) | `conformance/` | 1 | `✓ 08-tools.json`; 22 recordings from 18-chat on differ (see below) |
| `npm run compare` (Node) | `conformance/` | 1 | `✓ 08-tools.json`; the same 22 recordings differ |
| `CONFORMANCE_TARGET=rust npm run compare` (2) | `conformance/` | 1 | `✓ 08-tools.json`; same 22 recordings, same difference counts as Node |
| `compareDirs('runs/node', 'runs/rust')` after run 2 | `conformance/` | 0 | 0 differing recordings (HTTP, WS and DB snapshots) |

- 08-tools (exchanges and DB snapshot, including the two `permission_granted`
  rows with `authorizationSource: rule`) equals the Node baseline in both Rust
  runs. Behind the Rust front, Node logged no filesystem tool call
  (`backend-rust.log`: 0 lines with `"toolId":"filesystem"`; the Node run:
  2), so Rust served the execute calls; `/api/tools/nonexistent/…` stays
  proxied.
- The 22 recordings from 18-chat on differ from the baseline for the Node
  target too: the baseline (`5bbeba5d`) predates upstream #595 (merged in
  `e3c282ce`), which grew the codemode prompt section (2 690 → 3 021 chars)
  and shifts later ids. Not re-recorded here (no tie-order cause); plan item
  `0a133e1c` re-records with that reason. Rust run 1 also showed a vault list
  order and an expert-registry WS frame order that runs 2 and Node did not;
  recorded as a flake in the same item.
- `tests/executor_parity.rs`: 19 ops through Node's real middleware
  (`tests/executor-peer.ts`, `DATABASE_URL` on its own template copy of one
  seeded database) and through `dispatch`; answers, file trees (bytes, modes)
  and the written `audit_log`, `tool_actions` and `run_events` rows are equal.
  Covered: ALLOW by rule, stored policy and passing condition; ASK from the
  dangerous manifest action, an expired policy and a failed condition (all
  blocked, unattended); DENY by policy and by a shared workspace; credential
  refusal; missing parameter; unknown name; journal `completed`,
  `not_executed`, `uncertain`; a pending uncertain action refused; automatic
  review; run log incl. the refused call; spill above and below the threshold.
  `fixtures/executor.json` (`RECORD_EXECUTOR_FIXTURE=1`) keeps the check
  without Node.

No container of this stage is left (`octipus-rust-test=1` and
`octipus-conformance=1` hold none of this stage; six `octipus-rust-db-test-1131902-*`
containers from 17:57, created by an earlier stage's process that no longer
runs, were left untouched). No push, no GitHub action.

### Proxy table

| Route | Native | Stays with Node |
|---|---|---|
| `POST /api/tools/filesystem/tools/{name}/execute` | yes | `Idempotency-Key`/`X-Idempotency-Key` sent; body not plain JSON; `%` in the path; any `security.executionEnvironments` entry; settings snapshot unavailable; a trusted extension (`extensions.trusted`/`OCTIPUS_TRUSTED_EXTENSIONS`) or an enabled in-process plugin (added by the review-fix stage) |
| every other `/api/tools…` route and tool id | no | all |

### Deviations (open)

- Callers outside the ported scope (module docs of `middleware.rs`): space and
  room scope, flow labels and federation are not served; execution
  environments make the route Node's for the whole install; grants only Node
  evaluates (pipeline stage approvals, run permission profiles incl. the
  overnight `deniedRequests` metadata, companion goal/maintenance/
  coordination, dispatch receipts) leave the call at ASK, so Rust refuses
  more, never less. An attended ASK is refused (`ASK_NOT_NATIVE`) instead of
  prompting; the route is unattended. All in plan item `32fc2637` (3e-2b).
- Not ported: extension `tool:before`/`tool:after` subscribers (only the run
  log), module and capability gates (filesystem is core and needs none),
  `unjudgedEgressRefusal` (filesystem is not listed), `recordToolExecution`
  metrics, Node's `Tool refused before execution` log line; untrusted
  envelope, `spillMcpResult`, transcript rows, `file_change` events and the
  spill inside the agent loop (3e-2b).
- Rule engine: read from the front's first settings snapshot, as Node reads it
  once at boot; a non-string rule entry is skipped (Node's `load` throws half
  way and keeps the earlier rules).
- `rate_limit` and `time_window` conditions are ported but not in the parity
  fixture (rate keys `ratecount:perm:rl:<user>:<tool>:<action>` follow the
  pipeline's `ratecount:` convention).
- Recovery locks and the active set are per process: a Node call and a Rust
  call in the same user and session do not share the lock, and Node counts a
  Rust call's in-flight `started` row as unresolved. The API route has no
  session, so its rows never meet an agent's.
- With an empty session id and an unresolved row, both sides fail on
  `session_id = ''` (uuid); the error text differs (drizzle's `Failed query`
  wrapper vs sqlx).
- Spill: a cut through a literal envelope tag is not spliced; a cut through a
  surrogate pair gives U+FFFD where Node keeps a lone surrogate.
- The workspace segment comes from the `workspaces` row; Node throws for a
  workspace its process has not loaded.

## Item #51 independent QA handoff — 2026-11-26

Tested implementation `b13d8426` on local `rust-port`. Added four regression
tests: Node-peer policy-condition edges; the rate-limit threshold and mutation
revalidation without double charging; full HTTP native execution, refusal side
effects and proxy boundaries; and UTF-16 spill threshold, private file modes
and symlink escape refusal. The Node test peer now initializes/closes its
PostgreSQL storage provider so real rate-limit conditions can execute. No
production code or baseline fixture changed. The earlier handoff's
`time_window`/`rate_limit` parity-coverage gap is now covered.

All four Rust gates exit 0. Final `cargo test`: 616 passed, 0 failed, 9 ignored.
Conformance `npm test`, `npm run lint`, `npm run typecheck` and
`npm run coverage` exit 0 (205 main-runner tests plus 14 nested security tests;
HTTP 212/796, WS 4/26 + 6/24, MCP 88/88). Native-group coverage passes.
Focused executor parity: 5 passed; executor edges: 11 passed; new full HTTP
pipeline regression: 1 passed. The existing observational benchmark measured
1000 workspace reads in 50.840102 ms; it does not establish middleware/HTTP
latency parity or a comparison with Node.

Two Rust comparisons and one Node comparison each exit 1 with exactly 22
recordings differing from the stale baseline; all three print
`✓ 08-tools.json`. The existing `compareDirs` comparator finds zero differences
between all 40 current Node and Rust recordings (exit 0), without normalization
changes. Node behind the Rust front logs zero filesystem calls; the Node
reference logs two. Baseline not re-recorded; maintenance stays in `0a133e1c`.

Proxy table unchanged: filesystem execute only is native under its existing
guards; keyed/non-JSON/escaped requests, installs with execution environments
or unavailable settings, and every other tool id stay with Node. Remaining
executor requirements/deviations stay in `32fc2637` (3e-2b); this QA does not
claim those are complete. Full-stack web E2E and live-provider evals were not
run for this bounded item.

Exact commands, intermediate harness/assertion failures and corrections,
wrapper-timeout recovery, stdout excerpts and coverage limits are recorded in
`rust/QA-item51.md`. Gate logs/exit files are in the git-ignored
`conformance/runs/i51-qa/` directory. No QA-created container remains. The six
old `octipus-rust-db-test-1131902-*` containers remain untouched; no arena
container was touched. No push or GitHub action.

## Item #51 review-fix handoff — 2026-11-26

The code review of `78e48a88` confirmed three security findings. All three
are fixed on local `rust-port`; no push or GitHub action was performed.

1. Permission patterns used Rust regex semantics. `path_pattern` and
   `command_pattern` conditions compiled through `fancy_regex`, whose `\w`,
   `\d` and `.` are Unicode-aware and which accepts Rust-only syntax such as
   `(?i)`. Node's `safeRegExp` builds a flagless JavaScript `RegExp` over
   UTF-16 code units, so `^[\w.]+$` refused `é.txt` in Node and allowed it in
   Rust. `permissions.rs` now compiles patterns (and the `safeRegExp`
   complexity guards) with `regress`, the ECMAScript engine, reading pattern
   and subject as UTF-16 code units (`find_from_ucs2`). A pattern `regress`
   refuses fails closed. The rule parser's `.` now excludes all JavaScript
   line terminators and its trim uses the shared JavaScript `trim`.
2. Native execution bypassed Node's `tool:before`/`tool:after` extension
   hooks, which may deny, rewrite or redact a call. Until hooks run natively
   (`32fc2637`), the route hands every install that may hold one to Node:
   any trusted extension path (`extensions.trusted` setting or
   `OCTIPUS_TRUSTED_EXTENSIONS`; only trusted extensions may `octi.hook`) or
   any enabled `plugin_packages` row with `runtime: "in-process"`. A failed
   lookup also goes to Node. The guard is deliberately coarse (approval state
   and actual hook registration are not checked).
3. `time_window` bounds that were not JSON numbers became `NaN`, so every
   comparison was false and the call was allowed. Node's `hour < bound`
   coerces with `ToNumber`: `null` is 0, strings parse, arrays go through
   `String`. Rust now applies the same coercion (`js_to_number`, using
   `octipus_models::js::string_to_number`, moved from the settings pipeline).
   A null or absent window value throws as in Node; a string `daysOfWeek` is
   searched as text (`String.prototype.includes`); another truthy non-array
   throws.

Regressions: `executor_parity::pattern_and_coercion_edges_match_node`
compares ten Node-peer cases (answers and DB rows equal; Rust check verdict
asserted); it fails on the old `permissions.rs` at the `é.txt` case.
`pipeline_pg::filesystem_execute_goes_to_node_when_extension_hooks_may_run`
covers the trusted-extension env, a disabled in-process plugin and a
package-runtime plugin (still native) and an enabled in-process plugin
(proxied).

Verification (logs in git-ignored `conformance/runs/i51-fix/`): `cargo fmt
--check` 0; `cargo clippy --all-targets --all-features -- -D warnings` 0;
`cargo test` 0 (618 passed, 0 failed, 9 ignored); `cargo deny check` 0.
Conformance `npm test`, `npm run lint`, `npm run typecheck`, `npm run
coverage` all exit 0. `CONFORMANCE_TARGET=rust npm run compare` twice: exit
1 both times with `✓ 08-tools.json`. Run 2 shows the same 22 stale-baseline
recordings as the QA run (`0a133e1c`). Run 1 additionally showed
`39-vault-native.json` with 274 instead of 30 differences, caused by a
credential list tie-order swap. Vault code was not changed; this is tracked
as a flake item. Baseline not re-recorded.

Open deviations added: none beyond the coarse hook guard above.
Follow-ups added to the plan: JS RegExp semantics for the filesystem
search tool (`filesystem.rs` still uses `fancy_regex`) and the vault
tie-order flake. Six orphaned `octipus-rust-db-test-1131902-*` containers
(owner process gone, about four hours old) were removed; no arena container
was touched.

## Item #52 handoff: 3e-3 shell tool group policy layer — 2026-11-26

### Completed scope

`octipus-tools::shell` ports the shell tool's decision layer (no process is
spawned by Rust yet):

- `positions.rs`: `shellCommandSegments` (quote-aware segments, `$(…)`,
  backticks, subshells, redirects, here-documents and here-strings with the
  `executableHeredoc` judge; malformed input is `None`).
- `policy.rs`: `tokenizeSafe`, `commandPolicyViolation` (process words in
  command position, substring entries, squeezed forms, injection patterns),
  `matchElevatedCommand`, `matchDestructiveCommand` (inline interpreter
  source, wrappers, `find -exec`, git/rsync/dd/Windows forms) and
  `resolvePermissionAction` as `permission_action`. Regular expressions run
  in `regress` (ECMAScript); `\s` is JavaScript whitespace
  (`octipus_models::js::js_space`, now public).
- `owned_temp.rs`: `withoutOwnedTempCleanup`. Node parses with acorn; Rust
  parses with oxc 0.152 (pinned: 0.153+ needs rustc 1.98) and walks oxc's
  ESTree JSON, so the proof is a line-by-line port over the same node
  shapes. Offsets are UTF-8 bytes of the same string Node slices in UTF-16.
- `exit_code.rs`: `interpretExit`.
- `mod.rs`: `effectiveShellTimeout` (30 s default, 30 min pipeline floor),
  `resolveAllowNetwork`, `withHostServices` with `browserRuntimePaths` /
  `browserRuntimeMounts`, `validateCommand` (account authority skips the
  content policy), and the pre-spawn part of `LocalShellOperations.exec` /
  `spawnBackground` (`cd <dir> &&` → cwd, trailing `2>&1` dropped,
  metacharacter refusal with Node's text) as `prepare_command` /
  `prepare_background`.

### Verification

Logs (git-ignored): `conformance/runs/i52/`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 628 passed, 0 failed, 9 ignored (618 before: +10) |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok (oxc crates MIT) |
| `RECORD_SHELL_FIXTURE=1 cargo test -p octipus-tools --test shell_parity rust_matches_node` | `rust/` | 0 | corpus recorded from Node's shell suites, 979 ops equal |
| `cargo test -p octipus-tools --test shell_parity` | `rust/` | 0 | 2 passed: live Node peer, recorded fixture |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | MCP 88/88; native groups unchanged |

- Corpus: `tests/shell-corpus.vitest.config.ts` runs `src/tools/shell/*.test.ts`
  with `tests/shell-corpus-setup.ts`, which wraps the policy, segmenter,
  owned-temp and exit-code exports and logs every input. 420 distinct
  commands, 15 inline sources and 34 exit cases came from Node's suites;
  `fixed_ops` adds the timeout-floor and sandbox-network cases, five
  host-services cases (compared live only, they read the host's browser
  cache) and a matrix of every elevated, blocked and destructive name in 11
  positions (Node's suites never exercise `killall`, for example).
- Per command, Node (`tests/shell-peer.ts`) and Rust answer: tokens,
  segments, violation, elevated, destructive, permission action, and the
  `exec`/`spawnBackground` refusal (Node is called with
  `allowedCwdRoots: []`, so every command that passes the metacharacter
  check stops at the cwd refusal; nothing is spawned).
- `fixtures/shell.jsonl` (979 lines, one `{ op, answer }` each) keeps the
  check without Node. Mutation check: dropping `killall` from the elevated
  list, or inverting the PowerShell encoded-command test, fails the fixture
  test.
- Node's own run of the shell suites has two failures on this host before
  and after this change (`git-identity.test.ts` sandboxed gate,
  `workspace-mounts.test.ts` unmounted parent); both need bubblewrap
  behaviour this host does not give. They are unrelated to the port and the
  recorder ignores the exit status.

No container was created by this stage. No push, no GitHub action.

### Proxy table

Unchanged: every `/api/tools/shell/…` call stays with Node. The shell group
is not registered as a native `ToolGroup` until spawning is ported (plan item
`a53b156f`, 3e-3b).

### Deviations (open)

- Not ported here (3e-3b): spawning, child-environment scrubbing,
  bubblewrap wrap, egress proxy, SSH agent, space tool homes, managed temp
  directories, `approvedCwd`/`assertCwd`, `profileCommand`, the `which`
  and `env` handlers and result shaping.
- Owned-temp proof: oxc and acorn may disagree on rare early errors (acorn
  rejects some redeclarations oxc's parser accepts); every such case the
  proof itself reads (a second `const` of the same name) is refused by the
  proof, so Rust keeps the guard where Node does.
- `prepare_*` truncate the refused command at 200 UTF-16 units; a cut
  through a surrogate pair drops the half Node keeps.

## Item #52 independent policy QA — 2026-11-26

QA base: `a17f72d8`, local `rust-port`. Added
`rust/crates/octipus-tools/tests/shell_boundaries.rs` with five deterministic
tests and one explicitly invoked observational benchmark:

- Account authority bypasses the content policy but does not bypass the
  foreground/background metacharacter guard. A permitted plain command is
  also accepted.
- Invalid timeout JSON types, zero/negative values, fractional positive
  values, and values immediately below/at/above the 30-minute floor;
  string versus non-string `pipelineId`, including an empty string.
- All six shell-feature/network-grant combinations.
- Relative quoted `cd` resolves against cwd and preserves quoted argv;
  background refuses the foreground rewrite; explicit shell mode preserves
  the original command and cwd.
- Browser mounts and host-service grants run in a child test process with a
  cleared environment and a fresh tempfile cache. Profiles, malformed names,
  regular files and symlinks are excluded; valid runtimes are sorted and
  deduplicated across the default/configured cache. Existing mounts and env
  entries survive; only boolean `true` grants host services.

No production code or reference files changed. No fixture re-recording or
native route registration. The original network/host-services decision
cases remain covered by `shell_parity` and the new boundary tests; actual
sandbox/egress enforcement remains unimplemented in this item and belongs
to `a53b156f` (3e-3b), as recorded in the implementation handoff.

Initial new-test run exited 101 (4 passed, 1 failed, 1 ignored): the test
incorrectly assumed `curl ... | sh` was content-policy-blocked. Replaced
that input with a known blocked command string (`printf hello; shutdown`),
without executing either string. The corrected run exited 0 (5 passed,
0 failed, 1 ignored). No production defect was established.

The baseline `cargo test` through Octipus outlived codemode's 300000 ms
deadline (`Error: Execution timed out after 300000 ms`). Recovered its
durable `shell__run` completion via `get_agent_activity`: exit code 0,
duration 411896 ms. The wrapper failure is not counted as a passing test;
the underlying process exit is the baseline evidence. Final full-suite
verification uses a persistent log under `conformance/runs/i52-qa/`.

### QA verification

Commands ran in `rust/` unless marked otherwise. All exits below are actual
process exits from this stage, not the codemode wrapper status.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | Empty output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo test` | 0 | 633 passed, 0 failed, 10 ignored across 57 result summaries; `conformance/runs/i52-qa/cargo-test.log` |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test -p octipus-tools --test shell_parity` | 0 | 2 passed: live Node peer and recorded fixture |
| `cargo test -p octipus-tools --test shell_boundaries -- --nocapture` (corrected run) | 0 | 5 passed, 0 failed, 1 ignored |
| `cargo test -p octipus-tools --test shell_boundaries policy_throughput -- --ignored --nocapture` | 0 | 1 passed; 30000 decisions in 11.359392579 s (debug, observational, no deadline assertion) |
| `npm test` (`conformance/`) | 0 | Runner: 205 passed, 0 failed; security child separately reports 14 passed, 0 failed |
| `npm run lint` (`conformance/`) | 0 | 53 files checked, no fixes |
| `npm run typecheck` (`conformance/`) | 0 | No TypeScript errors |
| `npm run coverage` (`conformance/`) | 0 | Native coverage gate passes; HTTP 212/796, WS client 4/26, WS server 6/24, MCP 88/88 |

Contract coverage and native registry are unchanged. Rust line/branch
coverage was not measured. npm emits its existing advisory about unknown
env config `store-dir`; it does not fail any gate. The two host-dependent
Node shell-suite failures described in the implementation handoff were not
re-run or diagnosed here; the live peer compares policy outputs without
spawning commands.

### QA acceptance, proxy table and cleanup

- Node-peer policy decisions and refusal corpus: pass, zero differences.
- `sandbox-network.test.ts` decision cases: pass (network independent of
  shell features, explicit host-service grants and browser-runtime mounts).
  This is not proof of live sandbox or egress enforcement.
- Four required Rust gates: pass on the final test source.

Proxy table unchanged: shell execution stays with Node; no native shell
`ToolGroup` or API route was added. Existing implementation deviations
(execution/sandbox/egress scope and UTF-16 refusal-preview boundary) remain
recorded above. No full-stack browser or route-differential run is claimed
for this policy-only QA item.

After the final suite, both `docker ps -a --filter label=octipus-rust-test=1`
and `docker ps -a --filter label=octipus-conformance=1` returned empty lists
with exit 0. Test containers were removed by their lifecycle guards; no
`octipus-arena-*` operation, push, or GitHub action occurred. Only the new
test file and this handoff are committed in QA.

## Item #52 review fixes — 2026-11-26

### Findings addressed

- **Owned-temp parity (`rust/crates/octipus-tools/src/shell/owned_temp.rs`).**
  The proof deserialised oxc's ESTree JSON with `serde_json`'s default
  128-level recursion limit. A valid inline `node -e` source holding a
  200-term sum before an owned-temp cleanup therefore failed to
  deserialise and kept the destructive guard, while Node's acorn proof
  blanked the cleanup. The recursion limit is now disabled
  (`unbounded_depth`) and replaced by explicit bounds: a 256 KiB source
  cap, a raw bracket-nesting cap and a serialised-AST depth cap of 6 000
  levels, all of which keep the guard when exceeded. The whole proof runs
  on a dedicated 256 MiB-stack thread, because parser, serialiser,
  deserialiser and walker each recurse once per AST level; deep input on a
  2 MiB tokio worker could abort the process (on a 2 MiB thread a
  50 000-term sum overflowed the stack in oxc parsing/ESTree
  serialisation, which ran unchanged before this fix).
  Failure to spawn or join the thread keeps the guard.
- **Differential coverage.** `tests/shell_parity.rs` `fixed_ops` gained
  three owned-temp sources (200-term sum, 2 000-term sum, 200 nested
  parentheses) and one `node -e` command with a 200-term sum; Node's
  answers (cleanup blanked, command `execute`) were appended to
  `tests/fixtures/shell.jsonl` (983 ops). With the previous
  `owned_temp.rs` restored, `rust_matches_recorded_fixture` fails on the
  200-term source; with the fix it passes. A unit test
  (`deep_expressions_within_node_limits_are_proven`) runs on a 2 MiB stack
  and checks 200/5 000-term sums are proven, a 100 000-term sum keeps the
  guard, and 120 000-deep parentheses, unary, assignment, conditional,
  arrow, unary-paren and array chains keep the guard without aborting.
- **Workspace test `huge_gate_timeout_neither_panics_nor_stops_the_worker`
  (`rust/crates/octipus-api/tests/task_topics_interop.rs`).** Not a
  consumer defect: `queue::score` pulls higher priority earlier
  (`now - 1000 * priority`), so the `plain` task (priority 1) was popped
  before `gated` (priority 0). The test checked the outcome as soon as
  `plain` ran, while the single worker could still be evaluating `gated`
  (popped, not yet re-queued), giving `ran=false requeued=0`. The
  priorities are swapped so `gated` is settled before `plain` is popped;
  the assertion is unchanged.

### Deviations (added)

- Owned-temp proof depth: Node's limit is V8's stack, which varies with
  the call stack (in one probe 1 000 nested parentheses were proven, in the
  peer they were not; binary sums are proven up to about 5 000 terms and
  not at 10 000). Rust uses fixed caps (6 000 AST levels, 256 KiB source,
  6 000 raw bracket levels). Inside Node's reliable range answers are
  equal; near V8's limit either side may keep the guard where the other
  blanks the cleanup. Keeping the guard is the conservative direction.

## Item #53 handoff: 3e-4 git tool group (repo config, git egress) — 2026-11-27

### Completed scope

`octipus-tools::git` (`rust/crates/octipus-tools/src/git.rs`) ports the git
tool group as a native `ToolGroup` (`Git`), spawning the host's `git`:

- The twelve handlers of `src/tools/git/index.ts` (status, log, diff, add,
  commit, branch, checkout, pull, push, stash, reset, clone) with Node's
  schemas, results, key order and error texts; `ToolNotExecutedError`
  refusals map to `ToolError::NotExecuted`, git failures (stderr) and
  egress denials to `ToolError::Failed`.
- Argument guards: `gitArgument`, `gitRefName`, `gitRefspec`,
  `gitRemoteArgument`, `gitCount` (JavaScript `Number()` coercion) and
  `parseAddFiles` (on the shell port's `tokenize_safe`).
- `src/tools/git/repo-config.ts`: `parseConfigListing`, `refusedKeys`,
  `neutralizingArgs` (operator values put back), `shellQuote`; the
  hardened leading options of `src/security/git-hardening.ts`; the local
  receive-pack command for pushes into a repository on this machine.
- Egress: `gitRemoteTarget` (scp cut as connect.c does, WHATWG parsing of
  `http(s)://`/`ssh://` through the `url` crate), `reroutingRepoConfig`,
  `rewriteInsteadOf`, `judgeRemote` and `enforceGitRemotes`. The policy
  evaluator is behind the new `EgressJudge` trait; `Git::with_egress`
  stands for Node's "subject set and policy active". The denial text is
  Node's `EgressDeniedError` message.
- `child_env`: `buildChildEnv` (credential-looking names and git's
  environment configuration dropped) for git's children.
- `ToolGroup::permission_action(handler, args)` (default: the handler's
  static action) replaces the static lookup in `middleware::dispatch`, so
  `branch` (write with `name`) and `stash` (read for `list`) are checked
  against Node's per-call `permissionAction`.

### Verification

Logs (git-ignored): `conformance/runs/i53/`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test` | `rust/` | 0 | 640 passed, 0 failed, 11 ignored |
| `RECORD_GIT_FIXTURE=1 cargo test -p octipus-tools --test git_parity` (twice) | `rust/` | 0 / 0 | 2 passed, 1 ignored (the child side) each run |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native groups unchanged |

- `tests/git_parity.rs` scripts a world of repositories (origin, a work
  clone, one armed with every switch-off-able program setting and every
  hook, refusing/rerouting/uploadpack repositories, a non-bare receiving
  repository with a smudge filter, a bare one with `core.gitProxy`) under a
  private HOME, no system config and the C locale. 68 ops run through
  Node's handlers (`tests/git-peer.ts`) and through `Git` (in a child test
  process with the same environment), each on a freshly rebuilt world:
  answers (with the permission action) and the resulting repositories
  (files, index, refs, history subjects, stashes, config, markers) are
  equal. Commit ids and times are normalised; history subjects are sorted
  because commits within one second have no stable `--all` order.
- Ops cover results and refusals of every handler, option injection in
  every positional, the handler manifest, a missing and a non-repository
  path, and nine egress cases under two policies (pushInsteadOf rewrite,
  scp and URL spellings judged unjudgeable, `ssh://` port and host
  canonicalisation, rule and default denials, rerouting and uploadpack
  refusals, a local push under a policy).
- `fixtures/git.json` (Node's 68 answers) keeps the check without Node;
  `rust_matches_the_recorded_fixture` also asserts that no marker or
  injected file exists. Mutation check: dropping the local
  `--receive-pack` fails it (`programs ran: ["marker-origin",
  "marker-target"]`).

No container was created by this stage (`docker ps -a` for labels `octipus-rust-test=1` and `octipus-conformance=1`: 0 and 0 after the gates). No push, no GitHub action.

### Proxy table

Unchanged: every `/api/tools/git/…` call stays with Node. `Git` is not
registered on a native route yet; the native tool-execute route remains
filesystem-only.

### Deviations (open)

- Not ported: execution environments (SSH/sandbox runtimes and their
  credential masking) and a space's tool home (`spawnPlan`); `ToolContext`
  carries neither yet. Git runs locally with `child_env`.
- The egress policy evaluator (rules, CIDRs, roles, IDN canonicalisation,
  DNS resolution and the audit row of a refusal) is not ported; callers
  supply an `EgressJudge`, which judges by name. The parity test's judge
  implements exact-host rules and the default only.
- `repo_config` needs git ≥ 2.26 (`--show-scope`); Node's per-file
  fallback for older git is not ported (`ponytail:` note in the source).
- A push without `path` into a local remote: Node throws a `TypeError`
  (known issue 21); Rust resolves against the process directory.
- A `file://` push URL that is not a valid file URL: Node throws
  `fileURLToPath`'s `TypeError`, Rust fails with `Invalid file URL: …`.
- Non-string `message`/`path` values: Node hands them to `spawn` (which
  throws); Rust stringifies the message and ignores a non-string path.

## Item #53 independent QA: git boundaries and quoted receivers — 2026-11-27

### Completed scope

QA of implementation `11c2f35d` on `rust-port`:

- Added `tests/git_boundaries.rs`: seven deterministic tests for config
  scopes/subsection case/deduplication, operator helper and filter precedence,
  count boundaries and JS coercion, every ASCII control character, invalid
  refs, longest-prefix push rewrites, remote transports/ports, and per-call
  branch/stash permissions. These tests neither access the network nor mutate
  process-wide environment or shared configuration.
- Extended `git_parity.rs` from 68 to 93 operations: stash save/list/pop/drop
  and default action, soft/hard reset, count/depth limits, malformed add
  inputs, control characters, option injection, and four additional policy
  refusals. Live Node/Rust answers and repository trees agree. Extended only
  the Node-recorded git tool fixture; its original 68 entries are unchanged.
  No HTTP conformance baseline was re-recorded.
- Added `quoted_local_receivers_are_hardened_or_refused`: three local pushes
  in a private directory containing spaces and an apostrophe must retain
  the ordinary-path fixture's safe success/refusals and leave no program
  markers. It failed before the fix (all three pushes succeeded) and passes
  afterwards. The Node peer also exhibited this guard bypass when the whole
  parity world was placed under that quoted directory.
- Fixed Rust `local_receive_pack`: git's local-path classification is
  separate from the egress parser's conservative whitespace refusal.
  Receiving-repository checks and hardened receive-pack now apply to these
  valid local paths. Egress classification/refusals are unchanged.
- Recorded high-severity known issue 22 and saved the proposed Node fix/test
  as `docs/plans/upstream/git-local-receiver-whitespace.patch`. The patch
  applies cleanly in a dry run; it is not applied, and its Node test has not
  been executed. Decision item `0f600298-4dae-4f39-baa6-3e72538781bf` requires
  the owner's answer before any upstream submission. No project branch was
  pushed and no GitHub action occurred.

### Verification

Final workspace log and actual cargo exit status (git-ignored):
`conformance/runs/i53-qa-final-rust.log` and
`conformance/runs/i53-qa-final-rust.exit`. Conformance test log:
`conformance/runs/i53-qa-conformance-test.log`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | rust/ | 0 final | formatting drift exited 1 before `cargo fmt --all`; corrected |
| `cargo clippy --all-targets --all-features -- -D warnings` | rust/ | 0 | all targets/features checked |
| `cargo test` | rust/ | 0 final | 648 passed, 0 failed, 12 ignored |
| `cargo deny check` | rust/ | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test -p octipus-tools --test git_boundaries` | rust/ | 0 | 7 passed |
| `cargo test -p octipus-tools --test git_parity` | rust/ | 0 baseline | 2 passed, 1 ignored before QA edits; final workspace run: 3 passed, 2 ignored |
| `RECORD_GIT_FIXTURE=1 cargo test -p octipus-tools --test git_parity rust_matches_node -- --exact` | rust/ | 0 | 1 passed; comparison succeeds before writing Node fixture |
| `cargo test -p octipus-tools --test git_parity quoted_local_receivers_are_hardened_or_refused -- --exact` | rust/ | 101 → 0 | 1 failed before fix, 1 passed afterwards |
| `cargo test -p octipus-tools --test git_parity benchmark_local_reads -- --exact --ignored --nocapture` | rust/ | 0 | 1 passed; one explicit diagnostic run |
| `npm test` | conformance/ | 0 | 205 passed, 0 failed |
| `npm run lint` | conformance/ | 0 | 53 files checked |
| `npm run typecheck` | conformance/ | 0 | no diagnostics |
| `npm run coverage` | conformance/ | 0 | HTTP 212/796; WS 4/26 + 6/24; MCP 88/88 |
| `git apply --check docs/plans/upstream/git-local-receiver-whitespace.patch` | repo root | 0 | shape/application check only |
| `git diff --check` | repo root | 0 | no whitespace errors |

The temporary whole-world quoted-path `cargo test -p octipus-tools --test
git_parity` run exited 101 (2 failed, 2 ignored): live Node/Rust still agreed,
but both violated the ordinary-path fixture. It led to the permanent targeted
regression and Rust fix above, not a relaxed fixture. The first full workspace
run also exited 101 in `git_parity`: QA extended the runtime-read fixture
before that already-running baseline reached it. Its wrapper reported
`Error: Execution timed out after 300000 ms`; durable `get_agent_activity`
records the actual exit 101. That invalidated baseline is superseded by the
settled-tree full run, whose saved actual exit code is 0.

The optional benchmark ran once: 30 local status/diff/log reads, including
peer process startup, measured Node 896.438905 ms and Rust 131.238520 ms.
Answers and trees matched. No wall-clock assertion, production latency claim,
or memory measurement. No Rust line/branch coverage percentage was collected;
the coverage figures above are contract-operation coverage. npm emitted the
non-blocking warning `Unknown env config "store-dir"`.

After the final suite, `docker ps -a` filtered by `octipus-rust-test=1` and
`octipus-conformance=1` both exited 0 with empty output. No test container
remains; no `octipus-arena-*` container was touched.

### Acceptance and proxy table

- Scripted Node-peer answers and resulting repositories: met, 93 operations.
- Egress refusals equal Node: met for the existing and added policy corpus.
- Four Rust gates exit 0: met on the final tree; conformance gates also pass.
- Proxy table unchanged. Git is a library group, not a native API group;
  tool execute remains filesystem-only. Thus the Node quoted-path defect
  remains reachable through proxied git calls until its upstream fix lands.

### Open deviations

The implementation handoff's execution-environment/tool-home, older-git,
non-string, malformed-file-URL and egress-evaluator limitations remain.
Closed 2026-11-30: quoted local receivers (known issue 22) are guarded in
Node too since upstream PR #600 (`78e82e23`) was merged into `rust-port`;
decision item `0f600298-4dae-4f39-baa6-3e72538781bf` no longer applies. Coordinator should
still order existing evaluator item `6345a944` before shell item `a53b156f`.

### Item #53: code review by the root coordinator (2026-11-27)

The pipeline's Code Review stage for item #53 (git tool group) was refused by the provider ("flagged for possible cybersecurity risk", known issue #12). The stage's saved progress showed only that the Rust checks were green and recorded no findings. The root coordinator did the review.

**Finding (blocking, fixed in `1ef25932`):** the repository configuration was read with `git config --list --show-scope` and parsed line by line. git prints values raw, so a value containing a newline (`[foo] bar = "x\nglobal\tgpg.program=…"`) adds a forged line that looks like operator configuration. `neutralizing_args` resets the repository's own program settings and then restores the operator's values, so the forged program would be passed as `-c gpg.program=…` (or `credential.helper`, `core.sshcommand`, …) and run. Confirmed with real git: the forged `global credential.helper=…` line appears in the listing. `repo_config` now uses `-z`, and `parse_config_listing` reads NUL-separated records. Bare keys are kept with an empty value instead of being dropped. The regression test `newline_in_a_repo_value_cannot_forge_operator_config` (real git) fails on the old parser. Node had the same flaw; upstream PR #601 (`43737818`) fixed it and is merged into `rust-port` (2026-11-30).

**Checked, no finding:**
- Every run passes `core.hooksPath=/dev/null`, `core.fsmonitor=false`, `core.pager=cat`, `core.editor=true`, `sequence.editor=true` and `protocol.ext.allow=never`.
- `diff` uses `--no-ext-diff --no-textconv`, and `log` uses a fixed format with no patch output.
- `stash` only accepts `save`/`pop`/`list`/`drop`.
- `GIT_CONFIG_*` is stripped from the environment.
- Keys that cannot be switched off (`core.gitproxy`, `core.alternaterefscommand`, `remote.*.vcs|uploadpack|receivepack`, `gpg.ssh.defaultkeycommand`, `hook.*.command|event`) are refused.
- Credential helpers, filter drivers, `core.sshcommand`, `core.askpass`, the `gpg.*` programs, `merge.*.driver`, the submodule settings and interactive `pull.rebase` are neutralised.
- Local push receivers are vetted, including paths with spaces (`8bafd282`; Node fixed by upstream PR #600, `78e82e23`, merged 2026-11-30).

**Open (already tracked):** the egress policy evaluator is not ported (item 3e-4b), so git routes stay proxied to Node. SSH and sandbox execution environments, and git older than 2.26, are not supported.

**Checks (all at `1ef25932`):**

| Command | Cwd | Exit | Result |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 649 passed, 0 failed, 12 ignored (includes the live Node git parity test) |
| `npm run test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | |

Verdict: no open blocking finding after `1ef25932`. The item proceeds to QA.

## Item #54 handoff: 3e-5 profiles tool group (tasks, notes, knowledge split off) — 2026-11-27

### Completed scope

Item #54 named four tool groups. Their Node sources total about 1,900 lines
and reach into embeddings, the Yjs `DocHub`, the knowledge graph, the file
indexer and the in-process task event bus. This stage therefore delivers the
`profiles` group and the database-backed Node-peer parity pattern. The other
three groups are split into new plan items 3e-5b tasks (`770527e1`), 3e-5c
notes (`872c410d`) and 3e-5d knowledge (`11a4c485`), each with acceptance
criteria.

- `octipus-tools::profiles` (`rust/crates/octipus-tools/src/profiles.rs`):
  `Profiles::new(PgPool)` ports the eight handlers of
  `src/tools/profiles/index.ts` over `ProfileRepository`. It keeps Node's
  schemas, permission (`manage`, ALLOW), answers, key order and error texts,
  the millisecond cut of a `Date`, `requireRealUserId` and the
  `resolveAttendeeLinks` backfill on create (ghost `knowledge_links` edges of
  the slug bind to the new profile in the personal scope; tagged edges are
  left alone; a failure is logged, not answered). Handlers block on the
  runtime from the blocking pool, as `middleware::run_handler` calls them.
  `octipus-rag` is a new path dependency (for `slugify`).
- Known issue 23 (new): Node's by-id profile calls acted on any user's
  profile. Rust scopes them to the caller; Node does too since upstream
  PR #602 (`922463d6`, merged into `rust-port` 2026-11-30). Known issue 10 applied here too:
  a malformed id answers `Profile not found.`, and a database error answers
  `Profile query failed.` instead of Drizzle's `Failed query: …`.

### Verification

Logs (git-ignored): `conformance/runs/i54/`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test` | `rust/` | 0 | 655 passed, 0 failed, 12 ignored (640 before: +2 unit, +4 `profiles_parity`, plus tests added since #53) |
| `RECORD_PROFILES_FIXTURE=1 cargo test -p octipus-tools --test profiles_parity rust_matches_node` | `rust/` | 0 | 1 passed |
| `cargo test -p octipus-tools --test profiles_parity` | `rust/` | 0 | 4 passed |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | 14 + 205 pass; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native groups unchanged |

- `tests/profiles_parity.rs::rust_matches_node` copies one migrated database
  (Docker, label `octipus-rust-test=1`) twice, applies one seed to each copy
  (three users, four profiles including null `facts`/`is_user_profile` and a
  microsecond timestamp, four `knowledge_links` edges), then runs 36 calls
  through Node's handlers (`tests/profiles-peer.ts`, captured at
  registration) and through `Profiles`. Answers and the resulting
  `profiles`/`knowledge_links` rows are equal. New ids and fresh times are
  masked, and seeded times are kept. The calls cover every handler's results
  and refusals: missing parameters, the user-profile duplicate, `ILIKE`
  wildcards, fact replace and remove, the meeting-link backfill
  (`linkedMeetings: 2`), delete twice, and `system`/empty callers.
- Two bugs that showed up while building the test were fixed before the
  first green run: a seed collision, and a missing `::uuid` cast on
  `to_id`. The cast bug had hidden the backfill because its error is only
  logged. The comparison caught it (`linkedMeetings` missing on op 10).
- The live test also runs the deviation calls on Node and asserts that the
  defects are still there: Node returns another user's profile and updates
  it, and leaks `Failed query`. `rust_fixes_node_defects` asserts Rust's
  `Profile not found.` for 7 calls and unchanged rows.
- `fixtures/profiles.json` (Node's answers and rows) is replayed by
  `rust_matches_the_recorded_fixture` without Node.
  `fixture_is_not_degenerate` checks that every outcome is present.

No push, no GitHub action. Test containers are removed on drop.

### Proxy table

Unchanged. `Profiles` is not registered on a native route. The native
tool-execute route stays filesystem-only.

### Deviations (open)

- Known issues 23 and 10, as above (deliberate).
- A truthy non-boolean `is_user_profile` counts as `true`. Node hands it to
  Postgres' boolean parser, which accepts `yes` and rejects `abc`.
- Non-string argument values: numbers and booleans are stringified as
  JavaScript does. Objects and arrays become JSON, where Node gives
  `[object Object]` or an array literal (`ponytail:` in the source). Fact
  keys compare as JSON values: `1.0` and `1` differ, where JavaScript's
  `!==` treats them as equal.
- `update_profile` now needs a real caller id (scoping), where Node updated
  without one.
- Not done in this item: tasks, notes and knowledge (items 3e-5b/c/d).

## Item #54 independent QA handoff — 2026-11-27

QA covers the profiles slice delivered in `fccd3a0f`. The original 36-call
Node-peer comparison and recorded replay pass; nine additional calls compare
Unicode, quotes, ID precedence, empty updates and isolation, with equal
answers and final database snapshots. Added two unit regressions, five
integration regressions and an opt-in lookup benchmark. Closed-pool tests
exercise error sanitization and prove malformed IDs and invalid principals
short circuit before SQL. Null-fact round trips preserve unrelated rows.
No production behavior or recorded baseline changed.

Exact commands, exit codes, counts, benchmark results, coverage and limits:
`rust/QA-item54.md`. Full workspace baseline: 655 passed, 0 failed, 12 ignored.
Final workspace: 662 passed, 0 failed, 13 ignored; `cargo test` exits 0.
Format, pedantic clippy and cargo-deny each exit 0. The lookup benchmark
passes separately (100 samples: p50 453.465 µs, p95 1.14045 ms; no Node
performance comparison). Both test-container label queries return empty.
The conformance test, lint, typecheck and coverage gates exit 0; contract
coverage remains HTTP 212/796, WS 4/26 + 6/24, MCP 88/88. No full-stack web
E2E or HTTP/WS differential run is claimed for this handler-only QA item.

Proxy table unchanged: profiles is not registered on a native route, and
native tool execution remains filesystem-only. Existing coercion deviations
and deliberate known-issue fixes above remain recorded; this QA does not
approve open deviations for final cutover. Tasks, notes and knowledge are
verified pending plan items `770527e1`, `872c410d`, `11a4c485`. Accepting
profiles does not certify completion of the original four-group umbrella.
Continue only under the coordinator's chosen scope. No push or GitHub action.

## Item #55 handoff: 3e-6 plan + task-state tool groups — 2026-11-27

### Completed scope

- `octipus-tools::plan` (`rust/crates/octipus-tools/src/plan.rs`):
  `Plan::new(PgPool)` ports `add_items`, `list_items` and `update_item` of
  `src/tools/plan/index.ts` with Node's schemas, descriptions, permissions
  (`read`/`write`, ALLOW), answers and error texts. It includes the
  plan-item part of `pipeline-repository.ts` that the tool calls:
  `getPlanItems`, `nextPlanOrdinal`, `addPlanItems` (with `beforeItemId`:
  pipeline row lock, insert, renumber), `updatePlanItem`,
  `clearSettledEnvironmentBlock` and `syncWorkPlan`, each write in one
  transaction as in Node. `withoutDuplicates`, `normalizeAcceptance`,
  `coordinatorCriterion` (JavaScript regex semantics via `regress`) and
  `assertNoCredentialTemplates` on the rows (the node key is not an
  argument, so the middleware check does not cover it) are ported.
- `octipus-tools::task_state` (`src/task_state.rs`): `TaskState::new(PgPool)`
  ports `list_recent_session_tasks` and `read_task_state` of
  `src/tools/task-state/index.ts` over `task-state-repository.ts`, including
  the guest rule (`space.scope` → own turns only), JavaScript limit
  clamping (a `NaN` limit means no `LIMIT`, as Drizzle drops it), the
  filter-after-limit quirk, and the 240-unit UTF-16 preview with
  `JSON.stringify` key order.
- `octipus-agent::work_plan` (`rust/crates/octipus-agent/src/work_plan.rs`):
  the stored work-plan types (read as `workPlanStateSchema.parse` reads
  them) and `project_pipeline_plan` (`projectPipelinePlan` plus the
  `reviseWorkPlan` path it uses). This is the part of item 3b-3 (`6b9df8ce`)
  the plan tool needs, done here because 3b-3 was still pending and the
  tool's database parity includes `sessions.metadata.workPlan`. Still open
  for 3b-3: `expandWorkPlanPatch`, the completed-step guard and feedback
  replies of `reviseWorkPlan`, `addPlanFeedback`, `formatWorkPlan`.
- `ToolContext` has three new fields: `pipeline_id` and `node_key`
  (`metadata.pipelineId`/`nodeKey`), and `own_turns_only` (`space.scope`
  set). Existing constructors use `..ToolContext::default()`.
  `octipus_models::js::{utf16_len, utf16_to_byte}` and the middleware's
  credential-template check are now visible to the crate that needs them.
- Known issue 24 (new): Node's no-change guard in `projectPipelinePlan`
  never holds, so every plan-item write bumps the visible plan's revision.
  Rust ports this behaviour for parity. The fix is recorded as a Rust
  requirement for when the work-plan store leaves Node parity.

### Verification

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test` | `rust/` | 0 | 674 passed, 0 failed, 13 ignored (655 at #54: +3 `plan_parity`, +6 unit, plus tests added since) |
| `RECORD_PLAN_FIXTURE=1 cargo test -p octipus-tools --test plan_parity` | `rust/` | 0 | 2 passed; the fixture test failed in that run only because it ran in parallel before the fixture file existed |
| `cargo test -p octipus-tools --test plan_parity` | `rust/` | 0 | 3 passed |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | MCP 88/88; native groups unchanged |

- `tests/plan_parity.rs::rust_matches_node` copies one migrated database
  twice and seeds each copy with two users, five sessions (plain, plan mode,
  a coordinator plan linked through `workPlanId` with pending feedback, a
  task-state room, a plan sourced by a completed pipeline), seven pipelines
  (including a failed one with a summary, a newer one that takes the
  session's plan over, an `environmentBlock` and `pendingItemEdits`), 29
  plan items (22 on one pipeline, so the projection folds into 19 steps plus
  `remaining-items`) and six `task_state` rows (microsecond times, integer
  object keys, a 390-unit preview). It runs 50 calls through Node's handlers
  (`tests/plan-peer.ts`) and through `Plan`/`TaskState`. Answers, both
  groups' handler descriptions and parameter schemas, and the
  `plan_items`, `pipelines.metadata` and `sessions.metadata` rows are equal.
  New ids are numbered by first appearance and fresh times are masked.
  `assert_projection` checks the facts the recorded result must show:
  plan-mode session untouched, linked plan updated in place with its id,
  title and pending feedback, takeover by the newer pipeline with the old
  plan moved to `previous`, the 20-step fold, prerequisites at ordinals 1
  and 2, and the cleared environment block.
- The live test also runs the deviation calls on Node and asserts that each
  one still answers `Failed query …`. `rust_fixes_node_defects` asserts
  Rust's plain answers without SQL. `fixtures/plan.json` (Node's answers,
  rows and schemas) is replayed by `rust_matches_the_recorded_fixture`
  without Node.

No push, no GitHub action. Test containers are removed on drop.

### Proxy table

Unchanged. `Plan` and `TaskState` are not registered on a native route.
They are tool groups for the native agent runtime; Node has no HTTP route
for them.

### Deviations (open)

- Known issue 10 applied: a session id or a task id that is not a uuid, or
  a fractional limit, answers `Task state query failed.` / `Task not
  found.` where Node throws `Failed query: …` with the SQL. A pipeline id
  in the context that is not a uuid answers `Plan query failed.` before any
  check. Node would answer `No items with a title were provided.` for an
  empty batch first. Pipeline ids come from the pipeline manager and are
  always uuids.
- When `planUpdateSchema.parse` rejects the projected plan (a blank title
  or goal after trimming, duplicate step ids), Rust errors with a short
  message, where Node throws a ZodError whose message is the issue JSON.
- A UTF-16 cut inside a surrogate pair keeps whole characters in Rust.
  JavaScript keeps a lone surrogate there. This affects step titles,
  evidence and details at 240, 2000 and 50,000 units, and the task preview
  at 240 units.
- The stored work plan's length limits are not checked again when it is
  read (`ponytail:` in `work_plan.rs`). A `pendingItemEdits` that is not
  an array, or whose `skip` is a string, is treated as empty. Node throws
  on the first and matches substrings on the second.
- An array or object `limit` is treated as `NaN` (no `LIMIT`). JavaScript
  coerces `[5]` to 5.

## Item #55 independent QA — 2026-11-27

Scope: the plan/task-state tool groups in implementation commit `43ddd441`.
No production behavior, Node reference, route ownership or D1–D9 decision
changed. No push or GitHub action was performed.

### Added tests

- `rust/crates/octipus-tools/src/task_state.rs`: two unit tests cover
  falsy defaults versus numeric strings, clamping of fractions/infinity,
  invalid numeric strings, empty previews, the 239/240/241 boundary and
  complete astral characters at 240 UTF-16 units.
- `rust/crates/octipus-tools/tests/plan_parity.rs`: six tests cover
  generated-id reference identity in snapshots; rejected writes leaving
  all plan/pipeline/session snapshots unchanged; projection failure
  rolling back inserts, renumbering, item changes and environment-block
  clearing; guest ownership before LIMIT and status/owner filtering after
  LIMIT, with ten additional Node-peer calls and unchanged task rows;
  closed-pool error sanitization for both groups; and a warm benchmark of
  projection/update, plan list, task list and task read.
- Database tests use separately seeded disposable Postgres containers.
  Benchmark correctness has no machine-dependent timing threshold.

### Verification

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --check` | `rust/` | 0 | clean, before and after the added tests |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | finished without lint warnings, before and after the added tests |
| `cargo test` | `rust/` | 0 | baseline command exit recovered from execution history; final rerun: 682 passed, 0 failed, 13 ignored (sum of suite summaries) |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok; before and after the added tests |
| `cargo test -p octipus-tools --test plan_parity -- --nocapture` | `rust/` | 0 | `test result: ok. 9 passed; 0 failed`; all nine also pass in the full rerun |
| `npm test` | `conformance/` | 0 | 205 passed, 0 failed; nested security suite also reports 14 passed, 0 failed |
| `npm run lint` | `conformance/` | 0 | checked 53 files, no fixes applied |
| `npm run typecheck` | `conformance/` | 0 | no TypeScript errors |
| `npm run coverage` | `conformance/` | 0 | native-group ratchet passes; counts below |

The existing 50-call live Node peer still gives equal answers, handler schemas
and plan-item/pipeline/session snapshots. The recorded fixture also passes.
The additional ten-call task boundary comparison agrees with Node. Both item
#55 acceptance criteria are met: Node-peer answer/DB parity and four green
Rust gates.

Warm performance sample: 25 update/projection + plan-list + task-list +
task-read cycles (100 calls), warmup excluded, took 342.537715 ms. This is
observational Rust timing, not a Node/Rust latency comparison.

The initial baseline wrapper reported `Error: Execution timed out after
300000 ms`; its nested `shell__run` finished afterward. `get_agent_activity`
recovered that command's actual `code: 0`, status `ok`. The final full rerun
used a background command and durable files to avoid losing evidence. They
are archived as `conformance/runs/item55-qa-cargo-test.log` and
`conformance/runs/item55-qa-cargo-test.exit.log` (exit file contains `0`).
Nonblocking output: npm's `Unknown env config "store-dir"` warning and
Postgres migration NOTICE messages for absent constraints. No fixture was
re-recorded; the prior implementation handoff's recording-run warning did
not recur in either fresh parity run.

After the full rerun, both `docker ps -a` checks filtered by
`octipus-rust-test=1` and `octipus-conformance=1` exited 0 with empty stdout.
All stage-created containers are gone; arena containers were not touched.

### Proxy table, coverage and limits

Proxy table unchanged. These tool groups have no newly native route. No
conformance fixture was re-recorded, and this stage does not claim an HTTP
compare or a full-stack web E2E run. The coverage ratchet reports HTTP
212/796 (26.6%), WS client-to-server 4/26 (15.4%), WS server-to-client 6/24
(25.0%), MCP 88/88 (100%); native-group coverage passes. No instrumented
Rust line/branch coverage was collected.

No new product defect was reproduced. Existing item #55 deviations remain:
sanitized error differences, short projection validation errors, whole-code-point
UTF-16 truncation, incomplete stored-plan validation/malformed pending-edit
handling, and array/object limit coercion. Known issue 24 (revision bump on
every sync) and the remaining coordinator work stay with item 3b-3, not this
QA item.

## Item #56 handoff: 3f wave-2 tools — scheduling group (others split off) — 2026-11-27

### Completed scope

Item #56 named six tool groups (about 2,000 lines of Node, plus the
monitor service, the vault, the documents subsystem, the artifacts library
and network search providers behind them). This stage delivers the
`scheduling` group with the Node-peer database parity pattern of items #54
and #55. The other five groups are new plan items: 3f-2 monitor
(`d0b6b649`), 3f-3 data (`1ada30c0`), 3f-4 documents (`604785f4`), 3f-5
artifacts (`f7829c34`, after 3b-4 `844aa875`) and 3f-6 websearch
(`1beb43b0`), each with acceptance criteria.

- `octipus-tools::scheduling` (`rust/crates/octipus-tools/src/scheduling.rs`):
  `Scheduling::new(PgPool)` ports the five registered handlers of
  `src/tools/scheduling/index.ts` (`list_hooks`, `create_hook`,
  `update_hook`, `delete_hook`, `toggle_hook`; the manifest lists four, Node
  registers five) over `HookManager`'s CRUD as SQL. It keeps Node's
  schemas, descriptions, permissions (`read` ALLOW, `write` ASK), answers,
  key order and error texts: the config each action builds, `next_run_at`
  from the cron expression on create, the `scheduledAt`-then-cron
  recomputation on update (for any trigger type, as Node does), the
  server-owned `trigger_config` keys kept from the row in the same
  `UPDATE`, `!== undefined` versus truthiness per field, `Invalid time
  value` for an unparsable next run, and `Date.prototype.toString` in the
  create message. Values are bound as JSON and read back with `#>> '{}'`
  so Postgres parses them as it parses node-postgres' text (`"no"` is a
  boolean, `null` clears a column).
- `octipus-tools::cron_date`: the `getNextCronDate` port moved here from
  `octipus-api/src/routes/recurring_tasks.rs` (with its Node-vector test)
  so the tool group, the cron loop and `/api/recurring-tasks` share one
  implementation. `octipus_models::js::parse_int` is the shared
  `parseInt(text, 10)`; the API's `js_parse_int` delegates to it.
- Node's `HookManager` reloads an in-process hook cache after each write.
  Rust has none: the cron loop reads rows every tick, and event fan-out
  stays with Node's cache until the hook manager goes native. A Rust-side
  write of an event hook is invisible to Node's fan-out until Node reloads
  (consistency audit `20a34fbe`). Not reachable yet: `Scheduling` is not
  registered on a native route or in a native agent runtime.

### Verification

Logs (git-ignored): `conformance/runs/i56/`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test` | `rust/` | 0 | 690 passed, 0 failed, 13 ignored (682 at #55 QA: +5 `scheduling_parity`, +3 unit); `scheduling_parity` 5 passed |
| `RECORD_SCHEDULING_FIXTURE=1 cargo test -p octipus-tools --test scheduling_parity rust_matches_node` | `rust/` | 0 | 1 passed |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native groups unchanged |

- `tests/scheduling_parity.rs::rust_matches_node` copies one migrated
  database twice and seeds each copy with three users and five hooks (a
  schedule hook with server-owned `heartbeatDayKey`/`watchState` keys and a
  microsecond `last_executed_at`, a disabled `spawn_agent` hook with an
  error, another user's webhook, a one-shot with `scheduledAt` in 2099, a
  hook to delete). It runs 29 calls through Node's handlers
  (`tests/scheduling-peer.ts`) and through `Scheduling`: every handler's
  results and refusals (missing parameters, `Not authorized`, `Hook not
  found`, the invalid `*/0` cron, an empty list, `null` clearing
  `description` and setting `notifyMessage: null`, `enabled: "no"`, the
  unknown tool). Answers and all `hooks` columns are equal; new ids are
  numbered by first appearance, fresh times and `Date.toString` text are
  masked, seeded times are kept. `assert_semantics` checks that the cron
  change kept the server-owned keys and that the stored `scheduledAt`
  won over a new cron expression.
- The live test also runs the five deviation calls on Node and asserts that
  each still answers `Failed query …`. `rust_fixes_node_defects` asserts
  Rust's plain answers and unchanged rows. `fixtures/scheduling.json` is
  replayed by `rust_matches_the_recorded_fixture` without Node, and a
  closed pool proves no SQL reaches an answer.
- The first full `cargo test` run exited 101 on an unrelated flake:
  `git_parity::rust_matches_node` op 15, where the commit's short hash was
  `efbcaeb`. Letters only, so the hash mask (which needs a digit to spare
  English words) left it unmasked on one side. The mask now also takes a
  hex word in a hash position (after `[main ` or at a line start). The
  recorded git fixture still replays unchanged. After that fix, the rerun
  above exited 0.
- The Node peer runs on this process's local zone (TZ passed through, the
  host zone otherwise), so both sides compute cron times on the same wall
  clock. Cron arithmetic itself is pinned by `cron_date`'s Node vectors.

No push, no GitHub action. Test containers are removed on drop.

### Proxy table

Unchanged. `Scheduling` is not registered on a native route. Node has no
HTTP route for this tool group (hooks over HTTP are `/api/hooks` and
`/api/recurring-tasks`).

### Deviations (open)

- Known issue 10 applied: a hook id that is not a uuid answers `Hook not
  found` where Node throws `Failed query: …`; a non-uuid caller, an unknown
  trigger or action enum value and any other database error answer `Hook
  query failed.`.
- The create message's `Date.toString` zone name is ICU's long name. Rust
  knows only UTC's (`Coordinated Universal Time`); other zones get the bare
  `GMT±hhmm` (`ponytail:` in the source). The parity mask accepts both.
- A stored `scheduledAt` is parsed as RFC 3339 only; JavaScript's `Date`
  also takes date-only and zone-less forms. Others answer `Invalid time
  value` in Rust.
- A non-string `cron_expression` is stringified before parsing; Node throws
  `cronExpr.trim is not a function`. Object or array argument values bound
  to text columns are JSON with Postgres' spacing where node-postgres sends
  compact JSON. A stored `triggerConfig`/`actionConfig` that is not an
  object is spread as `{}`; JavaScript spreads a string's characters.
- `updated_at` is the database's `now()`; Node writes its own clock's
  millisecond `Date`.
- Not done in this item: monitor, data, documents, artifacts, websearch
  (items 3f-2 to 3f-6).

## Item #56 independent QA — 2026-11-27

Scope: scheduling at `680d15e1`, plus its cron extraction and git fixture
mask fix. The other wave-2 groups remain separate items. No native route
or proxy-table entry changes in this stage.

### Added tests

- `rust/crates/octipus-tools/tests/scheduling_parity.rs`: seven additional
  live Node/Rust calls check cross-user update/delete/toggle refusals,
  authorization before invalid-cron evaluation, failed create/update
  atomicity and absent-id toggle/delete. Both databases are isolated copies
  of a migrated throwaway database. Full rows (including exact
  `updated_at`, without masks) must be unchanged after the refusal batch.
- The same file adds an opt-in 30-call list-hooks benchmark that checks
  equal answers and final rows, with no flaky wall-clock threshold.
- `rust/crates/octipus-tools/src/cron_date.rs`: two unit tests exercise
  minute-step rollover at year-end, leap/non-leap February boundaries,
  an exact scheduled minute, zero/invalid steps, TimeClip overflow,
  the zero-interval fallback and JavaScript whitespace. Fixed clocks avoid
  dependence on host time and timezone. These test local-wall-clock
  arithmetic, not the existing DST conversion deviation.
- `rust/crates/octipus-tools/tests/git_parity.rs`: a regression test checks
  letter-only hashes at commit/hash positions, prose retention, short
  tokens and uppercase text. Live and recorded git fixture tests pass
  without re-recording either fixture.

### Verification

All commands below run in `rust/` unless prefixed with `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test scheduling_parity` (baseline, before edits) | 0 | 5 passed, 0 failed |
| `cargo test -p octipus-tools --lib cron_date` | 0 | 3 passed, 0 failed |
| `cargo test -p octipus-tools --test scheduling_parity -- --include-ignored --nocapture` | 0 | 7 passed, 0 failed; existing 29-call parity plus seven new refusal calls give zero diff |
| `cargo test -p octipus-tools --test git_parity` | 0 | 4 passed, 0 failed, 2 ignored; recorded fixture unchanged |
| `cargo test` | 0 | 694 passed, 0 failed, 14 ignored across 62 test summaries |
| `cargo fmt --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | final run clean |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `conformance/`: `npm test` | 0 | 205 passed, 0 failed |
| `conformance/`: `npm run lint` | 0 | Checked 53 files; no fixes applied |
| `conformance/`: `npm run typecheck` | 0 | no diagnostics |
| `conformance/`: `npm run coverage` | 0 | HTTP 212/796; WS 4/26 + 6/24; MCP 88/88; native group ratchet passes |

The first Clippy run exited 101 on new test code: `strict comparison of
f32 or f64` and `item in documentation is missing backticks`. Exact
integer-millisecond comparisons now have a narrowly scoped, documented
`float_cmp` allowance; the documentation token is fixed. The rerun above
exited 0. Conformance npm commands warn `Unknown env config "store-dir"`.

Diagnostic benchmark: 30 hook reads including Node peer startup took
Node 1.183195084 s and Rust 21.42859 ms. This is a batch/startup measurement,
not production API latency or a general performance guarantee.

Instrumented Rust line/branch coverage was not run. Contract coverage
numbers above are unchanged. Existing scheduling/date parsing, clock,
in-process cache and SQL-error deviations remain as documented; this QA
stage adds no deviation. No implementation defect reproduced by the added
tests. No push or GitHub action.

Full workspace log and actual exit code are saved under
`conformance/runs/i56/qa-cargo-test.log` and `qa-cargo-test.exit`
(git-ignored); conformance stdout is `qa-conformance-test.log` there.
After completion, `docker ps -a --filter label=octipus-rust-test=1`
and the corresponding network-label query both returned empty (exit 0).
All test containers were removed; no arena containers were touched.

## Item #56 review fix: JavaScript number serialization — 2026-11-27

Review found that `create_hook` with `max_executions: 3.0` succeeded in
Node but failed in Rust: `scheduling.rs` bound parameters with serde's
`Value::to_string`, which writes `3.0`, and `('3.0')::integer` is a
Postgres error. Node binds `JSON.stringify` output, where every integral
number is an integer (`3`). `param` now uses
`octipus_models::js::stringify`, and the jsonb binds (`trigger_config`,
`action_config`, also on update) go through it too, so `agentPrompt: 2.0`
is stored as `2` as in Node instead of a `2.0` numeric.

The parity op list gained two hooks: `max_executions: 3.0` with a numeric
`agent_prompt: 2.0`, and `max_executions: 3e0`. The live Node-peer
comparison passed and `fixtures/scheduling.json` was re-recorded from Node
with `RECORD_SCHEDULING_FIXTURE=1`; both rows store `max_executions` 3 and
the jsonb holds `"agentPrompt": 2`. The re-record adds these two hooks; ids
numbered after them and the listed hook order shift accordingly. No new deviation; proxy table and
native route registry unchanged; scheduling stays unregistered.

## Item #57 handoff: 3g-1 wave-3a tools — github group (others split off) — 2026-11-27

### Completed scope

Item #57 named seven tool groups (about 3,500 lines of Node plus the
browser egress proxy, the image-generation lane, model vision calls and
screenshot capture behind them). This stage delivers the `github` group
with the Node-peer parity pattern of item #53 (git). The rest are new plan
items, each with acceptance criteria: 3g-1b docker (`d9eb3b8f`), 3g-1c
imagegen + vision/visual (`d0397ced`), 3g-1d browser + browser-ext with
chromiumoxide (`22abd7e8`), and 3g-1e github in spaces and execution
environments (`ca506efd`).

- `octipus-tools::github` (`rust/crates/octipus-tools/src/github.rs`):
  `Github::new()` / `Github::with_egress(judge)` ports all 33 handlers of
  `src/tools/github/index.ts` with Node's schemas, descriptions,
  permission actions (`read` ALLOW; `write`, `manage`, `delete` ASK) and
  answers. Like GitHubTool's `registerTool` wrapper, every call first runs
  `validateGhArgs` (the 24 argument rules in Node's table order, with
  Node's `ToolNotExecutedError` versus plain `Error` split). Under an egress
  policy it then judges the host a string `repo` names (or gh's default
  host: `GH_HOST`, else the single host in gh's `hosts.yml`, else
  `github.com`). `repo_clone` also judges the clone URLs gh will fetch:
  `gh repo view`, then `git_protocol` for the host (port kept), then a
  fork's parent. Handlers keep Node's truthiness and `??` distinctions,
  `JSON.parse` number and key order (`js::normalize`), `undefined` fields
  dropped from answers, `Buffer.from(…, 'base64')`'s lenient decoding,
  `encodeURIComponent`, the UTF-16 200k diff cap and `tailLines`.
- `runGh`: `gh` runs with the host environment minus credentials, with
  `GH_TOKEN`, `GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN` and
  `GITHUB_ENTERPRISE_TOKEN` kept. The caller's `GIT_CONFIG_*` entries are
  dropped, `GIT_PAGER=cat` is set and the six hardened git settings go in
  as `GIT_CONFIG_KEY/VALUE_0..5`. The error is the trimmed stderr, or
  `gh command failed with code N`; `pr_checks` accepts exit codes 1 and 8.
- `git.rs`: `egress_denied` and `enforce_git_remotes` take the tool name
  (Node's egress subject names `github` for a `repo_clone` refusal);
  `child_env_keeping(keep)` is `buildChildEnv`'s `keep`; `js_string` is
  crate-visible. Git behaviour is unchanged (`git_parity` live + fixture
  pass).

### Verification

Logs (git-ignored): `conformance/runs/i57/`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test` | `rust/` | 0 | 701 passed, 0 failed, 15 ignored, 63 summaries (694 at #56 QA: +5 unit, +2 `github_parity`); `git_parity` 4 passed |
| `RECORD_GITHUB_FIXTURE=1 cargo test -p octipus-tools --test github_parity` then without the variable | `rust/` | 0 | `rust_matches_node` and `rust_matches_the_recorded_fixture` pass |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | 205 passed; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native groups unchanged |

- `tests/github_parity.rs::rust_matches_node` runs 118 calls plus the
  manifest through Node's handlers (`tests/github-peer.ts`, which captures
  GitHubTool's wrapped handlers by replacing `BaseTool.prototype.registerTool`
  before initialisation, so the argument rules and egress judgement run as in
  Node) and through `Github`. Both sides run in an isolated child
  environment against one fake `gh` (a python3 script first on PATH). The
  fake answers by rules and logs each argv with the gh-relevant environment.
  Answers are equal for all 119 entries; the 72 gh runs are equal in argv
  and environment. `assert_gh_environment` checks that every run kept
  `GH_TOKEN`, did not see `OCTI_TEST_SECRET` or the caller's
  `GIT_CONFIG_*`, and had the six hardened settings and `GIT_PAGER=cat`.
- Covered: every handler, each argument rule's refusal (repo forms, safe
  integers, limit, lines, enums, ref names incl. `..`/`.lock`/`@`/spaces,
  head `owner:branch`, org, name, workflow, thread_id, path), missing
  required parameters, the gh stderr and silent-failure errors, get_file's
  base64/dir/raw-blob/no-content/escape paths, the review-thread summary,
  review comments and replies, thread resolve/reopen, pr_checks exit codes
  8/1/2, job_log clamping and failed-only defaults, milestones, and ten
  egress-policy calls (named host, gh's default host from `hosts.yml`, URL,
  scp and `ext::` clone repos, a denied fork parent, ssh protocol with a
  port).
- The fixture (`fixtures/github.json`, 105 KB) stores strings over 4096
  characters as length plus SHA-256 (the 200k capped diff);
  `rust_matches_the_recorded_fixture` replays it without Node.
- The first live run failed: Node's peer exited before stdout drained, so
  the JSON was truncated at 73,728 bytes. The peer now exits in the write
  callback. The first workspace Clippy run exited 101 on `format_collect` in
  the new test; fixed, and the rerun exited 0.

No push, no GitHub action (the fake gh answered every call). No containers
created; `docker ps -a --filter label=octipus-rust-test=1` is empty.

### Proxy table

Unchanged. `Github` is not registered on a native route or in a native
agent runtime. Node has no HTTP route for this tool group.

### Deviations (open)

- No space or execution-environment support (item 3g-1e `ca506efd`): a
  space session in Node refuses without the space's own GitHub connection
  and never uses the host gh login; Rust has no space field in
  `ToolContext` and would use the host's. The group must not be registered
  for space sessions before 3g-1e.
- Egress is judged by name through `EgressJudge`; Node also resolves the
  host and judges its addresses (`lookup` + `enforceEgress`). The judge
  owns DNS when the policy evaluator goes native (as for git).
- Non-JSON gh output answers `gh did not answer JSON: …` (serde's text)
  where Node throws V8's `SyntaxError` text; empty output matches Node
  (`Unexpected end of JSON input`). A non-object element in `pr_checks`,
  a non-array milestone list or review-thread `nodes`, or `null` graphql
  data is skipped/defaulted where Node throws a `TypeError`.
- Text arguments that are not strings (a numeric `title`, `body`, `path`)
  are stringified; Node's `spawn` throws `ERR_INVALID_ARG_TYPE` and
  get_file throws `args.path.replace is not a function`.
- `capText` cuts at a UTF-16 boundary rounded to a whole character; Node's
  `slice` can leave a lone surrogate.
- `checkAvailability` (`gh auth status`) is not ported; availability
  belongs to the registry item.
- Not done in this item: docker, imagegen, vision/visual, browser,
  browser-ext (items 3g-1b to 3g-1d).

## Item #57 independent QA: GitHub boundaries and child environment — 2026-11-27

Added six tests (three unit tests, two Node-peer integration tests and one
opt-in diagnostic benchmark). Production behavior and the recorded fixture
are unchanged.

- `rust/crates/octipus-tools/src/github.rs`: inclusive limit and length
  boundaries, unsafe numeric ids, all 24 constrained arguments rejecting
  booleans/arrays/objects (72 cases), Unicode contents-path/ref encoding,
  UTF-16 caps at whole-character boundaries and mixed-newline log tails.
- `rust/crates/octipus-tools/tests/github_parity.rs`: 16 invalid boundary
  scenarios produce the same Node/Rust errors and never spawn gh; ten valid
  scenarios compare answers, argv and environment, including maximum safe
  integer ids, Unicode whitespace, maximum login/repo/workflow lengths,
  Unicode titles and multiline bodies containing literal shell syntax.
  The original 118 calls plus manifest still match Node and the fixture.
- Every logged gh execution now checks all six hardened git setting names
  and values, not only `core.hooksPath`. An injected caller setting at
  `GIT_CONFIG_KEY/VALUE_7` must disappear. Every peer uses the existing
  isolated HOME and fake gh first on PATH; no live GitHub API is used.
- `benchmark_fake_gh_read_flow` is ignored by default and has no timing
  threshold. Its one explicit run observed 25 fake `repo_view` calls in
  810.827725 ms (32.433109 ms/call), including child startup. This is a local
  fake-CLI diagnostic, not production latency or a Node/Rust speed comparison.

Commands below run in `rust/`, except the four conformance commands.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test github_parity` | 0 | 4 passed, 0 failed, 2 ignored; both original comparisons and both new boundary comparisons pass |
| `cargo test -p octipus-tools --lib github::tests` | 0 | 8 passed, 0 failed |
| `cargo test -p octipus-tools --test github_parity benchmark_fake_gh_read_flow -- --ignored --exact --nocapture` | 0 | 1 passed, 0 failed; timing above |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | no findings |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test` | 0 | 706 passed, 0 failed, 16 ignored across 63 test summaries |
| `conformance/`: `npm test` | 0 | 205 passed, 0 failed |
| `conformance/`: `npm run lint` | 0 | Checked 53 files; no fixes applied |
| `conformance/`: `npm run typecheck` | 0 | no diagnostics |
| `conformance/`: `npm run coverage` | 0 | HTTP 212/796; WS 4/26 + 6/24; MCP 88/88; native group ratchet passes |

The first expanded parity run exited 101: a test assertion checked only
top-level errors, but missing `number` returns the same `result.error`
envelope on both peers. The assertion now accepts that existing contract;
the rerun exits 0. No implementation defect was reproduced. npm still warns
`Unknown env config "store-dir"`. Instrumented Rust line/branch coverage was
not measured; contract coverage is unchanged.

The earlier interrupted QA run had no full-suite exit result. In this retry,
the initial full run exited 0; the final run has its own log and exit file
under `conformance/runs/i57/qa-final-cargo-test.{log,exit}` (git-ignored).
Conformance test stdout is `qa-conformance-test.log` in that directory.

Proxy table and native route registry are unchanged. GitHub remains
unregistered in the native runtime. All deviations in the preceding handoff
remain open, especially space/execution-environment authority (3g-1e),
DNS ownership, malformed gh responses, non-string free text, UTF-16 surrogate
cuts and registry availability. No push or GitHub action.

After the final gate, `docker ps -a --filter label=octipus-rust-test=1`,
`docker network ls --filter label=octipus-rust-test=1` and
`docker ps -a --filter label=octipus-conformance=1` all return empty with
exit 0. Test containers and networks were removed; no arena containers were
touched.

## Item #57 review fix: default-host egress for repo-less GitHub handlers — 2026-11-27

Review of `4a5e6161` reproduced an egress bypass shared by Node and Rust:
GitHubTool's wrapper judges a host only when `args.repo` is a string, so
`repo_list`, `repo_create` and `pr_resolve_thread` (no `repo` argument) ran
gh against its default host (`GH_HOST`, the single `hosts.yml` host, else
`github.com`) even under a deny-all policy.

- `rust/crates/octipus-tools/src/github.rs` (`Tool::run`): with an active
  egress judge every call is judged; a call without a string `repo` is
  judged against `default_gh_host()`, the host gh contacts. Non-string
  `repo` values are still refused by the argument rules first.
- `rust/crates/octipus-tools/tests/github_parity.rs`:
  `repo_less_handlers_judge_the_default_host` runs the three handlers under
  a deny-all policy (Rust side only) and asserts the egress refusal for
  `ghe.example:443` and an empty gh log; an allow rule for the default host
  still launches gh once.
- The recorded fixture and `rust_matches_node` are unchanged and still pass:
  no Node parity scenario exercises a repo-less handler under a policy.

**Deviation (security, intentional):** under a policy that refuses gh's
default host, Node runs the three repo-less handlers; Rust refuses them with
the standard egress error. Node (`src/tools/github/index.ts:211`) stays
frozen; no upstream patch was written in this stage. Fixing Node would need
a patch under `docs/plans/upstream/` and a user decision.

| Command | cwd | Exit | Result |
|---|---|---|---|
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 707 passed, 0 failed, 16 ignored, 63 summaries; log `conformance/runs/i57/fix-cargo-test.log`, exit in `fix-cargo-test.exit` |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | `conformance/` | 0 / 0 / 0 / 0 | mcp 88/88; native groups unchanged |

Proxy table and native route registry unchanged. GitHub stays unregistered
for space sessions until 3g-1e. No push, no GitHub action, no containers.

## Item #58 (3g-1b): docker tool group — 2026-11-27

Ported `src/tools/docker/index.ts`, `compose-policy.ts` and the argv
conventions of `src/security/docker-isolation.ts` to
`rust/crates/octipus-tools/src/docker.rs` (`Docker`, `DockerConfig`), over
the `docker` CLI with the credential-free child environment, a per-call
deadline (SIGTERM, SIGKILL after 5 s) and the `docker_project_owners`
reservation (`claimDockerProject`, advisory lock, ownership never transfers).
The raw Compose file is parsed with `yaml-rust2` (js-yaml 5 behaviour: empty
stream, several documents and duplicate keys are invalid). `ToolContext` gained
`workspace_id`, `account_authority` and `host_services` (the caller resolves
the execution environment; that resolution is not ported here).
`WorkspaceFs::refusal_message` gives Node's `WorkspaceFsError` texts.

- `rust/crates/octipus-tools/tests/docker_parity.rs` + `docker-peer.ts`:
  122 ops (manifest, every handler, every compose-policy refusal, raw and
  normalised configuration checks, `.env`, ownership, claims, account and
  host-services paths, isolation on/off) against a fake `docker` on PATH and
  one migrated Postgres per side. Answers, 208 logged docker runs (argv, cwd,
  captured snapshot files and modes) and `docker_project_owners` rows are
  equal between Node and Rust. `fixtures/docker.json` replays without Node
  (`rust_matches_the_recorded_fixture`).
- `docker_runs_past_their_deadline_are_terminated` (Rust only: the remaining
  milliseconds in the message are not deterministic).

**Deviations:**
- Security, intentional: known issue 25 (merge keys hide `extends`,
  `env_file` and build paths from the raw guard). Rust applies `<<` before the
  checks; `rust_fixes_node_defects` (live with
  `OCTIPUS_DOCKER_PARITY_NODE_DEFECTS=1`) asserts Rust refuses and Node still
  executes. No upstream patch written.
- Node's isolation `docker inspect` gets the whole process environment; Rust
  uses the credential-free environment for every docker run. The parity test
  compares the secret marker separately.
- A non-string `container`/`command`/`path` is coerced with `String()` in
  Rust; Node passes it to `spawn`, which throws `ERR_INVALID_ARG_TYPE`. Not
  in the scenarios.
- Personal `WorkspaceFS` of a non-default workspace and non-account
  environment roots are not modelled (the existing `WorkspaceFs` scope).

| Command | cwd | Exit | Result |
|---|---|---|---|
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 713 passed, 0 failed, 17 ignored, 64 summaries; log `conformance/runs/i58/cargo-test.log` |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `cargo test -p octipus-tools --test docker_parity` | repo root | 0 | 4 passed, 1 ignored (child) |
| `OCTIPUS_DOCKER_PARITY_NODE_DEFECTS=1 cargo test … rust_fixes_node_defects` | repo root | 0 | Node still shows issue 25 |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | `conformance/` | 0 / 0 / 0 / 0 | mcp 88/88; native groups unchanged |

Proxy table and native route registry unchanged; the group is not yet
registered with an executor (as for the other wave-3 groups). Test Postgres
containers removed (`docker ps -a --filter label=octipus-rust-test=1` empty).
No push, no GitHub action.

## Item #58 independent QA — 2026-11-27

Baseline at `1523a8cc`: from the repository root,
`cargo test --manifest-path rust/Cargo.toml -p octipus-tools --test docker_parity`
exited 0 (4 passed, 0 failed, 1 ignored). Added four tests, with no production
behaviour changes:

- `tests/docker_parity.rs`: 56 isolated normalized-policy scenarios against
  the Node peer, checking each privilege switch, all four resource kinds,
  build runtime switches and malformed published ports independently. All
  answers, Docker argv and ownership rows match; every call refuses before
  `up`. Three further merged-source scenarios prove Rust refuses external
  env-file/build paths and interpolated Dockerfile paths before invoking
  Docker; the opt-in Node comparison reproduces known issue 25 for all three.
- `src/docker.rs`, test module only: bind-directory containment (including
  misleading prefixes and `..`), exact consent at ports 1 and 65535, false
  privilege flags, merge-sequence precedence and explicit safe overrides.

The existing recorded fixture remains unchanged and replays without Node.
Its measured inventory is seven handlers, 123 answers (including the manifest)
and 212 logged Docker calls; these are the literal fixture counts, correcting
the earlier handoff's 208-call count. Tests use fake Docker for operations,
isolated temporary repositories, and disposable Postgres databases.

| Command | cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo test --manifest-path rust/Cargo.toml -p octipus-tools --test docker_parity` with `OCTIPUS_DOCKER_PARITY_NODE_DEFECTS=1` | repo root | 0 | 6 passed, 0 failed, 1 ignored; includes live Node issue-25 checks |
| `cargo test --manifest-path rust/Cargo.toml -p octipus-tools --lib docker::tests -- --nocapture` | repo root | 0 | 4 passed, 0 failed |
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 717 passed, 0 failed, 17 ignored; 64 summaries; local ignored log `conformance/runs/i58/qa-cargo-test.log`, exit file alongside |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` | `conformance/` | 0 | 205 passed, 0 failed |
| `npm run lint` | `conformance/` | 0 | 53 files checked |
| `npm run typecheck` | `conformance/` | 0 | |
| `npm run coverage` | `conformance/` | 0 | HTTP 212/796; WS 4/26 + 6/24; MCP 88/88; native coverage gate passed |
| `git diff --check` | repo root | 0 | |

Existing conformance benchmarks also ran: 20 contract-scale coverage/native
checks took 142.78 ms; normalization/diff of 1000 records took 54.51 ms.
These are observational measurements without machine-dependent thresholds,
not Docker runtime latency measurements. No instrumented Rust line/branch
coverage was collected. npm emitted its existing unknown `store-dir` config
warning; expected negative-test diagnostics and migration NOTICEs did not
fail their suites.

No new product defect reproduced. Known issue 25 remains in Node and is
refused by Rust; no upstream action taken. Previously documented non-string
legacy-argument and execution-environment limitations remain; this stage does
not claim their parity. Proxy table and native-route registry unchanged:
Docker remains a library awaiting executor registration, so real Docker
lifecycle and full-stack web E2E were not exercised here. Final labeled
test-container inventory was empty; no arena containers touched. No pushes,
GitHub actions, or changes to the Node reference directories.

#### Item 58 review fix: timeout escalation tied to the owned child

Review found that `terminate` in `docker.rs` spawned a helper thread that sent
SIGKILL to a raw pid five seconds after SIGTERM, even when the Docker client
had already exited and been reaped; the pid could by then belong to an
unrelated process. Escalation now lives in the reaping loop of `run_child`
(`run_docker` delegates with the five-second grace): after SIGTERM the loop
records a kill deadline and, only while `try_wait` still reports the child
unreaped, sends SIGKILL through the owned `Child`. No detached thread or raw
pid outlives the call. Error strings are unchanged, so the parity fixture and
Node comparison are unaffected.

New unit regressions in `docker::tests`: a child that exits promptly on
SIGTERM returns a timeout error well before the grace; a child ignoring
SIGTERM is killed after the grace (elapsed at least timeout plus grace,
bounded above); a prompt non-zero exit is returned, not treated as timeout.

| Command | cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo test -p octipus-tools --test docker_parity` | `rust/` | 0 | 6 passed, 0 failed, 1 ignored |
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 720 passed, 0 failed, 17 ignored; log `conformance/runs/i58/fix-cargo-test.log` |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` | `conformance/` | 0 | 205 passed, 0 failed |
| `npm run lint` | `conformance/` | 0 | 53 files checked |
| `npm run typecheck` | `conformance/` | 0 | |
| `npm run coverage` | `conformance/` | 0 | native coverage gate passed |

Proxy table and native-route registry unchanged. No containers created, no
pushes, no GitHub actions.

## Item #59 (3g-1c): imagegen tool group and the Image generation lane — 2026-11-27

### Completed scope

Item #59 named three groups. This stage delivers `imagegen` with the model
pieces behind it. `vision` and `visual` need media re-encoding (sharp), the
`see`/`ocr` media resolver, `completeVision`, the document processor and
screenshot capture (item 3g-1d). They are new plan items: 3g-1c-2 vision
(`0997c405`) and 3g-1c-3 visual, after 3g-1d (`6fccd4f5`). Foreign-origin
image URLs are tracked separately (`c621e634`).

- `octipus_models::images` (`rust/crates/octipus-models/src/images.rs`):
  `sniffImageType`, a header reader for the width and height that sharp's
  `metadata()` reports (PNG/JPEG/GIF/WebP), `openAiImageSize`, and
  `ImageBackend`, which is one provider's `generateImage`. It covers OpenAI
  Images (generations as JSON, edits as multipart `image[]`, DALL·E 3 one
  per call, `b64_json` only for DALL·E), OpenRouter chat modality (one call
  per image, data-URL images, summed `usage.cost`, first non-blank content as
  `revisedPrompt`), Gemini Imagen `:predict` and `:generateContent`
  (`imageConfig` retried unshaped when refused, `inlineData`/`inline_data`),
  and LiteLLM (the proxy's key, never the row's). The OpenAI wires behave
  like the `openai` SDK client: they retry 408/409/429/5xx up to
  `maxRetries`, honour `retry-after-ms`/`retry-after` (0–60 s) and
  `x-should-retry`, and produce `APIError.makeMessage` texts.
- `octipus_models::image_lane`: `generateImageWithLane` over a `LaneHost`
  trait. The trait covers the topic rows, the protection level and
  `runsLocally`, spend check, row key, provider backend and usage sink,
  because the registry, protection, spend and key services are not native
  yet. It ports `boundTo`, candidate dedupe, `imageGenerationTakesReferences`,
  the list-price table, `pricePerImage`, the `provider`/`row pricing`/`list
  price` cost source, the backup fallthrough, the `allowHosted` denial and
  Node's error texts.
- `octipus_tools::imagegen::ImageGen`: Node's schema, description and
  permission (`generate`, ALLOW). Everything that can be refused is refused
  before the lane is called: the prompt (empty, more than 4000 UTF-16
  units), every planned output path (outside the workspace, already exists,
  `<stem>-<i><ext|.png>` naming with Node's POSIX `path` rules), the
  reference count, references the model does not take, and missing,
  oversized or non-image references. Files are written with `wx` and mode
  0600, and generated names are `.octipus/media/generated/<uuid>.<ext>`. A
  spend refusal is `NotExecuted`; other lane errors are `Failed`.
- `octipus_tools::turn_media`: `addTurnMedia`/`takeTurnMedia` (12 per turn,
  dedupe by path, 500 runs). `ToolContext` gained `run_id` and `funding`.
- `octipus_models::js` gained `encode_uri_component` and
  `buffer_from_base64`, moved from `github.rs`. GitHub behaviour is unchanged.

### Parity

`rust/crates/octipus-tools/tests/imagegen_parity.rs` runs 63 ops (the
manifest plus 62 calls). On the Node side they go through `ImageGenTool`'s
captured handler, the real `generateImageWithLane` and the real
`OpenAIProvider`, `OpenRouterProvider`, `GeminiProvider` and
`LiteLLMProvider` (`tests/imagegen-peer.test.ts` under vitest; a fetch
wrapper rewrites the providers' fixed hosts). On the Rust side they go
through `ImageGen`. Each side gets its own fresh fake provider
(`tests/fake-image-provider.py`) and the same starting workspace. On both
sides the registry rows, protection level, local rows, spend check and row
keys are the op's `env`. Equal on both sides: all 63 answers (result,
`notExecuted`, `error`, usage records, turn media), all 46 provider requests
(path, key headers, parsed JSON or multipart fields with file SHA-256) and
the 44 files left in the workspace (path, mode, SHA-256). Covered:
refusals, multipart edits, DALL·E 2/3, jpeg/webp/gif outputs, n
clamping/coercion, 400/502 errors, a retry, empty answers, backup after
failure and after a key error, a provider without image generation, an
unbound row, dedupe, LiteLLM URL answers (same server and foreign
origin), OpenRouter cost and content, Imagen n/filtered/errors/references,
Gemini shape retry, `inline_data`, protection levels 3/4, spend with and
without funding, row and local pricing, and a 4000-character prompt.
`fixtures/imagegen.json` (Node's side, recorded with
`RECORD_IMAGEGEN_FIXTURE=1`) replays without Node.
`refusals_reach_no_provider` asserts that each of the at least 20
`notExecuted` answers made no provider request and recorded no usage.

### Verification

Logs (git-ignored): `conformance/runs/i59/`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `RECORD_IMAGEGEN_FIXTURE=1 cargo test -p octipus-tools --test imagegen_parity rust_matches_node` | `rust/` | 0 | Node = Rust; fixture written |
| `cargo test -p octipus-tools --test imagegen_parity` | `rust/` | 0 | 3 passed (live Node, fixture replay, refusals) |
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 728 passed, 0 failed, 17 ignored, 65 summaries |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | `conformance/` | 0 / 0 / 0 / 0 | fail 0; MCP 88/88; WS 4/26 + 6/24; native groups unchanged |

No containers were created. The fake provider is a local python3 process,
killed when the test drops it. No push and no GitHub action.

### Proxy table

Unchanged. `ImageGen` is not registered with a native executor or route.
Node has no HTTP route for this group.

### Deviations (open)

- An OpenAI-images URL answer from another origin is skipped. Node fetches
  public origins through `fetchGuarded`. Private origins are refused on both
  sides, and the scenarios cover only those. Item `c621e634` closes this.
- The OpenAI retry backoff has no jitter (the SDK subtracts up to 25%).
  Timing only.
- Width and height are read from PNG/JPEG/GIF/WebP headers. For other
  formats a provider could return (BMP/TIFF/HEIC/AVIF), Rust omits them
  where sharp reports them.
- Space roots are not modelled: `assertWritable`'s coding-agent
  configuration refusal applies only in a space, which `ToolContext` cannot
  express yet (as for the other wave-3 groups).
- The lane's registry, protection, spend, key and usage services are a host
  trait. Their native implementations arrive with the registry and protection
  items, and the parity proves the lane logic and wire formats against the
  same inputs.
- Not done in this item: vision (`0997c405`), visual (`6fccd4f5`).

## Item #59 independent QA — 2026-11-27

Reviewed the imagegen implementation at `1526c5fd` against
`src/tools/imagegen/index.ts`. The existing three parity tests passed before
changes. The refusal checks cover prompt validation, every planned output,
reference count/model support/path/type/size, and spend refusal before paying.

Extended `rust/crates/octipus-tools/tests/imagegen_parity.rs` and the unit
tests in `rust/crates/octipus-tools/src/imagegen.rs`:

- `boundary_cases_match_node` compares 11 additional calls against the live
  Node peer: exactly four and five references, 4000 and 4001 UTF-16 units
  with supplementary characters, trimming BOM whitespace before the prompt
  limit, zero/negative/fractional/string/null image counts, and an existing
  second output refusing the whole four-image request before creating its
  first output. Answers, provider requests and workspace files must match.
  Explicit assertions check the expected refusals and successful image counts;
  the recorded fixture is unchanged.
- `refusals_reach_no_provider` now also requires unchanged workspace files
  and empty turn media for each refusal, in addition to no provider call and
  no usage entry.
- `reference_size_limit_is_inclusive` accepts a sniffable reference at
  exactly 25 MiB, then refuses the same file one byte over the limit. This
  isolated filesystem test avoids sending a large multipart request.
- One observational benchmark of the 11 boundary flows measured Node
  1.033197570 s and Rust 161.165482 ms. Both include workspace reset and fake
  provider startup; Node also starts Vitest. These are diagnostic harness
  timings, not production latency evidence or a performance threshold.

Verification from this stage:

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo test -p octipus-tools --test imagegen_parity` (baseline) | `rust/` | 0 | 3 passed, 0 failed |
| `cargo test -p octipus-tools --test imagegen_parity` (expanded) | `rust/` | 0 | 4 passed, 0 failed |
| `cargo test -p octipus-tools --test imagegen_parity -- --nocapture` | `rust/` | 0 | 4 passed, 0 failed; benchmark above |
| `cargo test -p octipus-tools --lib imagegen::tests` | `rust/` | 0 | 2 passed, 0 failed, 58 filtered out |
| `cargo test` (final isolated run) | `rust/` | 0 | 730 passed, 0 failed, 17 ignored; both new test names present in log |
| `cargo fmt --check` | `rust/` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | clean |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `npm test` | `conformance/` | 0 | 205 passed, 0 failed |
| `npm run lint` | `conformance/` | 0 | 53 files checked, no fixes |
| `npm run typecheck` | `conformance/` | 0 | clean |
| `npm run coverage` | `conformance/` | 0 | HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native coverage gate passed |

No new imagegen defect reproduced. No line/branch coverage measured. npm
reported its existing `Unknown env config "store-dir"` warning.

The initial Octipus codemode wrapper around `cargo test` returned
`Error: Execution timed out after 300000 ms`, reporting that its tool call
finished afterwards. That attempt supplies no verified exit code. A fresh
native-terminal run captures the full result under
`conformance/runs/i59-qa/cargo-test-final.log` (ignored by Git).

An intermediate logged `cargo test` exited 101 after 690 passed, 3 failed,
and 14 ignored. All three failures were GitHub parity tests self-spawning
at `github_parity.rs:535`, with
`Os { code: 2, kind: NotFound, message: "No such file or directory" }`.
The final rebuild overlapped that run; the exact cause was not established.
All three GitHub tests pass in the isolated final run without a GitHub code
change. The intermediate log is `conformance/runs/i59-qa/cargo-test.log`.
The final run has exclusive build access and targets the completed source tree.
Its captured exit code is 0; the summed test summaries are 730 passed,
0 failed and 17 ignored. Both `boundary_cases_match_node` and
`reference_size_limit_is_inclusive` passed in that full run.

Seven pre-existing test containers named
`octipus-rust-db-test-cron-3690950-{0,1,2,3,4,5,6}` were observed with no
process 3690950. Their cause is unverified; they were left untouched.
Cancellation-safe test-container cleanup and durable long-running gate
collection are tracked in new item `3437be9a`.
The final labelled-container listing contains exactly those same seven
pre-existing names: no container created by this stage remains. No arena
container was touched.

Proxy table and native-route registry unchanged. `src/`, `mcp-server/`,
`web/`, and the recorded imagegen fixture are unchanged. No push or GitHub
action. The existing foreign-origin image URL, metadata-format, space-root
and lane-host-service deviations remain open. Vision and visual are still
separate pending items (`0997c405`, `6fccd4f5`), confirmed with
`plan__list_items`; this QA does not claim their parity
or complete the original three-group acceptance criterion.

#### Item 59 (imagegen) — review fix: redirect SSRF (2026-11-27)

The review reproduced that the image provider's HTTP client followed
redirects to any host, so an image URL that passed the same-origin check in
`fetch_image_url` could redirect to a forbidden target, and a provider POST
could carry its key to another origin. The image client in
`ImageBackend::generate` now uses the chat client's
`same_origin_redirects()` policy (made `pub(crate)` in `client.rs`): every
hop must stay on the origin first called, otherwise the 3xx answer is
returned unfollowed and the image is skipped. Regression
`images::tests::image_url_redirect_to_another_origin_is_not_followed`
serves a same-origin image URL that redirects to a second local listener and
asserts that listener receives no request; it fails without the fix
("the redirect target received a request") and passes with it.

Deviation (recorded): Node's same-server branch uses plain `fetch`, which
follows cross-origin redirects; Rust stops at the first cross-origin hop and
drops that image. Same-origin redirects behave as in Node. The parity
fixture contains no redirects, so recorded results are unchanged.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --check` | `rust/` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | clean |
| `cargo deny check` | `rust/` | 0 | clean |
| `cargo test -p octipus-tools --test imagegen_parity` | `rust/` | 0 | 4 passed, 0 failed |
| `cargo test` | `rust/` | 0 | 731 passed, 0 failed, 17 ignored |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | `conformance/` | 0 / 0 / 0 / 0 | logs in `conformance/runs/i59-review-fix/` |

The seven orphaned `octipus-rust-db-test-cron-3690950-*` containers (created
18:18, owner process gone; see `3437be9a`) were removed. No arena container
was touched. Proxy table, native-route registry, `src/`, `mcp-server/`,
`web/` and the imagegen fixture unchanged. Vision `0997c405` and visual
`6fccd4f5` remain pending. No push or GitHub action.

#### Item 59 (imagegen) — redirect edge-case QA (2026-11-27)

Added four local-HTTP regression tests in `octipus-models/src/images.rs`:
relative same-origin redirects preserve the generation POST and deliver the
downloaded image; an allowed image redirect cannot then leave the origin;
provider POST redirects with statuses 301/302/303/307/308 never contact the
other origin; ten same-origin download redirects succeed while an eleventh
stops without another request. Tests use isolated ephemeral loopback servers,
no provider credentials, no retries, and no timing assertions. Production
code is unchanged. Existing Node/Rust refusal and boundary scenarios remain
green; the documented Node/Rust cross-origin redirect deviation is unchanged.

Baseline focused commands exited 0 before these additions: image-model tests
3 passed, imagegen parity 4 passed. An initial background `cargo test` launch
returned only PID 520984; its output and exit status were not collected, so
no full-suite result is claimed for that launch. It exited before the final
rebuild. The final full run captured both streams and the actual exit status
in `conformance/runs/i59-qa3/cargo-test.log` and `cargo-test.exit` (ignored by
Git); the exit file contains `0`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo test -p octipus-models images::tests -- --nocapture` | `rust/` | 0 | 7 passed, 0 failed |
| `cargo test -p octipus-tools --test imagegen_parity -- --nocapture` | `rust/` | 0 | 4 passed, 0 failed; live Node peer and recorded fixture |
| `cargo fmt --check` | `rust/` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | clean |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `cargo test` | `rust/` | 0 | 735 passed, 0 failed, 17 ignored; summed binary summaries |
| `npm test` | `conformance/` | 0 | 205 passed, 0 failed |
| `npm run lint` | `conformance/` | 0 | 53 files checked |
| `npm run typecheck` | `conformance/` | 0 | clean |
| `npm run coverage` | `conformance/` | 0 | native-group coverage ratchet passes |

Contract coverage: HTTP 212/796 (26.6%), WS client-to-server 4/26 (15.4%),
WS server-to-client 6/24 (25.0%), MCP 88/88 (100%). Rust line/branch coverage
was not measured. The final focused parity run observed 11 boundary flows
in 1.043344619 s for Node and 163.431878 ms for Rust, including workspace
reset and provider startup (Node also starts Vitest); this is an observation,
not a latency acceptance threshold. npm emitted the non-blocking warning
`Unknown env config "store-dir"` on its four commands.

No new defect found. The final labelled-container listing is empty; no arena
container was touched. Proxy table, native-route registry, frozen Node
directories and imagegen fixture are unchanged. Item 59 remains partial:
vision `0997c405` and visual `6fccd4f5` still need their own implementations
and fake-provider parity. Foreign-origin image fetch remains `c621e634`.
No push or GitHub action occurred.

## Item #59 (3g-1c) follow-up: vision tool group (`0997c405`) — 2026-11-27

### Completed scope

`vision` (`view_image`, `read_document_text`) is ported with the model
pieces behind it; with imagegen done earlier, item #59 now lacks only
`visual`, which needs screenshot capture from the browser item 3g-1d
(`22abd7e8`, pending) and stays plan item `6fccd4f5`.

- `octipus_models::media` (`rust/crates/octipus-models/src/media.rs`):
  `cropImageBytes` (EXIF rotation, `Math.round` region, the outside-region
  refusal with the image size) and `normalizeImageBytes` (≤ 2048 px, PNG kept
  for alpha or < 1.5 MP, JPEG 85 then 75/65/60 with smaller edges past 300 KB,
  cache `<sha256-of-source>.png|jpg`, mode 600, cache hit touches the file)
  over the `image` crate (PNG, JPEG, GIF, WebP, TIFF; BMP is not decoded,
  as sharp does not read it).
- `octipus_models::vision` (`rust/crates/octipus-models/src/vision.rs`):
  `resolveMedia('see')` for a caller without its own row (Vision lane,
  else the default model if it reads images and is not a CLI row, then
  `localRowInstead`) and `completeVision` (assertMayLeave, the direct
  provider table with row/vault/env key order, Ollama, OpenRouter headers,
  the LiteLLM proxy path, `<think>` stripping, reasoning fallback, the
  no-choices error and usage records, including the failed one). The
  services not native yet are the `VisionHost` trait.
- `octipus_tools::vision` (`rust/crates/octipus-tools/src/vision.rs`):
  the group with the per-run view counter (3 per agent and image, 500 keys,
  oldest evicted), workspace and URL sources, the CLI, sees-pixels and lane
  branches, `read_document_text` with `mimeTypeOf`. `VisionToolHost` adds
  the agent row, `media.imageInput`, the guarded download and the document
  processor's `extractText`. `ToolContext` gained `model_name`.
- `image_lane::ModelRow` gained `id`, `supports_vision`, `endpoint` and
  `api_key_ref`.

### Parity

`rust/crates/octipus-tools/tests/vision_parity.rs` runs 83 ops (manifest,
25 refusals, sees/CLI/lane branches over the direct providers, Ollama and
the LiteLLM proxy, 9 http(s) sources, 10 `read_document_text` calls, the view cap) through Node's
`VisionTool` under vitest (`vision-peer.test.ts`, real sharp, resolver and
`completeVision`) and through Rust, each against a fresh
`fake-vision-provider.py`. Answers, usage records, `extractText` calls,
the 35 fake requests (26 completions with paths, key headers and bodies; 9 image downloads) and workspace files are
equal; `fixtures/vision.json` is Node's recorded side. Two mutations
(view cap 3→4, OpenRouter `X-Title` header renamed) each failed the fixture
test before being reverted.

### Deviations

- Re-encoded bytes differ (sharp vs `image`): model-ready copies and image
  data URLs are compared by type and pixel size; a crop's SHA-256 (which
  names its cached copy) is compared as `<crop-sha>`.
- AVIF is not decoded in Rust (sharp's libvips reads it); decoder errors
  other than an unsupported format carry the `image` crate's text.
- `completeVision` uses the resolved row; Node re-reads it by name and,
  for a row it cannot find or a provider the router does not register,
  falls back to the router's model-name heuristic.
- The SSRF guard for http(s) sources is the host's `fetch_image` (Node's
  `fetchGuarded`); the production host must use `octipus-api`'s guarded
  fetch (shared-crate move tracked as `c621e634`).
- `read_document_text`'s extraction is host-supplied until the document
  pipeline is native (item 4c `1e540ced`).
- Not registered with a native executor or route; proxy table and
  native-route registry unchanged.

### Verification

Logs are in `conformance/runs/i59-vision/` (ignored by Git).

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo test -p octipus-tools --test vision_parity` | `rust/` | 0 | 3 passed: live Node peer, recorded fixture, refusals |
| `cargo fmt --check` | `rust/` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | clean |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace` | `rust/` | 0 | 745 passed, 0 failed, 17 ignored |
| `npm test` | `conformance/` | 0 | 205 passed, 0 failed |
| `npm run lint` | `conformance/` | 0 | 53 files checked |
| `npm run typecheck` | `conformance/` | 0 | clean |
| `npm run coverage` | `conformance/` | 0 | HTTP 212/796, WS 4/26 + 6/24, MCP 88/88 |

No containers created; no push or GitHub action. Open: visual `6fccd4f5`
(after browser `22abd7e8`), foreign-origin image fetch `c621e634`.

## Item 59 imagegen + vision QA — 2026-11-27

Scope follows the recorded user decision: close item 59 with imagegen and
vision; visual remains item `6fccd4f5`, after browser `22abd7e8`.

Added three media unit tests and one live Node/Rust vision parity test:

- Exact-fit and last-pixel crops, JavaScript half rounding, rounded-empty
  regions, and horizontal/vertical overflow.
- Exactly 25 MiB accepted; one byte more refused without creating a cache.
- Fifteen extra live parity operations: invalid crops consume no view or
  provider call; three path aliases for identical bytes share the view cap;
  cropped bytes and another agent have independent caps. Seven valid calls
  produce exactly seven provider requests and usage records.
- An isolated cache benchmark checks 1,000 repeated normalizations and one
  cache file, without a wall-clock pass threshold. Focused measurement:
  `30.747311ms` (observational).

Production behavior, recorded fixtures, the proxy table, native-route
registry, and frozen Node directories are unchanged. Existing deviations
from the imagegen and vision handoffs remain; no new mismatch was found.
No Rust line-coverage measurement was made. Contract coverage remains HTTP
212/796 (26.6%), WS client 4/26 (15.4%), WS server 6/24 (25.0%), MCP 88/88
(100%); the native-group coverage ratchet passes.

### Verification

Rust commands ran in `rust/`; npm commands in `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test --workspace` (initial baseline) | 101 | Six Docker parity self-spawn failures at `docker_parity.rs:674`: `Os { code: 2, kind: NotFound, message: "No such file or directory" }` |
| `cargo test -p octipus-tools --test imagegen_parity --test vision_parity` (before additions) | 0 | 4 + 3 passed |
| `cargo test -p octipus-models --lib media::tests -- --nocapture` | 0 | 6 passed; benchmark measurement above |
| `cargo test -p octipus-tools --test vision_parity crop_boundaries_and_alias_view_caps_match_node -- --nocapture` | 0 | 1 passed; zero diff against Node |
| `cargo fmt --check` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | clean |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace` (final) | 0 | 749 passed, 0 failed, 17 ignored; imagegen 4/4 and vision 4/4 |
| `npm test` | 0 | 205 passed, 0 failed |
| `npm run lint` | 0 | 53 files checked |
| `npm run typecheck` | 0 | clean |
| `npm run coverage` | 0 | contract coverage and native-group ratchet above |
| `git diff --check` | 0 | clean |

The initial full-suite run overlapped a Cargo rebuild. Replacement of its
running self-spawning test executable is the suspected cause of the
`NotFound` errors, not a proven product defect. The final run had no
overlapping rebuilds, and all six Docker parity cases passed without code
changes. Both attempts and exit codes are retained under
`conformance/runs/i59-vision-qa/` (ignored by Git).

npm emitted `Unknown env config "store-dir"`; all npm commands still exited
0. Tests created disposable database containers; the final
`docker ps -a --filter name=octipus-rust` listing was empty. No push or
GitHub action occurred. Open follow-ups stay visual `6fccd4f5` and shared
guarded-fetch integration `c621e634`.

## Item #60 (3g-1d): browser + browser-ext tool groups — 2026-11-27

### Completed scope

- `octipus_tools::browser::Browser` (`rust/crates/octipus-tools/src/browser.rs`)
  ports `src/tools/browser/index.ts`, `shared-chromium.ts`, `login-fill.ts`
  and the browser half of `src/security/browser-egress.ts` on chromiumoxide
  0.9.1 (`default-features = false`, no fetcher; the binary comes from
  `BrowserConfig::chromium`). All 17 handlers keep Node's schemas,
  descriptions and permission actions; calls are serialised as with
  `commandTail`. One shared headless Chromium per group is launched on first
  use, with `BROWSER_HARDENING_ARGS`, a 1280×720 viewport and a fresh profile
  directory. It closes after `idle` (5 min) without use and is closed and
  reaped by `shutdown()`. Pages without a `contextId` get a context of their
  own, which closes with the page.
  Playwright behaviour the answers depend on is reproduced over CDP:
  - actions wait up to 30 s for a visible, enabled element;
  - `type` focuses as `focusNode(…, true)` does, then presses each character;
  - `fill('')` selects the text and presses Delete;
  - `selectOption` matches an option's value or label;
  - `evaluate` uses indirect `eval`, awaits the result and returns
    `JSON.stringify({ result })`;
  - `content()` returns the doctype plus `outerHTML`;
  - `pdf` uses Playwright's paper formats;
  - `keyboard.press` supports `Mod+Key` with the US layout subset;
  - errors use Playwright's `<api>: <cause>` first line.
- SSRF and egress. `open`/`navigate` run `precheckEgressUrl` (the egress
  judge decides by name, as for git and github), then `validateExternalUrl`.
  An unproxied page served from a private address is closed with
  `URL blocked: Connected to private/reserved IP …`. Under a policy every
  context goes through its own `octipus_tools::egress_proxy` (new, ported
  from `egress-proxy.ts` with `anyHost` and `decide`; bypass `<-loopback>`).
  The proxy judges each hop, sub-resource, fetch and tunnel before sending
  it, refuses private addresses and connects to the vetted address. Its 403
  carries `x-octipus-egress-refused`, and Node's `assertNotRefusedByProxy` and
  `explainProxyFailure` texts are kept. `assertJudged` and the subject key
  are ported.
- Saved Logins: `fill_login` calls the vault through `BrowserHost::login`.
  `fillLoginFields` runs unchanged as a page function, and the credentials
  are passed as `callFunctionOn` arguments, never as source. The protected
  context refuses evaluate/screenshot/pdf/get_html, masks answers
  (`credential_redaction::redact_credential_data`, a port of
  `credentialVariants`/`redactCredentialData`) and withholds errors.
  Page-state hints go through `BrowserHost::decision_model_bound`/
  `decide_page_state` (`HINT_P` 0.8).
- `octipus_tools::browser_ext` ports `src/tools/browser-ext/index.ts`, all 26
  handlers, `closeAgentTabs`, and `BrowserBridgeService`
  (`src/api/browser-bridge.ts`) as `BrowserBridge`. The bridge has
  connection replacement, pending rejection on reconnect and disconnect, the
  30 s command timeout and Node's texts. The WS endpoint stays the
  gateway's, item #65. The saved-Login guard covers the owner, workspace
  scope, HTTP(S)-only navigation, guarded commands, `loginUnsafe`, masking,
  `redactLoginDiagnostics` and withheld errors. Its services are
  `BrowserExtHost`: login, diagnostics redaction and `retainedTab`.
- Shared pieces: `tool_media::keep_tool_image` (`keepToolImage`,
  `TOOL_MEDIA_KEY`) and `ToolContext::in_space` (`context.space`). The SSRF
  guard module moved from `octipus-api` to `octipus_models::ssrf`, and
  `octipus-api` re-exports it, so callers are unchanged.
  `validate_external_url_with` takes the private-address test; the default
  is unchanged.

### Parity

- `tests/browser_parity.rs` runs 114 ops through Node's `BrowserTool`
  (`tests/browser-peer.test.ts` under vitest, with real Playwright, the real
  egress proxy and the real `keepToolImage`) and through `Browser`. Both
  sides use the same Chromium binary and a fresh `tests/browser-fixture.py`
  on 127.0.0.1 and 127.0.0.2. The `*.test` names resolve the same way for
  Chromium (host-resolver rules), the SSRF guard and the proxy, and
  `rebind.test` looks public to the guard while Chromium reaches
  127.0.0.2. Covered:
  - every handler;
  - the page-state hints and the questions sent;
  - wait states and timeout;
  - CSS and `text=` selectors;
  - type with clear;
  - nine evaluate shapes, including undefined/NaN/Date/RegExp/Map/-0, a
    promise, a function and a ReferenceError;
  - select by value and by label;
  - scroll, hover, keys including `Shift+A` and an unknown key, and drag;
  - three screenshot modes (workspace path and media);
  - PDF A4, Letter and an unknown format;
  - the SSRF refusals: rebind, localhost, file:, an invalid URL, a private
    literal, a private name and a hex literal;
  - page ownership, a page not found, and named contexts sharing cookies;
  - the full saved-Login flow: scripted context, unknown Login, space,
    unfillable fields, fill, masking, guarded handlers and a withheld error;
  - three policy sessions: a named-host refusal, an http redirect refused
    by the proxy, an https tunnel refusal, denied and private
    sub-resources, fetch, navigate refusals, default-deny.
  The fixture's request logs are compared too: on both sides no request
  reached `denied.test` or 127.0.0.2 under a policy. Zero diff.
  `fixtures/browser.json` (Node's side, `RECORD_BROWSER_FIXTURE=1`) replays
  without Node.
- `tests/browser_ext_parity.rs` runs 77 ops through Node's `BrowserExtTool`,
  `closeAgentTabs` and the real bridge (`tests/browser-ext-peer.test.ts`),
  and through `BrowserExt` and `BrowserBridge`. On each side a fake
  extension, registered as the bridge's socket, answers by the same rules.
  Answers, every command and parameter set the extension received, and
  the `redactLoginDiagnostics` calls are equal. `fixtures/browser-ext.json`
  replays without Node. `bridge_rejects_like_node` checks the
  not-connected, timeout, reconnect and disconnect texts.
- Normalized on both sides, and only these: the fixture port, page ids,
  generated UUID file names, image and PDF bytes and sizes, the media
  copy's path and digest, errors to their first line, and Chromium's own
  favicon requests in the fixture log.
- No browser process is left: `rust_matches_node` asserts that no process
  with an `octipus-chromium-` or `playwright_chromiumdev_profile` profile
  remains after both sides shut down. `rust_matches_the_recorded_fixture`
  asserts the same for the Rust side. `pgrep -fa chrome-linux64/chrome` was
  empty after the runs.

### Deviations (open)

- Selector engines and actionability are the subset the scenarios use (CSS,
  `css=`, an approximate `text=`, `xpath=`). There are no `>>` chains,
  `role=` or `:has-text`, and no stable/hit-target checks. Drag uses mouse
  events, not Playwright's intercepted HTML5 drag-and-drop. `click` waits for
  a commit only for a navigation requested within 100 ms. Item `9601fe8b`
  closes these and shares the Chromium with websearch.
- Errors from Playwright internals are compared by their first line; Rust
  does not reproduce the call log.
- The egress judge decides by name (as for git/github). The proxy refuses
  private addresses but does not judge address rules; it still connects
  only to the vetted address.
- `assertBrowserNavigationAllowed` (the redirect-chain backstop) is not
  ported. In Node it is unreachable from this tool: under a policy every
  context is proxied, and that path returns first.
- `checkAvailability` (Playwright's executable path) is not ported; the
  registry item supplies `BrowserConfig::chromium`.
- `evaluate` matches Playwright for JSON-able values, undefined, NaN, Date,
  RegExp, Map, -0, promises and functions. DOM nodes, cyclic values and
  BigInt are not compared.
- Neither group is registered with a native executor or route yet.

### Verification

Logs (git-ignored): `conformance/runs/i60/`. Rust commands in `rust/`, npm
commands in `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test browser_parity rust_matches_node` (first run) | 101 | 3 diffs: `fill('')` must press Delete, the `page.pdf:` prefix, the canonical URL in goto errors; fixed |
| `RECORD_BROWSER_FIXTURE=1 cargo test -p octipus-tools --test browser_parity rust_matches_node` | 101, then 0 | Chromium's favicon request timing differed; favicon entries are now dropped from the log, and the users are UUIDs so screenshots take the workspace path; re-recorded |
| `RECORD_BROWSER_EXT_FIXTURE=1 cargo test -p octipus-tools --test browser_ext_parity rust_matches_node` | 0 | Node = Rust; fixture written |
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok (chromiumoxide is MIT OR Apache-2.0) |
| `cargo test` | 0 | 759 passed, 0 failed, 17 ignored, 68 summaries (749 at #59 QA; +4 unit, +3 `browser_parity`, +3 `browser_ext_parity`) |
| `cargo test -p octipus-tools --test browser_parity --test browser_ext_parity` (twice more) | 0, 0 | 3 + 3 passed each time |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | 14 + 205 passed; 53 files linted; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native groups unchanged |
| `git diff --check` | 0 | |

No containers were created. The fixture server and Chromium are local
processes. `pgrep -fa chrome-linux64/chrome` was empty after every run. No
push and no GitHub action.

### Proxy table

Unchanged. Neither group is on a native route or in a native executor, and
Node has no HTTP route for them. The browser-extension WS endpoint stays
with the gateway (item #65).

## Item #60 independent QA — 2026-11-27

### Completed scope and regression

- Added six isolated tests in
  `rust/crates/octipus-tools/tests/browser_boundaries.rs`: bridge reply
  correlation with reversed responses; unknown, duplicate and late replies;
  zero-duration timeout and closed send-channel cleanup; a 1,000-command
  observational benchmark; proxy policy refusal before DNS and invalid
  protocol/authority inputs; empty and mixed public/private DNS answers
  (IPv4 and IPv6); and pinned HTTP forwarding with target Host/path/query
  preservation and hop-by-hop header stripping. All peers are local, every
  listener uses an ephemeral port, and state is private to its test.
- Found and fixed a shutdown hang in `browser.rs`. A sequential full-suite
  browser replay stopped making progress with an exited, unreaped Chromium
  child. Chromiumoxide's `Browser::close` waits for a one-shot acknowledgement
  without its normal CDP request timeout. Closing and waiting now each have
  a five-second grace, followed by forced termination/reaping on failure;
  failures are logged. Existing parity fixtures and assertions are unchanged.
- Added Linux unit regression
  `shutdown_reaps_a_browser_that_cannot_acknowledge_close`: launch a private
  Chromium, obtain its owned child PID, send SIGSTOP, invoke the production
  shutdown helper and verify the child is reaped. The test cleans up its child
  even on the pre-fix failure. Before the fix it exited 101 after 8.27 seconds:
  `shutdown waited indefinitely for the close acknowledgement`. After the fix
  it passed in 5.19 seconds (exit 0), and passed again in the full suite.
- Bridge benchmark: 1,000 roundtrips took 22.015148 ms in the standalone
  boundary test run. This is observational, with no speed threshold.

### Verification

Final gate logs and exit files: `conformance/runs/i60-qa/` (git-ignored).
Rust commands run from `rust/`; npm commands run from `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | final source formatted |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | all targets and features |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test` (fresh final run) | 0 | 766 passed, 0 failed, 17 ignored, summed over 69 result summaries; includes all seven new tests |
| `cargo test -p octipus-tools --test browser_boundaries -- --nocapture` | 0 | 6 passed, 0 failed; benchmark above |
| `cargo test -p octipus-tools shutdown_reaps_a_browser_that_cannot_acknowledge_close --lib -- --nocapture` | 101 before fix, 0 after | deterministic stopped-child regression |
| `cargo test -p octipus-tools --test browser_parity --test browser_ext_parity` (two serial final runs) | 0, 0 | 3 + 3 passed each run; Node-peer and recorded-fixture comparisons, 114 browser ops and 77 extension ops |
| `pgrep -fa '[c]hrome-linux64/chrome'` after each final parity run | 1, 1 | both outputs empty: no matching processes |
| `npm test` (initial), `npm run test` (final) | 0, 0 | 205 passed, 0 failed in each top-level run; security child suite also reports 14 passed, 0 failed |
| `npm run lint` | 0 | 53 files checked, no fixes |
| `npm run typecheck` | 0 | no diagnostics |
| `npm run coverage` | 0 | native-group coverage ratchet passed |

Earlier checks must not be mistaken for passing gates: the first Octipus
`cargo test` wrapper returned `Execution timed out after 300000 ms`, without
a process exit result. A retry overlapped that still-running suite: the
targeted parity command exited 101 (4 passed, 2 failed) because the global
cleanup probe saw the other run's Chromium. The native full-suite retry then
hung in recorded browser replay and was terminated for diagnosis (cargo exit
101, child SIGTERM). All fresh final tests above ran serially and passed.
Initial fmt, clippy, deny and conformance checks also exited 0; clippy was
rechecked after adding the tests and after the shutdown fix, both exit 0.
The npm runs warn `Unknown env config "store-dir"`; their exits remain 0.

### Coverage, proxy table, cleanup and remaining work

- Contract coverage unchanged: HTTP 212/796 (26.6%), WS client-to-server
  4/26 (15.4%), WS server-to-client 6/24 (25.0%), MCP 88/88 (100%). Rust line
  coverage was not measured.
- Proxy table unchanged: neither browser group is registered with a native
  route/executor; the browser-extension WS endpoint stays with item #65.
  Node reference directories `src/`, `mcp-server/`, and `web/` are unchanged.
- Final Docker listings by test label and `octipus-rust` name show only six
  pre-existing `octipus-rust-db-test-2403948-*` containers, created at
  22:35:40 CET before this stage. They were left untouched. Every container
  created by this stage's tests was removed. No arena container was touched.
- Low-severity harness isolation issue tracked as plan item
  `cd121396-b93a-4151-b8f0-64dcce40a67f` (#146): the leak assertion scans global
  profile prefixes while its SERIAL mutex covers only one test binary.
  Until that follow-up is fixed, run browser test binaries serially. The
  follow-up must retain detection of leaks owned by each individual run.
- Existing selector/actionability/HTML5-drag and websearch-sharing gaps remain
  item `9601fe8b`; address-based egress judging remains the recorded deviation.
  No other scope was implemented. No push or GitHub action was performed.

## Item #60 review fixes — 2026-11-27

The code review of item #60 reproduced two lifecycle defects with
disposable probes (`conformance/runs/i60-review/cleanup-probes.log`). Both
are fixed; fixtures, parity normalization and recorded deviations are
unchanged.

- **Detached CONNECT tunnel outlived the proxy (medium).** `EgressProxy`
  claimed that dropping it stops every connection, but a tunnel's
  `copy_bidirectional` runs in a task spawned after the hyper upgrade, outside
  the accept loop's `JoinSet`, so aborting the loop left it running and bytes
  kept flowing upstream. `EgressProxy` now holds a `watch::Sender`; each
  tunnel selects on its receiver and ends when the sender drops, closing
  both ends. Plain-HTTP forwarding was already bounded: its upstream
  connection ends when the serving connection (and the response body it
  owns) is dropped.
- **Cancelled `BrowserBridge::send_command` left a pending entry (low).**
  The entry was removed only on timeout or answer; a caller dropping the
  future mid-wait (cancelled tool call) leaked it. A drop guard now removes
  the entry on every exit path.

Regressions in `rust/crates/octipus-tools/tests/browser_boundaries.rs`:
`bridge_cancelled_command_leaves_no_pending_entry` and
`proxy_drop_closes_open_connect_tunnels`. Both failed against the pre-fix
source (stashed) and pass after the fix.

| Check (logs in `conformance/runs/i60-fix/`) | Exit | Result |
|---|---|---|
| `cargo fmt --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | |
| `cargo test -p octipus-tools --test browser_parity -- --test-threads=1` | 0 | 3 passed |
| `cargo test -p octipus-tools --test browser_ext_parity -- --test-threads=1` | 0 | 3 passed |
| `cargo test` | 0 | 768 passed, 0 failed, 17 ignored (+2 regressions) |
| conformance `npm test` / `lint` / `typecheck` / `coverage` | 0 / 0 / 0 / 0 | coverage unchanged: HTTP 212/796, WS 4/26 and 6/24, MCP 88/88 |

No test Chromium remained after the runs. The proxy table is unchanged.
No containers were created by this stage; the six pre-existing
`octipus-rust-db-test-2403948-*` containers were left untouched. Browser test
binaries still run serially until item `cd121396` is resolved. Nothing was
pushed and no GitHub action was taken.

## Item #61 (3g-1e): github tool group in spaces and execution environments — 2026-11-28

Ported the identity rules of `runGhForCall` (src/tools/github/index.ts),
`ghEnv` (src/utils/gh.ts), `createSpaceToolHome`/`withToolHome`
(src/security/space-tool-env.ts), `environmentToolHome`
(src/security/environment-identity.ts) and `environmentCredentialOptions` +
the host path of `LocalShellOperations.exec` to the new module
`rust/crates/octipus-tools/src/environment.rs`. `ToolContext` gained
`space: Option<SpaceRun>` and `environment: Option<ExecutionEnvironment>`.
As with the other tool groups, the caller resolves them: the space's GitHub
token (`spaceGithubToken`), `can(role, 'run_agent_write')`, the member as git
author, `executionEnvironmentFor` and the decrypted vault bindings. Token
values are wrapped in `Secret`, whose `Debug` output does not print them.

- **Space turn:** with no token (or an empty one), the call is refused with
  Node's exact text and gh never runs. With a token, gh runs with
  `GH_TOKEN` = the space token. `HOME`, `XDG_CONFIG_HOME`, `GH_CONFIG_DIR` and
  `GIT_CONFIG_GLOBAL` point into a fresh 0700 tool home, which is seeded with
  `hosts.yml` and a credential helper only when the member's role may write.
  The host's identity variables are removed. Git hardening is appended after
  the home's `GIT_CONFIG_COUNT` pairs. The home is removed when the run ends.
  Egress judges `github.com` as the default host. A turn marked `in_space` or
  `own_turns_only` without a resolved `space` is refused (`NotExecuted`), so
  the host's gh is never used for it.
- **Host execution environment:** gh runs in `roots[0]`. Its base
  environment is `buildHostChildEnv` (with `hostIdentity`, built from the
  secret env vars of `contract/settings-registry.json`) or `buildChildEnv`
  (without it, plus the persistent `~/.octipus/runtime-homes/<user>/<env>`
  home and `HOST_IDENTITY_ENV` removed). `PATH` comes from
  `pathDirectories`/`runtimePath`, and the vault bindings are added. The
  answer and every error are masked with `redact_credential_data`: the
  binding values, plus inherited host credentials of 8 or more UTF-16 units
  when `hostIdentity` is set. An unavailable binding is an ordinary error,
  because Node marks it for tool id `shell`, not `github`. The
  `tokenizeSafe` refusal and the missing-cwd refusal match Node.
- `git.rs`: `is_sensitive_env_name` was extracted (used by `child_env` and the
  masking). This is not a behaviour change.

Parity: `rust/crates/octipus-tools/tests/github_space_parity.rs` +
`github-space-peer.test.ts` (vitest; it mocks only the caller-resolved
inputs) + `fixtures/github-space.json`. It covers 19 ops:

- refusals for a missing or empty token;
- owner, editor and commenter roles, with and without a member;
- a malformed token for a writer and for a commenter;
- a non-UUID space;
- egress allow and deny for github.com in a space;
- host environments with and without `hostIdentity`;
- masking of stdout and of the untrimmed stderr error;
- accepted exit 8;
- a missing vault binding;
- a quoted multi-line argument;
- a missing root.

Answers and logged gh runs (argv, cwd, identity variables, `hosts.yml`,
`.gitconfig`) show zero diff against Node. Every space tool home is checked
to be gone after its run. A Rust-only test checks that unresolved space turns
and SSH/sandbox backends never start gh.

| Check (logs in `conformance/runs/i61/`) | Exit | Result |
|---|---|---|
| `cargo fmt --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | |
| `RECORD_GITHUB_SPACE_FIXTURE=1 cargo test -p octipus-tools --test github_space_parity -- --test-threads=1` (Node vs Rust) | 0 | 3 passed, 1 ignored (child) |
| `cargo test -p octipus-tools --test browser_parity -- --test-threads=1` | 0 | 3 passed |
| `cargo test --no-fail-fast -- --test-threads=1` | 0 | 775 passed, 0 failed, 18 ignored |
| conformance `npm test` / `lint` / `typecheck` / `coverage` | 0 / 0 / 0 / 0 | HTTP 212/796, WS 4/26 and 6/24, MCP 88/88 (unchanged) |

A first parallel `cargo test` run hung in `browser_parity` (a defunct
Chromium) and was killed with SIGTERM (exit 101). This is the known
isolation issue `cd121396` (#146). The suite was rerun serially and passed,
as shown above.

### Deviations (open)

- SSH and sandbox execution environments are refused (`NotExecuted`, nothing
  runs), whereas Node runs them. Tracked as plan item `33c6d282` (3e-3c).
- Not ported for environment runs: the managed SSH agent
  (`security.shellSshAgent`, off by default), the command's managed temporary
  directory, `npm_config_store_dir`, and the shell egress proxy. Output is cut
  at 1 MiB, whereas Node drops whole chunks past the cap.
- Vault bindings are decrypted by the caller before the call, not inside the
  runtime consumer as Node does. The values stay in `Secret`.
- Pre-existing personal-path divergence found: for non-array JSON, Node's
  `pr_checks` throws `checks is not iterable` while Rust answers. Tracked as
  plan item `9d035ffe` (3g-1f).
- The proxy table is unchanged: `Github` is not yet registered with a native
  executor. It may now be registered for space sessions once the caller fills
  `ToolContext::space`.

No containers were created; the six pre-existing
`octipus-rust-db-test-2403948-*` containers were left untouched. Nothing was
pushed and no GitHub action was taken.

## Item 61 independent QA — 2026-11-28

Scope: test implementation `f93c9bee` on `rust-port`, restricted to GitHub
space identity and host execution-environment credential masking. Decisions
D1–D5 and production registration are unchanged.

### Finding and fix

**Low severity: the temporary space tool home was created with mode 0755.**
The contract in `environment.rs` requires 0700. The new
`space_homes_keep_credentials_private_and_separate` unit test failed before
the fix: `left: 493`, `right: 448` (0755 versus 0700). Credential files were
already 0600; this finding concerns directory traversal/listing by other
local users, not demonstrated disclosure of token contents. Fix commit
`b00eed6e` requests 0700 from `tempfile::Builder` at creation. The regression
also checks all three private file modes, two simultaneously live homes with
different tokens, and independent cleanup. The same command now passes.

### Tests and retained evidence

- `rust/crates/octipus-tools/src/environment.rs`: the permissions and
  concurrent-home regression above.
- `rust/crates/octipus-tools/tests/github_space_parity.rs`: 18 added live
  Node-peer operations. Six cover a selected host environment combined with
  missing, empty, whitespace-only, NBSP-containing or valid space tokens,
  including a failed gh call. Ten alternate space tokens and host/isolated
  environment bindings across success and stderr failures, with quoted and
  Unicode arguments. Two check the inherited-secret masking boundary: seven
  ASCII characters remain visible; eight ASCII characters and four astral
  characters (eight UTF-16 units) redact. Answers and gh logs match Node.
- Two additional Rust-only refusal cases cover unresolved `in_space` and
  `own_turns_only` contexts even with a usable host environment. All probes
  now use the isolated fake gh; no refusal probe can reach the owner's gh.
- `tests/fixtures/github-space-qa.json` beside the test records those 18
  added operations from Node. The existing Rust-only fixture test replays
  them too, retaining the checks after Phase 6 removes Node. Original
  `github-space.json` is unchanged; no normalization rules were changed.
- An explicit, ignored-by-default benchmark runs 30 fake-gh space calls and
  checks successful answers and home cleanup, without timing assertions.
  After the fix: 645.799496 ms total, 21.526649 ms/run. An earlier run measured
  951.133392 ms total. These include child startup and fake gh; they are not
  a production latency or Node/Rust performance comparison.

### Verification

Cargo commands used cwd `/home/patrice/Github Rep/octipus-rust/rust`;
conformance commands used its sibling `conformance/` directory.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --check` | 0 | Final check; first development check exited 1 for new-test formatting, corrected with `cargo fmt` |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | All three invocations passed, including final fixture code |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test --workspace --exclude octipus-tools --no-fail-fast` | 0 | 602 passed, 0 failed, 9 ignored; `conformance/runs/i61-qa/workspace.log` |
| `cargo test -p octipus-tools --no-fail-fast -- --test-threads=1` | 0 | 177 passed, 0 failed, 10 ignored; `conformance/runs/i61-qa/tools.log` |
| `cargo test -p octipus-tools --test github_space_parity -- --test-threads=1` | 0 | Final fixture-persistence rerun: 6 passed, 0 failed, 2 ignored |
| `RECORD_GITHUB_SPACE_QA_FIXTURE=1 cargo test -p octipus-tools --test github_space_parity -- --test-threads=1` | 0 | Records the new Node evidence; 6 passed, 0 failed, 2 ignored |
| `cargo test -p octipus-tools --lib environment::tests -- --test-threads=1` | 0 | Final focused run: 5 passed, 0 failed |
| `cargo test -p octipus-tools --test github_space_parity benchmark_space_github_runs -- --ignored --exact --nocapture` | 0 | Both explicit runs: 1 passed, 0 failed; times above |
| `npm test` | 0 | `tests 205`, `pass 205`, `fail 0` |
| `npm run lint` | 0 | `Checked 53 files`; no fixes |
| `npm run typecheck` | 0 | No diagnostics |
| `npm run coverage` | 0 | HTTP 212/796 (26.6%), WS 4/26 (15.4%) and 6/24 (25%), MCP 88/88 (100%); native-group ratchet passed |

The two disjoint Cargo package runs cover the complete workspace: 779
passed, 0 failed, 19 ignored. Tools were serial to avoid the known Chromium
isolation issue; their browser parity tests passed (3/3). The final changed
GitHub test file was rerun after recording the extra fixture. Coverage above
is contract coverage; Rust line/branch coverage was not collected.

Earlier attempts are not hidden: focused GitHub runs before fixture work
exited 0 with 3, then 5, then 6 passing tests. The environment unit run
initially exited 101 (4 passed, 1 failed, exposing 0755), followed by a
repair compile failure, exit 101: `error[E0599]: no associated function or
constant named from_mode found for struct Permissions in the current scope`.
Importing `PermissionsExt` fixed it. The first extra-fixture recording probe
missed its environment flag and exited 101 (2 passed, 4 failed), with
`No such file or directory` for the not-yet-generated fixture. The explicit
shell-prefix recording command and subsequent ordinary run both passed.
Each conformance npm command emitted `npm warn Unknown env config "store-dir"`.

The initial broad serial Cargo attempt through Octipus codemode returned
`Error: Execution timed out after 300000 ms`; it supplied no process exit
code. Its driver was stopped and the active test child finished cleanup.
That attempt is not a passing baseline. The final disjoint runs above used
the native terminal and returned actual process exit codes. Octipus dispatch
then recovered. Full-stack Playwright and backend `compare` were not rerun;
this item adds library-level fake-service parity, not native route ownership.

### Proxy state, deviations and cleanup

Proxy/native-route registry unchanged. `Github` still has no registration in
the native executor, and callers must resolve `ToolContext::space`. Existing
SSH/sandbox refusals (`33c6d282`), managed-agent/tempdir/store-dir/egress-proxy
gaps, output-cap deviation, caller-resolved vault bindings and personal
`pr_checks` divergence (`9d035ffe`) remain as recorded above. No new user
decision or upstream change is required by this QA fix.

After both full test runs, `docker ps -a --filter label=octipus-rust-test=1`
returned only the six pre-existing `octipus-rust-db-test-2403948-*` containers.
All containers created by this stage's tests were removed by their helpers;
the pre-existing containers and every `octipus-arena-*` container were left
untouched. No push, remote GitHub action, main-checkout change or store-repo
change was made.

### Review fixes (item #61) — 2026-11-28

The code review of `f93c9bee`/`b00eed6e`/`143c86c4` found three defects in
`rust/crates/octipus-tools/src/environment.rs`. All three are fixed:

- **Unbounded output buffering.** `drain` used `read_to_end`, so a chatty
  command could grow memory without limit before the 1 MiB UTF-16 cap was
  applied. `Drain` now keeps at most `3 × MAX_OUTPUT_SIZE` bytes, which always
  covers the first `MAX_OUTPUT_SIZE` UTF-16 units, and keeps reading and
  discarding the rest so the writer never blocks.
- **Deadline not enforced through pipe completion.** The wait loop stopped
  watching the deadline once the direct child exited, then blocked on joining
  the readers while descendants held the pipes (`sleep 30 & exit 0`).
  `wait_closed` now waits for Node's `close` (child exited and both pipes
  closed). At the deadline it kills the process group, reporting `killed`
  only if the child itself was still running, as Node does. Deliberate
  deviation: if a descendant has left the group (`setsid`), Node hangs, while
  Rust returns what was read after a 500 ms grace.
- **Empty vault binding.** Node refuses with `if (!value)`, so an empty secret
  is refused like a missing one. Rust now does the same before anything runs.
  Node-peer evidence is persisted as `empty_binding` in
  `tests/fixtures/github-space-qa.json`, with zero diff and no `gh` run.

New tests: four `environment::tests` unit tests (bounded drain, deadline
with in-group and escaped descendants, deadline kill, empty binding) and
`empty_and_missing_credential_bindings_match_node`.

| Check (logs in `conformance/runs/i61-fix/`) | Exit | Result |
|---|---|---|
| `cargo fmt --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | |
| `cargo test` | 0 | 784 passed, 0 failed, 19 ignored |
| conformance `npm test` / `lint` / `typecheck` / `coverage` | 0 / 0 / 0 / 0 | coverage unchanged |

Proxy and native-route registry unchanged; `Github` is still not registered
for space sessions. No containers were created beyond those the test helpers
remove. No push and no GitHub action.

## Item #62 (3g-2): wave-3b tools — microsoft365 group (others split off) — 2026-11-28

### Completed scope

Item #62 named four tool groups. Each one depends on a different subsystem
that is not native yet: the OAuth manager, the mail repository and SMTP
send, and telephony. This stage delivers `microsoft365`, which is pure
Graph HTTP once a token is available. The remaining groups are new plan
items, each with acceptance criteria: 3g-2b google-workspace (`66ae9f79`),
3g-2c OAuth manager native behind `OAuthTokens` (`6ef13bc9`, carrying the
consistency-audit constraint on refresh deletes), 3g-2d voice tools over a
telephony trait (`f89d9682`), and 3g-2e mail tools with the mail repository,
drafts and SMTP send (`7d59b40c`, placed before 4f-2).

- `octipus-tools::microsoft365` (`rust/crates/octipus-tools/src/microsoft365.rs`)
  ports all 29 handlers of `src/tools/microsoft365/*.ts` (mail 8, calendar 6,
  OneDrive 5, To Do 5, contacts 5). Schemas, descriptions, permission
  actions, the manifest's 11 permissions (`delete` dangerous) and the
  `readsAreUntrusted` sources (`untrusted_source`, `microsoft365:<action>`
  for every `*_read` handler) are Node's.
- The token comes through the `OAuthTokens` trait (`getValidToken(userId,
  'microsoft')`); `None` gives Node's "Microsoft 365 not connected…" error
  and a trait error propagates its message, with no Graph request either way.
  The Graph root is a constructor argument (`Microsoft365::new` uses
  `https://graph.microsoft.com/v1.0`, `with_root` takes a fake).
- `graphApi` is reproduced with `Authorization` and `Content-Type:
  application/json` on every call, a body serialised with `JSON.stringify`
  rules (`js::stringify`), the 30 s `fetchWithTimeout` deadline, the error
  `Microsoft Graph error (<status>): <JSON.stringify(body or {})>`, `{
  success: true }` for 204 and `response.json()` otherwise (BOM dropped,
  empty body gives `Unexpected end of JSON input`). `drive_download` and
  `drive_upload` keep their direct fetches (no JSON content type on the
  download, `text/plain` on the upload, the body as `String(content)`).
- JavaScript semantics kept: `??` defaults, truthiness checks, template
  coercion of ids, limits and skips into paths (`String(v)`),
  `encodeURIComponent` of queries, `emails.length >= limit` and `skip +
  limit` with JavaScript's relational and `+` coercion (`"5" + 20` is
  `"520"`), `result?.value || []`, and `mail_process_batch`'s concurrent
  detail calls (`join_all` in the role of `Promise.all`). A failed or
  malformed detail becomes an error entry; Node's uncaught `TypeError`s are
  reproduced with V8's text (`messages.map is not a function`, `Cannot read
  properties of null (reading 'id')`, `args.attendees.split is not a
  function`).

### Parity

`tests/microsoft365_parity.rs::rust_matches_node` runs the manifest plus 95
calls through Node's handlers (`tests/microsoft365-peer.test.ts`, with the
OAuth manager mocked and Graph's host rewritten by a fetch wrapper) and
through `Microsoft365`, each against a fresh fake Graph
(`tests/fake-graph.py`). Answers are equal for all 96 entries. The 98 Graph
requests (method, raw path and query, Authorization, Content-Type and body
text) are equal after sorting; the sort exists because the batch's detail
calls are concurrent. Coverage includes every handler, missing required
parameters, unknown tool, numeric/string/bool/array/null limits and skips,
404/500/401 errors with JSON, text and empty bodies, 204, empty and `null`
200 bodies, a BOM, a redirect, non-UTF-8 download bytes, unusual
`value`/detail shapes in the batch, attendee splitting and non-string
attendees, and missing or failing tokens for a Graph call and both direct
fetches. `rust_matches_the_recorded_fixture` replays
`fixtures/microsoft365.json` without Node. `no_token_no_request` checks
that no request reaches Graph without a token.

### Verification

Logs (git-ignored): `conformance/runs/i62/`.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test` | `rust/` | 0 | 789 passed, 0 failed, 19 ignored, 71 summaries; `microsoft365_parity` 3 passed |
| `RECORD_M365_FIXTURE=1 cargo test -p octipus-tools --test microsoft365_parity rust_matches_node` | `rust/` | 0 | fixture recorded |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | 205 passed; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native groups unchanged |

No containers were created. Six `octipus-rust-db-test-2403948-*` containers
from 2026-11-27 22:35 are still running; their owning process (pid
2403948) has exited. They are from an earlier stage and were left alone. No
push and no GitHub action.

### Proxy table

Unchanged. `Microsoft365` is not registered on a native route or in a native
agent runtime, and Node has no HTTP route for this tool group.

### Deviations (open)

- A 2xx body that is not JSON gives `Unexpected token in JSON: <serde
  error>`. Node gives V8's `SyntaxError` text. Empty bodies match.
- Transport failures give `fetch failed` and timeouts give `The operation
  was aborted due to timeout`, which are undici's messages. Node's
  `err.cause` details are not carried.
- reqwest follows up to 10 redirects, while undici follows up to 20.
- `checkAvailability` (the vault lookup for the OAuth client id) is not
  ported. Availability belongs to the registry item.
- The OAuth manager is not native (item 3g-2c). Until then the host must
  supply `OAuthTokens`.
- The untrusted envelope is not applied by the Rust executor yet. The
  group exposes the source (`untrusted_source`) that the executor will use.

## Item #62 independent QA — 2026-11-28

Tested implementation `0b00ba9e` on `rust-port`. Added four integration
tests in `rust/crates/octipus-tools/tests/microsoft365_parity.rs`:

- Every required field, independently omitted and set to null, across all
  handlers that declare required fields (62 scenarios). Node and Rust agree;
  missing-field errors win over an OAuth error and neither sends a Graph request.
- Pagination and optional-field boundaries (58 scenarios): zero, negative,
  false, empty string, hexadecimal/whitespace numeric strings, arrays, objects,
  nullish defaults, calendar selection, contact updates and upload coercion.
  Both answers and captured HTTP requests match Node.
- One mixed-result batch preserves input/result order, keeps a failed detail
  as an error entry, sends exactly one list plus three detail requests, and
  sends the list before any details. This checks causal order separately from
  the existing globally sorted request comparison.
- Reusing one group across alternating users performs a fresh token lookup
  for each call with provider `microsoft`, never reuses another user's token,
  and sends no request for a disconnected user.

Existing 29-handler manifest/parity scenarios and recorded fixture remain
unchanged. No production behavior changed and no new defect was reproduced
in the exercised scenarios.

### Verification

Durable, git-ignored gate logs and actual subprocess exit codes:
`conformance/runs/i62-qa/` (`results.json`, individual logs). Rust totals are
summed from all 71 test-result summaries, including doc tests.

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo test -p octipus-tools --test microsoft365_parity` (baseline) | `rust/` | 0 | 3 passed; 0 failed |
| `cargo test -p octipus-tools --test microsoft365_parity -- --nocapture` | `rust/` | 0 | 7 passed; 0 failed; 62 required-field + 58 optional/pagination scenarios |
| `cargo fmt --check` | `rust/` | 0 | no formatting errors |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | no warnings |
| `cargo test` | `rust/` | 0 | 793 passed; 0 failed; 19 ignored; 608.74 s |
| `cargo deny check` | `rust/` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` | `conformance/` | 0 | 205 passed; 0 failed; 0 skipped |
| `npm run lint` | `conformance/` | 0 | Checked 53 files; no fixes applied |
| `npm run typecheck` | `conformance/` | 0 | tsc completed |
| `npm run coverage` | `conformance/` | 0 | HTTP 212/796; WS 4/26 + 6/24; MCP 88/88; native-group gate passes |

The focused batch timing was Node 1.203800849 s and Rust 102.869986 ms.
These observations include fake-server and peer/runtime startup; they do not
establish backend request latency or a performance ratio. Request count and
ordering are deterministic assertions; elapsed time has no pass threshold.
Rust source line/branch coverage was not measured.

Conformance npm invocations emit the existing environment warning:
`npm warn Unknown env config "store-dir". This will stop working in the next major version of npm.`
All four commands nevertheless exit 0; no global npm configuration was changed.

### Acceptance, proxy state and remaining scope

Microsoft365 fake-Graph parity and all four Rust gates pass. The original
fake IMAP/SMTP/Graph/Google criterion is only met for Graph in this item;
the broader criterion is not complete. Verified pending plan items and their
ordering: Google `66ae9f79`, OAuth manager `6ef13bc9`, voice `f89d9682` all
precede codemode `3h`; mail `7d59b40c` precedes native email/mail/calendar
`4f-2`. Do not mark those groups verified from this QA.

Proxy table and native-route registry unchanged. Microsoft365 is still a
library group without native runtime registration. Existing deviations above
(malformed JSON error text, redirect limit, OAuth host/availability and
untrusted-envelope integration) remain open; these tests do not close them.
No full-stack web E2E or route-level differential compare was run for this
library-only QA item.

Docker inventories before and after the gates (`docker ps -aq`, exit 0
each) contain the same IDs: no stage-created container remains. Pre-existing
containers and all `octipus-arena-*` containers were left untouched. Node
reference directories and the user's main checkout were not changed. No
push or GitHub action.

### Handoff — 3g-2 Microsoft365 review fix (empty token)

Review of `0b00ba9e`/`03b8362a` found that an OAuth token of `Some("")`
reached Graph in Rust while Node's `if (!token)` rejects it before any
request. `Microsoft365::token` now filters empty strings, so every Graph
call and both direct OneDrive fetches return the connection-required error.
The parity token stub and the Node peer gained a `u-empty` user, and the
token-outcome ops (`mail_list`, `drive_download`, `drive_upload`) now run for
`u-none`, `u-empty` and `u-throw`. The fixture was re-recorded from Node
(`RECORD_M365_FIXTURE=1`): three new answers, all "Microsoft 365 not
connected…", and zero new Graph requests. With the filter removed,
`rust_matches_node`, `rust_matches_the_recorded_fixture` and
`no_token_no_request` fail, so the guard is what closes the gap.

| Command | Cwd | Exit | Result |
|---|---|---|---|
| `cargo test -p octipus-tools --test microsoft365_parity` | `rust/` | 0 | 7 passed |
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 793 passed, 0 failed, 19 ignored |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `npm run test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | 205 tests |

Proxy table, native-route registry and the other open deviations
(malformed JSON text, redirect limit, OAuth host/availability, untrusted
envelope) are unchanged. No container was created; no push or GitHub action.

### Handoff — 3g-2 google-workspace parity (QA gap: fake Google)

QA of `e81f8b69` failed item #62 because only the Graph part of its
"fake IMAP/SMTP/Graph/Google" criterion was proven. This stage closes the
Google part. `octipus-tools::google_workspace`
(`rust/crates/octipus-tools/src/google_workspace.rs`) ports all 36 handlers
of `src/tools/google-workspace/*.ts` (Gmail 9, Calendar 6, Drive 5, Sheets
4, Docs 3, Contacts 4, Tasks 5) with Node's schemas, descriptions,
permission actions (including `gmail_label` gated as `email_read`), the 13
manifest permissions (`delete` dangerous) and the `readsAreUntrusted`
sources (`google-workspace:<action>` for every `*_read`). The token comes
through the existing `microsoft365::OAuthTokens` trait with provider
`google`; an absent, empty or failing token gives Node's error with no
request. Google's absolute URLs on seven hosts become `root + host/path`
(`GoogleWorkspace::new` uses `https://`, `with_root` takes a fake).
`microsoft365.rs` now shares its request helpers (`raw`, `str_arg`,
`js_template`, `fetch_error`, `json_body`, `utf8_decode`) and a
prefix-parameterised `ok_or_api_error`; its behaviour is unchanged.

JavaScript semantics kept: `||` defaults (not `??`), truthiness,
`String(v)` in URLs and the MIME/multipart bodies, `encodeURIComponent`,
base64url of the Gmail MIME message, `JSON.parse(String(v))` for
`sheets_write`, `.split is not a function` for non-string label/attendee
lists, and the Gmail listing's `Promise.all`: the list `TypeError`s
(`listResult.messages.map is not a function`, null list, null message),
per-detail header `TypeError`s (non-iterable headers, null item, missing,
null or non-string `name`), a synchronous throw winning over network
failures, and `gmail_process_batch` turning a failed detail into
`{id, threadId, error}`.

Parity harness: `tests/google_workspace_parity.rs` runs the same ops
through Node's `GoogleWorkspaceTool` handlers
(`tests/google-workspace-peer.test.ts`, a fetch wrapper rewriting
`https://<host>.googleapis.com` to the fake) and through the Rust group,
each against a fresh `tests/fake-google.py`; answers and the requests Google
saw (method, path, Authorization, Content-Type, body) must be equal. The
main op list (131 ops plus the manifest) is recorded as
`tests/fixtures/google_workspace.json` (`RECORD_GOOGLE_FIXTURE=1`: 132
answers, 170 requests, 33 error answers). Further live tests: 94
required-field cases (absent and `null`, ahead of a failing token), 54
optional-field `||` cases, 16 metadata-shape cases, and per-user token
lookups without caching. A mutation of one header `TypeError` text makes
`metadata_shapes_match_node` fail.

Deviations (recorded, not closed): a pair of failing Gmail details races in
Node (`Promise.all` takes the first in time); Rust takes the first by index,
so the scenarios keep at most one failing detail in a list without
try/catch. A `__proto__` header name would reparent Node's header object;
ignored. `sheets_write` uses serde's parser, which rejects lone-surrogate
escapes `JSON.parse` accepts. Malformed-JSON error text, redirect limit,
OAuth host/availability (`checkAvailability` reads the vault, not native)
and untrusted-envelope integration remain open as for Microsoft365.

Not covered by this item, with the reason: the mail tools
(`src/tools/mail`) read the mail repository filled by the IMAP sync and send
drafts over SMTP (`reposFor(context).mail`, `sendDraft`); neither the mail
repository nor SMTP send exists in Rust (`octipus-db` has no mail module),
so a fake IMAP/SMTP scenario has nothing native to run against. That is
item 3g-2e (`7d59b40c`). The voice tools need `getTelephonyProvider`,
`CallManager` and the settings service, item 3g-2d (`f89d9682`). Item #62's
IMAP/SMTP criterion therefore still depends on `7d59b40c`.

| Command (logs in `conformance/runs/i62-google/`) | Cwd | Exit | Result |
|---|---|---|---|
| `cargo test -p octipus-tools --test google_workspace_parity` | `rust/` | 0 | 7 passed |
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | |
| `cargo test` | `rust/` | 0 | 801 passed, 0 failed, 19 ignored (`microsoft365_parity` 7 passed) |
| `npm run test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | 205 tests; coverage unchanged |

Proxy table and native-route registry unchanged; google-workspace is a
library group without native runtime registration, like microsoft365. A
first `cargo test` attempt was stopped by the stage's 10-minute background
limit and left four `octipus-rust-db-test-cron-1466291-*` containers; they
were removed and the rerun's before/after container lists are identical.
No push and no GitHub action.

## Item 62 Google Workspace independent QA handoff — 2026-11-28

QA of `f738c918` added three tests in
`rust/crates/octipus-tools/tests/google_workspace_parity.rs`: missing, empty
and failing OAuth tokens make no request and a subsequent valid call recovers;
Gmail batches preserve Node answers and repeat-call results with an exact
4 + 1 + 4 request budget; twelve structured-value and Unicode/CRLF boundary
cases match Node for Gmail search and Sheets write. Differential runs use
fresh private fake Google servers and temporary directories. The batch timing
is informational, with no machine-dependent pass threshold: 75.872266 ms
for three Rust calls and nine requests, including fake-server startup.

| Command | Cwd | Exit | Evidence |
|---|---|---|---|
| `cargo test -p octipus-tools --test google_workspace_parity --test microsoft365_parity` (baseline) | `rust/` | 0 | Google 7 passed, Microsoft365 7 passed |
| `cargo test -p octipus-tools --test google_workspace_parity --test microsoft365_parity -- --nocapture` | `rust/` | 0 | Google 10 passed, Microsoft365 7 passed; zero differential mismatch |
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `timeout 3600 cargo test` | `rust/` | 0 | 804 passed, 0 failed, 19 ignored across 72 result summaries |
| `npm test` | `conformance/` | 0 | 205 passed, 0 failed |
| `npm run lint` | `conformance/` | 0 | 53 files checked |
| `npm run typecheck` | `conformance/` | 0 | |
| `npm run coverage` | `conformance/` | 0 | HTTP 212/796; WS client 4/26, server 6/24; MCP 88/88; native-group ratchet passes |

Full Rust log and actual exit code are retained in ignored files
`conformance/runs/i62-google-qa-cargo-test.log` and
`conformance/runs/i62-google-qa-cargo-test.exit`. No Rust line/branch coverage
measurement was run. npm emitted the non-blocking existing warning
`Unknown env config "store-dir"`. No new defect reproduced; existing Google
and inherited deviations remain open, including Gmail double-failure race
order, `__proto__` headers and Sheets lone-surrogate escapes.

Production handlers, fixtures, proxy table and native-route registry are
unchanged. This proves library-handler parity for Graph and Google only;
IMAP/SMTP remains dependent on `7d59b40c`, voice on `f89d9682`, and native
OAuth-manager integration on `6ef13bc9`. No full-stack web or Node/Rust HTTP
compare run is claimed by this QA stage. Stage-created database containers
were removed by test cleanup; the six inherited `octipus-rust-db-test-2403948-*`
containers remain untouched. No pushes or GitHub actions; D1–D5 preserved.

## Item #62 (3g-2): mail tool group with fake SMTP/IMAP parity — 2026-11-28

### Completed scope

QA failed item #62 because its "fake IMAP/SMTP" criterion had no evidence.
This stage closes it for the tool layer. `octipus-tools::mail`
(`rust/crates/octipus-tools/src/mail.rs`) ports `src/tools/mail/index.ts`
(`list_mail_accounts`, `list_mail`, `read_mail`, `save_mail_draft`,
`send_mail_draft`; permissions `read`/`draft` ALLOW, `send` ASK and
dangerous) together with the code that the tool runs:

- `drafts.ts`: `parseRecipients`, `isMailAddress`, `cleanSubject`,
  `cleanBody`, `replyDraft`, `replySubject`, the quote and
  `replyProtectionLevel`.
- `send.ts`: `sendDraft` (claim, recheck, outcome recorded through
  `finishSend`), `composeMessage` and the best-effort `appendToSent`.
- `hosts.ts`: `pinMailHost`. `octipus_models::ssrf::non_standard_ip_literal`
  is now public so this code can use it.
- `secrets.ts`: `outgoingPassword`.

SMTP goes through lettre 0.11 (rustls/ring). The IMAP Sent copy uses a
minimal client built on tokio-rustls (LOGIN, LIST, APPEND to `\Sent`,
LOGOUT). The parts that are not native yet come through the `MailHost`
trait: the Postgres mail repository with its RepoScope, the vault system
secrets `mail:<id>:<side>`, `readLevel` and `emailChannel.accountId`.
Implementing that trait natively is what remains of plan item `7d59b40c`;
its detail has been updated to say so.

`tests/mail_parity.rs` runs 80 ops through Node's real handlers
(`tests/mail-peer.test.ts`, using real nodemailer and imapflow) and through
Rust. Each side runs against a fresh fake SMTP+IMAP server
(`tests/fake-mail.py`), and both sides start from the same seed and use the
same in-memory store. The test compares:

- every answer;
- the store state after the run (statuses, errors, Message-ID domain);
- the 102 recorded `readLevel` calls;
- the 14 server receipts: envelope, SMTP login user, Sent folder and flags,
  and the parsed message.

Covered cases include list filters, limits and channel exclusion,
truncation, replies (reply-all deduplication, Reply-To, `aw:`, Japanese
B-encoding), recipient errors, and send outcomes. The send outcomes are:
sent, not a draft, no recipient, no outgoing server, 550 rejection, 535
login failure, a local host refused, no password, the shared-host password
fallback, ECONNREFUSED, a public unencrypted host, an invalid host, an
ambiguous IP, too many recipients, the channel mailbox, and a store failure.
`fixtures/mail.json` holds Node's side, recorded with
`RECORD_MAIL_FIXTURE=1`. A mutation check (wrong transfer encoding) made
the server-receipt comparison fail as expected.

### Deviations (open)

- The MIME message is not byte-identical to nodemailer's. Encoded words and
  quoted-printable soft breaks are split at different places. The test
  compares header order, unfolded decoded values, the transfer-encoding
  choice and the decoded body; Message-ID and Date are checked by shape.
- Partial RCPT rejection: nodemailer still sends to the accepted
  recipients, while lettre fails the whole send. Not exercised by the test.
- lettre's `Address` parser may refuse addresses that `isMailAddress`
  accepts. TLS and non-refused socket errors carry lettre's text instead of
  Node's.
- The IMAP command sequences differ (imapflow uses AUTHENTICATE PLAIN and a
  delimiter query). Rust finds the Sent folder only by its `\Sent` flag;
  imapflow also guesses from folder names.
- UTF-16 slicing in the middle of a surrogate pair rounds up (inherited).
  Non-ASCII case folding uses Rust's `to_lowercase`.
- The `headers` option of `sendDraft` (Auto-Submitted for email-channel
  replies) is not ported, because the tool never sends from the channel
  mailbox.
- The store is an in-memory stand-in on both sides. SQL semantics, scoping,
  the real vault and session levels are part of `7d59b40c`.

| Command (logs in `conformance/runs/i62-mail/`) | Cwd | Exit | Result |
|---|---|---|---|
| `RECORD_MAIL_FIXTURE=1 cargo test -p octipus-tools --test mail_parity`, then the same without the variable | `rust/` | 0 / 0 | 1 passed each |
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `timeout 3600 cargo test` | `rust/` | 0 | 808 passed, 0 failed, 19 ignored (73 summaries) |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | 205 tests; HTTP 212/796, WS 4/26 and 6/24, MCP 88/88 |

The proxy table and the native-route registry are unchanged. Like
microsoft365 and google-workspace, mail is a library group. The container
list was the same before and after the run. Voice (`f89d9682`) and the
native OAuth manager (`6ef13bc9`) remain open. Nothing was pushed and no
GitHub action was taken; D1–D5 are untouched.

## Item 62 mail tool QA handoff — 2026-11-28

QA adds four tests and one opt-in benchmark to
`rust/crates/octipus-tools/tests/mail_parity.rs`:

- Recipient validation, case-insensitive deduplication, header-name cleaning,
  invalid argument shapes and exact UTF-16 subject/body boundaries.
- Literal IPv4/IPv6 host policy: private-network consent, public plaintext
  refusal, TLS/STARTTLS allowance, malformed hosts and ambiguous IP rejection.
  These checks perform no DNS lookup or external connection.
- Twenty additional live Node/Rust operations against fresh fake SMTP/IMAP
  servers: 50/51-recipient send boundary, duplicate sends, rejected-send retry,
  invalid message ids and recipients, list-limit coercion and Unicode drafts.
  Answers, final store state and both server receipts match Node exactly.
- Fixture evidence: nine SMTP receipts, five IMAP Sent copies; validation
  failures leave drafts editable, transport/credential failures leave failed
  messages retryable. Fixture reads share the recorder mutex.
- Manual draft parser benchmark: 100 iterations of 50 recipients plus a
  100,000-character body; retained run took 696 ms in the debug test build.
  No timing assertion or Node performance comparison is claimed.

Initial focused baseline passed (one test). The first expanded
`cargo test -p octipus-tools --test mail_parity -- --nocapture` exited 101
(three passed, one failed, one ignored): the new assertion expected
`"A B C"`, while the sanitizer preserves `"A B  C"`. Correcting that test
expectation gave exit 0 (four passed, one ignored). Adding the fixture-evidence
test gave five passed, one ignored. No production fix was needed.

The initial full `cargo test` completed with exit 0: 808 passed, zero failed,
19 ignored across 73 summaries. Its Octipus codemode wrapper returned
`Execution timed out after 300000 ms`; the child continued and wrote exit 0
to `conformance/runs/i62-mail-qa-baseline.exit`. Local process/log checks
confirmed its progress and completion; the final full run uses the registered
background runner instead. An auxiliary schema probe returned
`Unknown tool 'call_discovered_tool'. Call list_tools to see the available tool names.`;
subsequent Octipus work uses supported codemode calls.

Retained logs and exit files use the `conformance/runs/i62-mail-qa-` prefix
(git-ignored). Final focused mail run and `RECORD_MAIL_FIXTURE=1` run both
exit 0, five passed and one ignored. Re-recording leaves the fixture unchanged.
Graph and Google focused parity reruns exit 0 (seven and ten tests).
Conformance `npm test` exits 0 (205 passed); `npm run lint`,
`npm run typecheck` and `npm run coverage` each exit 0. Contract coverage stays
HTTP 212/796, WS client/server 4/26 and 6/24, MCP 88/88. No instrumented Rust
line/branch coverage was measured. npm emits its existing unknown `store-dir`
environment-config warning.

Scope remains library-handler parity. The native Postgres MailHost,
RepoScope, real vault and session protection integration belong to `7d59b40c`.
Voice (`f89d9682`) and native OAuth (`6ef13bc9`) remain separate. The preceding
handoff's MIME folding, partial RCPT rejection, address-parser/TLS error,
Sent-folder detection, Unicode and channel-header deviations remain open;
this QA does not establish parity for those documented gaps. Production
handlers, fixtures, proxy table, native-route registry and Node reference
directories are unchanged. D1–D5 stay fixed; no push or GitHub action occurred.

| Final command | Cwd | Exit | Evidence |
|---|---|---|---|
| `cargo fmt --check` | `rust/` | 0 | no formatting differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | pedantic checks clean |
| `cargo test` | `rust/` | 0 | 812 passed, 0 failed, 20 ignored; 73 summaries |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `cargo test -p octipus-tools --test mail_parity` | `rust/` | 0 | 5 passed, 1 ignored |
| `RECORD_MAIL_FIXTURE=1 cargo test -p octipus-tools --test mail_parity` | `rust/` | 0 | 5 passed, 1 ignored; no fixture diff |
| `cargo test -p octipus-tools --test microsoft365_parity --test google_workspace_parity` | `rust/` | 0 | 7 + 10 passed |
| `cargo test -p octipus-tools --test mail_parity benchmark_mail_draft_parsing -- --ignored --nocapture` | `rust/` | 0 | 1 passed; 696 ms retained run (365 ms earlier run) |
| `npm test` | `conformance/` | 0 | 205 passed, 0 failed |
| `npm run lint` | `conformance/` | 0 | 53 files checked |
| `npm run typecheck` | `conformance/` | 0 | no diagnostics |
| `npm run coverage` | `conformance/` | 0 | ratchet unchanged |

The final full-suite exit is retained in `i62-mail-qa-cargo-test.exit`.
After both full runs, the labelled container list contains only the same six
pre-existing `octipus-rust-db-test-2403948-*` containers documented by earlier
stages. No container created by this stage remains; no arena container was
touched. Review this QA together with implementation `009a6e67`; native mail
integration and disposition of the documented transport deviations remain
separate from this tested scope.

## Item #62 review fixes: mail header folding and injection — 2026-11-28

The Code Review stage for item #62 (mail tool group) was refused by the
provider ("flagged for possible cybersecurity risk", known issue #12), so the
coordinator did the review. Its interrupted attempt had already measured two
MIME regressions against Node: 50 recipients produced a 1,092-byte header
line (Node 66) and an encoded word reached 102 bytes (Node 52).

**Findings, all in `compose_message` (`rust/crates/octipus-tools/src/mail.rs`):**

- **No header folding (blocking).** `To`/`Cc` lists and `References` (up to
  4,000 characters from a reply chain) were written as one line. Enough
  recipients or a long chain broke the 998-byte line limit of RFC 5322 §2.1.1,
  which SMTP servers may refuse. nodemailer folds at 76.
- **Encoded words over the RFC 2047 limit (blocking).** Words were split at
  30 raw bytes, so quoted-printable words reached 102 characters (limit 75).
  nodemailer keeps each word within 52.
- **CR/LF from stored values reached the header (blocking, defence in
  depth).** `In-Reply-To` and `References` are copied from the stored original
  message without removing CR/LF, so a stored value could start a header of
  its own (for example `Bcc:`). nodemailer replaces CR/LF with spaces in every
  header value. Recipient names and subjects were already safe (names are
  cleaned, subjects with control characters are encoded).

**Fix:** one `header_line` builder for every header replaces CR/LF with spaces
and folds at whitespace before 76 characters. Unfolding gives back the value
exactly, so the decoded parity comparison is unchanged. `encode_words` now
sizes each word by its encoded length (at most 52 characters, as nodemailer
does) and leaves folding to `header_line`.

**Regression test:** `mail::tests::composed_headers_fold_and_cannot_be_injected`
composes a draft with 50 named recipients, 120 references, a German subject
and an `In-Reply-To` that contains `\r\nBcc: …`. It asserts that every header
line is at most 998 bytes, that no line starts with `Bcc:`, that every encoded
word is at most 75 characters, and that `To` folds within 76 characters and
still lists every recipient. On the old code it fails with
`line over 998: 1932 bytes`; with the fix it passes.

**Rest of the review:** host pinning resolves once, pins the first address,
refuses a host when any resolved address is private unless the account may use
the local network, and refuses unencrypted connections off the local network.
The recipient limit is checked before sending. No other blocking finding.
Node is not affected (nodemailer folds and strips CR/LF), so there is no
upstream PR.

**Gates (coordinator, after the fix):**

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| `rust/` | `cargo fmt --all --check` | 0 | No diff |
| `rust/` | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `rust/` | `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `rust/` | `cargo test` | 0 | 813 passed, 0 failed, 20 ignored |
| `rust/` | `cargo test -p octipus-tools --test mail_parity` | 0 | 5 passed, 1 ignored (Node peer vs Rust, fake SMTP/IMAP) |
| `conformance/` | `npm test`, `npm run lint`, `npm run typecheck`, `npm run coverage` | 0 each | All passed |

#### Item #62 mail — partial recipient rejection (QA fix, 2026-11-28)

**Defect (major):** an expanded differential test found that when the SMTP
server rejected some recipients but accepted others, Node delivered the message
to the accepted recipients and marked the draft sent, while Rust failed the
whole send. nodemailer sends `RCPT TO` for every recipient, keeps the rejected
ones aside and goes on to `DATA` while at least one was accepted. lettre's
transport aborted on the first rejected recipient.

**Fix:** `mail.rs` no longer uses lettre's `AsyncSmtpTransport`. A new
`smtp_send` runs the session on lettre's public `AsyncSmtpConnection`
(connect with implicit TLS or STARTTLS, `AUTH` with PLAIN/LOGIN, `MAIL FROM`,
one `RCPT TO` per recipient, `DATA`). It skips rejected recipients while any is
accepted. When every recipient is rejected, the error is the first temporary
(4xx) reply, else the last reply, which is the reply nodemailer's
`_envelopeError` picks. lettre's own `allow_partial_recipients` option was not
enough: it reports the last rejection, so the error stored on the draft
differed from Node when a 451 came before a 550. `SMTPUTF8` and
`BODY=8BITMIME` are sent only when the server announces them, as nodemailer
does.

**Tests:** the fake SMTP server answers `451 4.3.0 Try again later` for
recipients starting with `defer`. The new live differential test
`partial_recipient_rejection_matches_node` runs six drafts against Node and
Rust: accepted plus rejected in `To`, rejected `To` with accepted `Cc`,
accepted plus deferred, two rejected, deferred then rejected, and rejected then
deferred. Answers, store state and server receipts are equal. The test also
checks that only the three partly accepted sends reach `DATA` (each with only
`ok@example.org` in the envelope) and that the all-rejected errors are 550,
451 and 451. The recorded fixture did not change. TLS and STARTTLS paths are
not covered by the fake server, as before.

**Gates:**

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| `rust/` | `cargo fmt --check` | 0 | No diff |
| `rust/` | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `rust/` | `cargo test` | 0 | 814 passed, 0 failed, 20 ignored |
| `rust/` | `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `rust/` | `cargo test -p octipus-tools --test mail_parity` | 0 | 6 passed, 1 ignored |
| `conformance/` | `npm test`, `npm run lint`, `npm run typecheck`, `npm run coverage` | 0 each | 205 passed, 0 failed |

Proxy table and native-route registry are unchanged. The mail group is still
library-only. Voice (f89d9682) and the native OAuth integration (6ef13bc9)
remain open.

#### Item #62 mail — partial recipient QA (2026-11-28)

Verified implementation `bbaead61` on `rust-port`. Before changes,
`cargo test -p octipus-tools --test mail_parity` exited 0 (6 passed,
1 ignored), including the six-case partial-recipient differential and its
451/550 error selection assertions.

Added `recipient_order_limit_and_retry_match_node` in
`rust/crates/octipus-tools/tests/mail_parity.rs`. Six isolated live Node/Rust
cases cover accepted-last after permanent and temporary rejection, rejected
Cc, duplicate To/Cc addresses, exactly 50 recipients with only the last
accepted, all-temporary rejection, and temporary rejection in Cc. Every
draft is sent twice. Answers, final store state and fake SMTP/IMAP receipts
must match Node; explicit assertions require four deliveries to the accepted
address, no duplicate delivery on retries, and stable 451 errors on failed
retries. Temporary directories isolate test data; the existing serial guard
protects shared peer setup. Production code and recorded fixtures unchanged.

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| `rust/` | `cargo fmt` | 0 | Format new test |
| `rust/` | `cargo test -p octipus-tools --test mail_parity` | 0 | 7 passed, 0 failed, 1 ignored after addition |
| `rust/` | `cargo fmt --check` | 0 | No diff |
| `rust/` | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | No diagnostics |
| `rust/` | `cargo test` | 0 | 815 passed, 0 failed, 20 ignored across 73 summaries; Google 10, Microsoft365 7, mail 7 passed |
| `rust/` | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `conformance/` | `npm test` | 0 | 205 passed, 0 failed |
| `conformance/` | `npm run lint` | 0 | Lint gate passed |
| `conformance/` | `npm run typecheck` | 0 | Typecheck gate passed |
| `conformance/` | `npm run coverage` | 0 | Native-group coverage ratchet passed |
| `rust/` | `cargo test -p octipus-tools --test mail_parity benchmark_mail_draft_parsing -- --ignored --nocapture` | 0 | 1 passed; 100 iterations of 50 recipients and 100000-char body: 368.538686 ms; no timing threshold |

Evidence: `conformance/runs/i62-mail-partial-qa/` contains gate logs and
`results.json` with commands, exit codes and elapsed times. Contract coverage
is unchanged: HTTP 212/796 (26.6%), WS client/server 4/26 (15.4%) and 6/24
(25.0%), MCP 88/88 (100%). No instrumented Rust line/branch coverage was
measured. npm reports its existing unknown `store-dir` environment-config
warning; all npm gates exit 0.

Accept the mixed-recipient SMTP fix within tested library-handler scope.
No new defect found. TLS/STARTTLS remains untested by the plain-text fake;
other documented mail deviations and native MailHost integration remain
outside this acceptance. Voice (`f89d9682`) and native OAuth (`6ef13bc9`)
remain open. Proxy table and native-route registry unchanged. D1–D5 remain
fixed; no push or GitHub action occurred. After gates, the labelled container
list contains only the six pre-existing `octipus-rust-db-test-2403948-*`
containers; none created by this stage remain. No arena container touched.

## Item #63 (3g-2b): google-workspace tool group — 2026-11-28

### Completed scope

Item #63 was split from #62, but its whole scope was already delivered on
`rust-port` while closing #62's fake-Google gap: `f738c918` ports all 36
handlers of `src/tools/google-workspace/*.ts` as
`octipus-tools::google_workspace` over `microsoft365::OAuthTokens`
(provider `google`), with a configurable API root (`GoogleWorkspace::with_root`),
Node's JavaScript coercions and the `readsAreUntrusted` sources; `02a6fbaf`
adds the independent QA tests (token recovery, batch budgets, structured and
Unicode inputs). The parity harness is `tests/google_workspace_parity.rs` with
the vitest peer `tests/google-workspace-peer.test.ts`, the fake
`tests/fake-google.py` and the recorded fixture
`tests/fixtures/google_workspace.json`. See the two "3g-2 google-workspace"
handoffs above for the handler list, JavaScript semantics and harness
details.

The shared Graph/Google HTTP helpers (`fetch_error`, the provider-labelled
`ok_or_api_error`, `json_body`, `utf8_decode`, plus `raw`, `str_arg`,
`js_template`) live once in `microsoft365.rs` as `pub(crate)` and are
imported by `google_workspace.rs`; nothing is copied. They were not moved
into a separate module because that would be a rename without behavioural
effect. This stage therefore changed no code; it re-verified the item's
acceptance criteria at `4f021dac`.

### Verification (logs in ignored `conformance/runs/i63-google/`)

| Command | Cwd | Exit | Result |
|---|---|---:|---|
| `cargo fmt --check` | `rust/` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | |
| `cargo deny check` | `rust/` | 0 | advisories, bans, licenses, sources ok |
| `cargo test -p octipus-tools --test google_workspace_parity --test microsoft365_parity` | `rust/` | 0 | Google 10 passed (incl. `rust_matches_node`, `rust_matches_the_recorded_fixture`), Microsoft365 7 passed |
| `timeout 1700 cargo test --workspace --no-fail-fast -- --test-threads=1` | `rust/` | 124 | stopped by the timeout inside `github_space_parity`; 744 passed, 0 failed, 14 ignored over 54 summaries |
| `cargo test --no-fail-fast -p octipus-tools --test <the 11 binaries not reached>` | `rust/` | 0 | 71 passed, 0 failed, 6 ignored |
| `cargo test --workspace --doc` | `rust/` | 0 | no doc tests |
| `npm test` / `lint` / `typecheck` / `coverage` | `conformance/` | 0 / 0 / 0 / 0 | 205 passed; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88 |

Together the two `cargo test` runs cover every test binary: 815 passed,
0 failed, 20 ignored, the same totals as the mail handoff. A first serial
run hung in `browser_parity` (headless Chrome left `<defunct>`, fixture
server waiting); it was killed, and `browser_parity` passed (3 tests) in the
rerun. This is a host flake unrelated to this item and is recorded here only.

### Deviations

None new. The Google deviations recorded above remain open: Gmail
double-failure race order, `__proto__` header names, Sheets lone-surrogate
escapes, malformed-JSON error text, redirect limit, OAuth host/availability
via the vault (`6ef13bc9`) and untrusted-envelope integration. Proxy table
and native-route registry unchanged (library group). The labelled
`octipus-rust-db-test-*` container list is identical before and after this
stage (inherited `2403948-*` and `cron-3843810-*` left untouched); no arena
container touched. No push and no GitHub action; D1–D5 unchanged.

## Item #63 independent QA — 2026-11-28

Added two tests in `rust/crates/octipus-tools/tests/google_workspace_parity.rs`:

- `api_family_failures_and_recovery_match_node_without_retries` compares
  answers and requests against live Node for 21 failure cases across Gmail,
  Calendar, Drive, Sheets, Docs, Contacts and Tasks (JSON 404, text 500 and
  empty 401 responses). Both sides issue exactly one request per operation;
  a subsequent successful read proves recovery without recreating the group.
- `baseline_exercises_every_registered_handler` requires all 36 handlers
  to have a successful recorded operation, preventing a new handler from
  silently missing the differential baseline. The fixture remains unchanged
  (132 operations, 170 requests).

The existing suite covers happy paths, required-field null/missing inputs,
optional-value coercion, Unicode boundaries, metadata shapes, token isolation,
authentication recovery and ordered batches. Tests use fresh fake servers,
ephemeral ports and private temporary directories. No production code changed.
Shared HTTP helpers remain defined once in `microsoft365.rs` and imported by
`google_workspace.rs`; no duplicate definitions were found.

### Verification

Rust commands ran from `rust/`; npm commands from `conformance/`.

| Command | Exit | Result |
|---|---:|---|
| `cargo test -p octipus-tools --test google_workspace_parity --test microsoft365_parity` | 0 | baseline 10 + 7 passed; two subsequent runs each 12 + 7 passed |
| `cargo test --workspace --no-fail-fast` (baseline) | 0 | 815 passed, 0 failed, 20 ignored |
| `cargo test --workspace --no-fail-fast` (final tree) | 0 | 817 passed, 0 failed, 20 ignored; includes doc tests |
| `cargo fmt --check` | 0 | final check; intermediate checks exited 1 for a new test line wrap, fixed with `cargo fmt -p octipus-tools` (exit 0) |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | final test source checked |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test -p octipus-tools --test google_workspace_parity batch_order_request_budget_and_repeat_calls_match_node -- --nocapture` | 0 | 1 passed; 3 calls / 9 requests in 74.620883 ms, informational with no timing threshold |
| `npm test` | 0 | 205 passed, 0 failed |
| `npm run lint` | 0 | 53 files checked |
| `npm run typecheck` | 0 | |
| `npm run coverage` | 0 | HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native-group gate passes |

Full workspace logs and exit-code files are ignored artifacts under
`conformance/runs/i63-google/qa-cargo-test{,-final}.{log,exit}`. The first
workspace run built its Google test binary before the edits; the second run
explicitly verifies all 12 Google tests with workspace-unified features.
Browser parity passed in both full runs (18.94 s and 19.06 s); the prior
Chrome hang did not recur. npm emitted its existing `Unknown env config
"store-dir"` warning without failing any gate. No instrumented line/branch
coverage was collected; 36/36 handler coverage is an operation inventory,
not a line-coverage claim.

### Scope and deviations

No new product failure or deviation found. Existing Google deviations remain:
Gmail double-failure race order, `__proto__` header names, Sheets lone-surrogate
escapes, malformed-JSON error text, redirect limit, native vault-backed OAuth
(`6ef13bc9`) and untrusted-envelope integration. No live Google account or
full-stack web E2E was exercised in this library QA item.

Proxy table and native-route registry unchanged. After both workspace runs,
only the inherited `octipus-rust-db-test-2403948-*` and
`octipus-rust-db-test-cron-3843810-*` test containers remain; stage-created
containers were removed by their fixtures. No arena container touched. No
push or GitHub action; D1–D5 unchanged.

## Item #64 (3g-2c) handoff: native OAuth token lookup and refresh

### Completed scope

`rust/crates/octipus-api/src/oauth.rs` ports `getValidToken`, `tokenOf`,
`refreshToken` (with `updateOAuthConfig`), `getProviderConfig`,
`orderAccounts`, `pickAccount` and `normalizeAccount` from
`src/security/oauth.ts` as `OAuthManager`, which implements the
`OAuthTokens` trait the `microsoft365` and `google-workspace` tool groups
take. It reads and writes the same vault rows as Node: the user's active
`oauth_token` entries, the system client credentials (read through the
ported `vault.getByName`, so each read is counted and audited like Node's),
and the refreshed access token sealed with the byte-compatible
`VaultKeys`. `routes/vault.rs` now shares `readEntry` between
`get_by_name` and a new `get_by_id` (Node's `vault.get`). The token
endpoints default to Google's and Microsoft's; `with_endpoints` points them
at a fake. Nothing calls the manager in the running server yet: the tool
groups are not wired into a native agent loop before Phase 3.

### Deviations

- Refused refresh (consistency audit §2.2): Node deactivates the entry,
  audits `credential_deleted` and publishes `accountsChanged`; Rust keeps the
  entry and answers no token. The answer to the caller is the same. The
  deviation ends with 4f-2. Recorded in `docs/plans/rust-port-consistency.md`.
- Rust gives the refresh request a 30 s deadline; Node's fetch has none.
- `expiresAt` strings parse as RFC 3339 only (Node writes `toISOString()`);
  `\s` in scopes and addresses is `char::is_whitespace` (differs on U+FEFF);
  expiries past year 9999 are refused like an invalid date. Each is marked
  `ponytail:` in the source.

### Parity

`rust/crates/octipus-api/tests/oauth_parity.rs` runs 36 `getValidToken`
calls through Node (`tests/oauth-peer.ts`, fetch rewritten to the fake) and
Rust on two copies of one seeded database. The cases are: valid, missing and
unparseable expiry; expired and near-expiry tokens refreshed (Google and the
Microsoft tenant path); rotated refresh tokens and granted scopes; refused
refreshes; no refresh token; unconfigured provider; non-JSON, `null`,
numeric, missing and empty access tokens; untrimmed tokens; numeric
`expires_in`/`expiresAt`; default scopes; default, named, unknown,
non-address and empty accounts; legacy unmarked defaults; and inactive,
vault-expired and non-OAuth rows. The test compares the answers, the 13
token requests (path, Content-Type and form body, including an encoded
client secret), and the vault rows (decrypted values, metadata with
run-relative expiries, access counts) plus the audit rows. After
`deviation()` there is zero diff. `fixtures/oauth.json` records Node's side
for the Node-free replay test.

Proxy table and native-route registry unchanged.

### Verification

Rust commands were run from `rust/`, npm commands from `conformance/`.

| Command | Exit | Result |
|---|---:|---|
| `RECORD_OAUTH_FIXTURE=1 cargo test -p octipus-api --test oauth_parity rust_matches_node` | 0 | 1 passed (recorded `fixtures/oauth.json`) |
| `cargo test -p octipus-api --test oauth_parity` | 0 | 2 passed (live Node and recorded fixture) |
| `cargo test -p octipus-api --lib oauth` | 0 | 2 passed (Node's pure selection vectors, coercions) |
| `cargo fmt --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast` | 101 | 820 passed, 1 failed, 20 ignored. The failure is `git_parity::rust_matches_node` op 85: a letters-only short hash (`ebebfcc`) after `WIP on main: ` is outside the normaliser's hash positions. Not touched by this item; plan item "Fix git_parity hash-normaliser flake" added |
| `cargo test -p octipus-tools --test git_parity` (3 reruns) | 0 | 4 passed each |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | consistency-audit test reads the amended audit; coverage unchanged |

The parity tests' Postgres containers are removed by their fixtures. No arena
container touched; no push or GitHub action; D1–D5 unchanged.

## Item #64 (3g-2c) QA: OAuth grant and account edge cases — 2026-11-28

QA started from `27be446a` on `rust-port`, with a clean working tree. Existing
`cargo test -p octipus-api --test oauth_parity` and
`cargo test -p octipus-api --lib oauth` each exited 0 (2 passed each).

Added two unit tests in `rust/crates/octipus-api/src/oauth.rs` for the
320/321 UTF-16-unit account boundary (ASCII and astral characters), invalid
names/types, empty selection, stable ordering of equally dated defaults,
and provider filtering. An observational benchmark makes 1,000 default-account
selections with no timing assertion (41.867 µs in the focused run).

Added two integration tests in `rust/crates/octipus-api/tests/oauth_parity.rs`:

- `refresh_edge_cases_match_node`: 13 lookups / 9 token requests, covering
  invalid `expires_in`, zero and negative lifetimes, empty rotated token and
  scope fallback, false and array access tokens, BOM-prefixed JSON, repeat
  lookups and cross-user account isolation.
- `missing_provider_credentials_and_tenant_match_node`: 4 lookups / 1 request,
  covering a missing system client secret, an identically named user secret
  that must not substitute for it, valid-token reads without provider config,
  and Microsoft's `common` tenant fallback.

Each integration test uses its own disposable Postgres, copied databases per
backend and a loopback fake provider. Token requests, decrypted vault values,
metadata, access counts and audit rows are compared. The original 36-call
Node fixture remains unchanged. No live account is used.

### Finding: malformed boolean access token (low severity, open)

A provider returning `{"access_token":false}` makes Node's declared string
return value contain literal `false` on the refresh call; Rust returns `None`
because `OAuthTokens` returns `Option<String>`. Both leave the previous sealed
token in place, remove the expiry and return the previous string on the next
lookup. First new-test run exited 101 (3 passed, 1 failed), exposing this
response mismatch before Rust comparison. The test now asserts Node's exact
`false` before normalising only that answer to null; all requests and rows
still compare without adjustment. This is an additional **unaccepted**
malformed-provider deviation, not evidence of unconditional zero diff.
Disposition is tracked by pipeline item `2727575d-6a9b-4cf7-8256-6de31c7302be`.
No production behaviour changed to hide it.

The accepted refused-refresh deviation and consistency audit §2.2 are unchanged:
Rust must keep the account and return no token until 4f-2. The original parity
test still checks Node's actual delete and exactly removes that difference.
The existing timeout/date/whitespace deviations remain. Proxy table and native
route registry unchanged; this manager is not wired into the agent runtime yet.

### Focused verification

Rust commands ran from `rust/`, npm commands from `conformance/`.

| Command | Exit | Result |
|---|---:|---|
| `cargo test -p octipus-api --test oauth_parity` (final focused run) | 0 | 4 passed, 0 failed |
| `cargo test -p octipus-api --lib oauth -- --nocapture` | 0 | 4 passed, 0 failed; observational benchmark above |
| `cargo fmt --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `npm test` | 0 | 205 passed, 0 failed |
| `npm run lint` | 0 | 53 files checked |
| `npm run typecheck` | 0 | |
| `npm run coverage` | 0 | HTTP 212/796 (26.6%), WS 4/26 (15.4%) + 6/24 (25.0%), MCP 88/88 (100%); native-group ratchet passes |

Coverage numbers are contract-operation coverage; no instrumented line/branch
coverage was collected. npm emitted its existing `Unknown env config
"store-dir"` warning. Full-stack web E2E and general backend comparison are
outside this library QA item; live OAuth parity is exercised above.

### Final workspace gate and acceptance

`cargo test --workspace --no-fail-fast` exited **0** on the final test tree:
**825 passed, 0 failed, 20 ignored**, including doc tests. The workspace-unified
OAuth integration binary ran all 4 tests successfully. `git_parity` passed
4 tests (2 ignored); the implementation-stage normaliser flake did not recur
in this captured run. Raw log and exit code are ignored artifacts under
`rust/target/oauth-qa-workspace.{log,exit}`. An earlier background invocation
sent output to `/dev/null` and did not expose its exit code; no verdict is
claimed for it. The captured run above is the gate evidence.

- Planned 36-call lookup/refresh parity: met after the original, narrowly
  asserted refused-refresh deviation; the baseline fixture is unchanged.
- Audit constraint: met; kept row and absence of a delete audit are checked,
  and the Auth row of consistency audit §2.2 still names the 4f-2 constraint.
- Four Rust gates: met, all exit 0.
- Unconditional parity for newly probed malformed grants: **not met** for
  literal boolean false. Do not classify that new exception as accepted until
  item `2727575d-6a9b-4cf7-8256-6de31c7302be` has a disposition.

Container inventory after both workspace runs contains only the inherited
`octipus-rust-db-test-2403948-*` and
`octipus-rust-db-test-cron-3843810-*` containers; all stage-created containers
were removed by their fixtures. No arena container touched. No push or
GitHub action; `src/`, `mcp-server/`, `web/` and native-route registry unchanged.

## Item #65 (3g-2d): voice tool group over a telephony host — 2026-11-28

### Completed scope

- `octipus-tools::voice` (`rust/crates/octipus-tools/src/voice.rs`) ports
  `src/tools/voice/index.ts`: `make_call` and `end_call` with Node's
  descriptions and schemas, manifest permissions `initiate_call` (ASK) and
  `end_call` (ALLOW; Node checks the tool name because the handler sets no
  `permissionAction`), and the same answers and thrown errors. The model's
  values are passed on as given (`to`, `message`, `mode` stay JSON values),
  and the JavaScript coercions are reproduced:
  `Math.min((timeout) || 120, 300) * 1000` (strings, booleans, `NaN`,
  negatives), `Math.round` of the duration (halves toward +∞),
  `Array.join(' ')` of the recipient's turns (a `null` turn joins as empty),
  the `voice.publicUrl || http://localhost:${API_PORT || 3005}` webhook base,
  trimmed `instructions` as `expertPrompt`, and an empty `endCall` error
  giving no `warning`.
- The services stay behind the `VoiceHost` trait: `getTelephonyProvider`
  (provider name, `initiateCall`, `endCall`), `getCallManager` (`create`,
  `get`, `updateStatus`, `waitForEnd`), `settings.get('voice.publicUrl')` and
  `process.env.API_PORT`. Item 4d gives it a native implementation.
  `checkAvailability` is not ported; it belongs to the registry item.

### Parity

`rust/crates/octipus-tools/tests/voice_parity.rs` runs 46 ops (the
manifest plus 45 calls) through Node's `VoiceCallTool` handlers
(`tests/voice-peer.test.ts` under `tests/voice.vitest.config.ts`) and
through `Voice`. Both sides use the same fake telephony provider, call
manager and settings, written twice (`Host` in the Rust test and its twin in
the peer). Status changes follow `CallManager.updateStatus` (`answeredAt`,
`endedAt`). The test compares each answer (result or thrown error), the
ordered log of every service call (including the `initiateCall` options and
the `waitForEnd` timeout) and the call records left behind.

Scenarios:
- **Provider and settings:** no provider, provider lookup throws, settings
  read throws.
- **Call outcomes:** answered then hung up, conversation with transcript
  and instructions, no-answer, busy, failed, `initiateCall` error, answered
  then rang out.
- **Timeouts:** the wait ends while the call is answered, ringing or
  active; the call vanishes from the manager.
- **Values:** duration rounding, eight timeout coercions, webhook URL
  fallbacks (`API_PORT` set, empty, numeric public URL), truthy non-string
  `mode` and empty `mode`, blank and non-string `instructions`, numeric
  `to`, odd transcript turns, missing required parameters.
- **end_call:** found, not found, non-string id, provider error as
  `warning`, empty provider error, no provider, provider lookup throws,
  call already ended, missing `call_id`.

Node's side is recorded in `tests/fixtures/voice.json`
(`RECORD_VOICE_FIXTURE=1`), so the check still runs after Phase 6.

### Deviations

- `end_call` with a non-string `call_id`: Node calls `callManager.get(5)`,
  which can never match because the manager's map has string keys. Rust
  skips that lookup. The answer (`Call 5 not found`) is the same, and the
  lookup has no side effect. The peer's fake logs only string-id lookups so
  that the logs compare equal.
- A `conversationHistory` that is truthy but not an array (only the call
  flow writes it) counts as no history in Rust. Node throws
  `history.filter is not a function` inside its `try`, which gives
  `Call failed: …`. Marked `ponytail:` in the code; revisit when the call
  flow goes native in 4d.
- The duration of a call that has not ended uses each side's own clock
  (`Date.now()` / `Instant`). Both are 0 s in the fake because the wait
  returns at once.

### Verification

Rust commands were run from `rust/` and npm commands from `conformance/`.
Logs are in the ignored `rust/target/voice-*`.

| Command | Exit | Result |
|---|---:|---|
| `RECORD_VOICE_FIXTURE=1 cargo test -p octipus-tools --test voice_parity` | 0 | 2 passed (recorded `fixtures/voice.json`) |
| `cargo test -p octipus-tools --test voice_parity` (twice) | 0 / 0 | 2 passed each (live Node and recorded fixture), zero diff |
| `cargo fmt --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` | 0 | 828 passed, 0 failed, 20 ignored |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | coverage unchanged (no route or contract change) |

The first workspace run used parallel test threads. It stalled in
`browser_parity::rust_matches_the_recorded_fixture` (still running more
than 60 s after start) and was stopped at the 30-minute background limit
without an exit code. No voice test had run by then. The serial rerun
above is the gate evidence. The browser hang under parallel threads
predates this item, which does not touch the browser group.

The item created no containers (the inventory before and after is the same).
No arena container was touched, nothing was pushed and no GitHub action was
taken. `src/`, `mcp-server/`, `web/` and the native-route registry are
unchanged.

## Item #65 independent QA — 2026-11-28

Added three tests in `rust/crates/octipus-tools/tests/voice_parity.rs`:

- `boundary_inputs_match_node`: 21 additional operations covering the exact
  300-second timeout cap and adjacent values, null/false/empty/array/object
  coercions, hexadecimal and infinite timeout strings, empty histories,
  Unicode recipient responses, role filtering, and missing/null required
  parameters. Answers, ordered host calls and remaining sessions match live
  Node. Required-parameter errors occur before any host access.
- `repeated_end_call_preserves_other_sessions`: one group/host receives two
  end requests while the provider returns a warning; the target ends and the
  other session remains unchanged.
- `make_call_benchmark`: 1,000 isolated calls over the fake host, asserting
  answered status and fixed duration without a wall-clock threshold.
  The focused run measured 79.944367 ms; this is not a real telephony latency
  or a Node-versus-Rust performance comparison.

The original 46-operation live comparison and recorded fixture are unchanged.
Together with the new boundary comparison, 67 operations match Node with zero
differences. No production code changed.

Commands below ran from `rust/`, except npm commands from `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test voice_parity` (baseline) | 0 | 2 passed, 0 failed |
| `cargo test -p octipus-tools --test voice_parity -- --nocapture` | 0 | 5 passed, 0 failed; includes both live Node comparisons and fixture |
| `cargo fmt --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `npm test` | 0 | 205 passed, 0 failed |
| `npm run lint` | 0 | 53 files checked, no fixes |
| `npm run typecheck` | 0 | No type errors |
| `npm run coverage` | 0 | Contract ratchet passed; native groups checked |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` (foreground, logged) | runner 137 | Killed at 1,800,000 ms; process exitCode null, SIGKILL, `timed_out_after_1800000ms`; incomplete gate |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` (durable background rerun) | 0 | Aggregate 831 passed, 0 failed, 20 ignored; voice 5 passed; all doc-tests passed |

An earlier background workspace invocation returned PID 2296652 without
captured stdout or exit status; it is not gate evidence. The foreground
codemode wrapper also reported `Error: Execution timed out after 300000 ms`.
Durable background execution captured the actual cargo exit code separately
from the wrapper: `target/voice-qa-complete.exit` contains `0`. The complete
stdout/stderr is in `target/voice-qa-complete.log`. The command submitted to
`shell__run_background` from `rust/` was:

```sh
cargo test --workspace --no-fail-fast -- --test-threads=1 > target/voice-qa-complete.log 2>&1
voice_qa_exit=$?
printf '%s\n' "$voice_qa_exit" > target/voice-qa-complete.exit
```

Use fresh output paths for a future run; the exit file did not exist when
this run started. Read the captured cargo status, not the background launch
status or the final `printf` status. Follow-up item #155
(`f14da9dc-e87b-44c2-b42d-b02a8c5bae5a`)
tracks reusable execution and cancellation cleanup; no runner infrastructure
change is included in this voice item.

The killed foreground run left container `0711d8e41ebf`
(`octipus-rust-db-test-2542081-1`); QA verified its test process had exited and
removed it with `docker rm -f -v 0711d8e41ebf` (exit 0). Twelve containers
created hours before this stage were left untouched. Final labelled-container
inventory contains only those same twelve names and IDs (process-id prefixes
3843810 and 2403948); no container created by this stage remains. Both
workspace cargo processes are absent. No arena container was touched.

Contract scenario coverage remains HTTP 212/796, WebSocket client 4/26,
WebSocket server 6/24, MCP 88/88. Rust line/branch coverage was not measured.
All npm commands emitted the existing warning
`npm warn Unknown env config "store-dir"`; each exited zero.

Proxy ownership and the native-route registry are unchanged. Telephony
providers, CallManager and settings wiring remain behind `VoiceHost` until
4d; `checkAvailability` remains a registry item. The implementation handoff's
non-string-id lookup and truthy non-array history deviations remain unchanged
for 4d. No parallel browser rerun was attempted: its prior hang/process
isolation concern remains outside this item (existing follow-up #150,
`cd121396-b93a-4151-b8f0-64dcce40a67f`). D1–D5 are unchanged. No push or GitHub
action was taken; Node reference directories remain untouched.

## Item #66 (3h): codemode via rquickjs (D2) — 2026-11-28

### Completed scope

- `rust/crates/octipus-tools/src/codemode/` ports `src/tools/codemode.ts`
  (handler, `scriptableTools`, `compactCodemodeTools`, `scriptTimeoutMs`,
  name aliasing with the SHA-256 collision suffix, `showToolImage`,
  `searchTools` with keyword fallback, `describeTool`, store, output budget,
  untrusted wrapping, late-call and fatal-throw handling) and the parts of
  `@earendil-works/pi-codemode` 1.5.2 it used: `source.ts` (options line),
  `identifier.ts`, `declarations.ts` (`schemaToType`/`renderDeclarations`),
  and the host/VM protocol of `runtime/execution.ts` + `runtime/vm.ts`.
- The script runs in QuickJS-ng 0.18 through `rquickjs` 0.15 on its own
  thread (8 MiB thread stack, 512 KiB QuickJS stack limit, 256 MiB heap),
  interrupted by a flag the host sets on deadline/abort. The in-VM prelude is
  vendored verbatim (`codemode/prelude.js`, MIT, limits substituted), so the
  script-visible globals are byte-identical to Node's.
- `octipus-agent` gains `wrap_untrusted` / `neutralize_delimiters` /
  `sanitize_source` (`src/security/untrusted-envelope.ts`, NFKC folding via
  `unicode-normalization`).
- `CodemodeHost` is the worker seam (tools, routed tools, nested call through
  the full pipeline, optional embedding ranking, abort token). Wiring into the
  agent worker belongs to the WS gateway/worker items; nothing is native yet.

### Parity

`tests/codemode_boundaries.rs` replays all 43 cases of
`src/tools/codemode.boundaries.test.ts` and compares status, nested-call
count, output length and message text with Node's report
(`tests/fixtures/codemode-boundaries.json`, recorded with
`CODEMODE_PROBE_REPORT`, run time normalised): zero diff. The file's 11 other
tests are ported, plus fatal-throw propagation and untrusted/media selection.

### Deviations

- QuickJS-ng makes every `InternalError` (out of memory) uncatchable; Node's
  build let a script `catch` it. An uncaught one reports identically
  (`Script failed (script, …): InternalError: out of memory`); only a script
  that catches OOM behaves differently. Stack overflow stays a catchable
  `RangeError`.
- Stack frame lines may differ between engines; the parity test compares the
  message line, frames matched in all recorded cases.
- `@options` JSON syntax errors carry serde_json's detail text instead of
  V8's `JSON.parse` message.
- Tool-call arguments nest at most 128 levels (serde_json default); Node had
  no limit.
- Lone surrogates in `text()` output become U+FFFD.
- pi-codemode's deterministic `start()` mode is not ported (Octipus never used it).

### Verification

| Command (from `rust/` unless noted) | Exit | Result |
|---|---:|---|
| `cargo fmt --check` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | clean |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` | 0 | 849 passed, 0 failed, 20 ignored; codemode_boundaries 13 passed |
| `conformance/`: `npm test`, `npm run lint`, `npm run typecheck`, `npm run coverage` | 0 each | 14 + 205 tests pass; coverage unchanged (MCP 88/88) |

No Node or npm is involved at build or run time (Node was used once to record
the reference report and vendor the prelude). Proxy table and native-route
registry unchanged. Test DB container of this run removed by the suite; no
arena container touched. No push or GitHub action.

## Item #66 independent QA — blocked workspace gate — 2026-11-28

Added six codemode tests for routed argument wrapping and embedding ranking,
invalid routed inputs, failed-script store rollback with completed tool effects,
VM global/prototype isolation, cancellation, and twenty-start informational
timing. The targeted suite passes 19/19, including the existing comparison of
43 recorded Node boundary cases. Both direct execution with `PATH=/nonexistent`
and an offline library recompile with PATH restricted to the Rust toolchain
exit 0; the latter reused compiled dependencies. The vendored prelude and Node
reference directories are unchanged. Evidence: `rust/QA-codemode.md`.

Fmt, all-target/all-feature pedantic clippy and cargo-deny exit 0. Conformance
test/lint/typecheck/coverage exit 0 (205 harness tests plus 14 nested security
tests; HTTP 212/796, client WS 4/26, server WS 6/24, MCP 88/88). No line/branch
coverage or new live Node recording is claimed. Proxy table and native-route
registry are unchanged; worker/WS wiring remains a separate item. Existing
codemode deviations are unchanged.

The unfiltered baseline workspace run, started before the added tests, exits
101: completed targets report 846 passes and 20 ignores; the only failed
target is `browser_parity`. Its `rust_matches_node` stopped progressing with
a defunct Chrome child during a serial run. QA terminated that test and its
Python fixture with SIGTERM so `--no-fail-fast` could finish the other targets;
this is not an inferred assertion failure or a browser root-cause diagnosis.
Prerequisite `32c89c8c-e01b-45e6-bf78-65ce75b7b26a` now precedes this item and
must restore bounded browser completion and the unfiltered gate.

**No commit: the required green-gates condition is unmet.** Preserve the
uncommitted codemode tests/report/handoff; after the prerequisite, rerun all
four Rust gates against the new tests and commit locally on `rust-port`.
Remaining labelled test containers all predate this stage; none from this
stage remains. Existing cleanup item `3437be9a-96f8-498b-a13b-baf0d78c80bb`
has the older-container evidence. No arena container, main checkout, push or
GitHub action was touched.

## Bound serial browser parity hangs after Chromium exits — 2026-11-28

Root cause: once Chromium's DevTools socket closes, chromiumoxide 0.9.1's
`Handler` returns `Pending` forever and does not end. Its request-timeout
sweep re-arms only when something wakes the handler. A dead Chromium wakes
nothing, so every in-flight CDP command waited forever. This matches the
#66 QA trace: the test blocked in a futex and the Chrome child was defunct
and unreaped. The cause of Chromium's exit in that run is still unknown.
Three isolated serial runs before the fix passed in about 20 s each.

Fix (`rust/crates/octipus-tools/src/browser.rs`): the handler task re-polls
the handler every 200 ms. It also checks the Chromium child with
`waitid(WEXITED|WNOHANG|WNOWAIT)`, which does not reap the child. When
Chromium has exited, the task records the exit status and drops the
handler. That fails every pending command at once and lets the next call
relaunch. A call cut short this way returns
`Target page, context or browser has been closed: the headless browser
exited (<status>)`. The existing `Drop`/`kill` code still reaps the child,
and shutdown stays bounded by the 5 s grace periods. If Chromium is alive
but unresponsive, the 30 s CDP request timeout now applies.

Regression `browser_parity::early_browser_exit_fails_bounded_and_reaps_the_child`
opens a fixture page and SIGKILLs the browser process (the Chromium without
`--type=`). It then requires `get_text` to fail with the explicit error
within 20 s, a relaunch through `open` to work, shutdown to finish within
20 s, `/proc/<pid>` to be gone (reaped), and no `octipus-chromium-`
process to remain. Before the fix it failed with `get_text hung after the
browser exited`; after the fix it passes in 1.31 s.

Gates in `rust/`: `cargo fmt --check` 0; `cargo clippy --all-targets
--all-features -- -D warnings` 0; `cargo deny check` 0. `cargo test
--workspace --no-fail-fast -- --test-threads=1` exited 0 in 2113 s with
856 passed, 0 failed and 20 ignored. That run included the uncommitted
codemode QA tests (19 passed). `browser_parity` passed 4/4 in 20.06 s. No
container was created by this stage; the 12 remaining labelled test
containers are from 2026-11-27 22:35 and 2026-11-28 07:29. Proxy table,
native-route registry and Node reference directories are unchanged. No
push or GitHub action.

## Independent QA: browser-exit prerequisite and pending codemode tests — 2026-11-28

Verified `785de3d2` on local `rust-port`. Hardened the forced-browser-exit
regression so SIGKILL selects only a direct Chromium child of the test binary
and the error must identify `headless browser exited (signal 9)`. Bounded
completion, relaunch, shutdown and child reaping all pass. The six pending
codemode tests cover routed argument wrapping/ranking, invalid inputs,
rollback with completed tool effects, VM isolation, cancellation and startup
timing; targeted codemode passes 19/19, including its Node boundary fixture.

Commands in `rust/`, all exit 0: `cargo test -p octipus-tools --test
browser_parity -- --test-threads=1 --nocapture` (4 passed); `cargo test -p
octipus-tools --test codemode_boundaries -- --test-threads=1 --nocapture`
(19 passed; 20 isolated VM starts in 256.55426 ms, observational); `cargo fmt
--check`; `cargo clippy --all-targets --all-features -- -D warnings`; `cargo
test --workspace --no-fail-fast -- --test-threads=1` (856 passed, 0 failed,
20 ignored, 2112.884812 s); `cargo deny check` (advisories, bans, licenses,
sources ok). Browser parity also passes inside the full serial run, 4/4 in
19.59 s. The first background baseline launcher exposed no exit code or stdout
and is excluded from verified results; the captured rerun above supplies the
gate evidence. Logs: `rust/target/qa-66/`; durable report: `rust/QA-codemode.md`.

Conformance cwd `conformance/`: `npm test`, `npm run lint`, `npm run typecheck`,
`npm run coverage` each exit 0. Evidence: 205 harness tests plus 14 nested
security tests, 53 linted files, clean typecheck and coverage ratchet. Coverage
unchanged: HTTP 212/796, client WS 4/26, server WS 6/24, MCP 88/88. No Rust
line/branch coverage or full-stack web E2E claimed; no fixture re-recorded.
The npm unknown `store-dir` configuration warning persists.

This supersedes the earlier blocked QA gate. All stage-owned suite containers
were removed; the 12 older labelled containers remain untouched under existing
cleanup item `3437be9a-96f8-498b-a13b-baf0d78c80bb`. The original Chromium-exit
trigger remains unknown, and cross-process leftover assertions remain separate
under pipeline item #150. Proxy table, native-route registry, Node reference
directories and D1–D5 are unchanged. No arena container, main checkout, push or
GitHub action was touched. The pending QA tests/report/handoff are included in
this local QA change.

## Review fix: out-of-process watchdog for browser parity — 2026-11-28

Code review of `785de3d2`/`28f097d9` found that the regression's in-process
`tokio::time::timeout` around `spawn_blocking` bounds only the wait: on expiry
the panic unwinds into the runtime's drop, which waits for the still-blocked
task forever, so a real hang would still stall the serial gate, and nothing
cleaned up the processes the test had started. `rust_matches_node` and
`rust_matches_the_recorded_fixture` had no bound at all.

Every Chromium-launching test in `rust/crates/octipus-tools/tests/browser_parity.rs`
now runs under `watchdog`: the parent re-executes the test binary for that one
test (`--exact`, own process group, output captured to a temporary file) and
kills it at a deadline (10 min Node parity, 5 min recorded fixture, 2 min
early exit). Afterwards, whether the run passed, failed or overran, it kills
only processes the run owns: members of the run's process group, every
descendant observed during 100 ms polling (identified by pid plus start time,
so a reused pid cannot match), and processes whose environment carries the
run's random `OCTIPUS_TEST_WATCHDOG` token. Descendant tracking matters
because Playwright starts its browser in a new session and Chromium marks
itself non-dumpable, so its environ cannot be read; a run-scoped `TMPDIR`
was tried and rejected because Chromium aborts when its SingletonSocket path
exceeds the 108-byte Unix socket limit. The Node peer forwards the token
explicitly because it runs with a cleared environment.

`watchdog_fails_a_stalled_run_at_its_deadline_and_kills_what_it_started`
reproduces the reviewed hang shape (a timed-out `spawn_blocking` that the
runtime drop then waits on) in `stalled_probe`, with a fixture and a detached
`sleep 600` in a separate process group; it asserts the run is killed at its
5 s deadline, finishes within 15 s, that the detached helper was killed and
that no owned process remains. `stalled_probe` is a no-op outside that test.
Gates in `rust/`: `cargo fmt --check`, `cargo clippy --all-targets
--all-features -- -D warnings` and `cargo deny check` exit 0; `cargo test -p
octipus-tools --test browser_parity -- --test-threads=1` passed 6/6 several
times. The unfiltered serial workspace run (`rust/target/fix-66/workspace.log`)
exited 101: 857 passed, 2 failed (`rust_matches_node`, the parent and its
watchdog child), 20 ignored. The failure is not a hang. Rust's Chromium died
with SIGTRAP and the call reported `the headless browser exited (signal 5)`
at op #67 (a page whose image comes from the refused `private.test`). The crash
predates this change: at `28f097d9` without the watchdog the two parity tests
failed 2 of 16 serial iterations the same way, so the earlier green full runs
were luck. This is very likely the unknown original trigger. Every crash so far
sits on an egress-refused request (op #67, or op #97, a redirect to the refused
`denied.test`). Removing `NetworkServiceInProcess` from chromiumoxide's default
flags did not stop it (3 of 24). Root cause is tracked as pipeline item
2e91a485 (ordinal 157). This change is left uncommitted because the workspace
gate is not green.

### QA fix: late descendants and the Chromium SIGTRAP — 2026-11-28

QA found that `owned` seeded each poll's descendant walk with the root alone
and only added processes newly seen in that poll, so a child forked later by
an already-seen parent was never found: a detached process with a cleared
environment (as Chromium's helpers are) escaped cleanup. Every live process
already in `seen` now seeds the walk, and the watchdog child (and
`stalled_probe`) set `PR_SET_CHILD_SUBREAPER`, so a process orphaned between
two polls reparents to the run's root instead of init and is still found by
ppid. `stalled_probe` now also starts `sh -c 'sleep 1; env -i setsid sleep
601; :'`; the watchdog test asserts the `sleep 601` itself was killed. With
the old `owned` that assertion fails and the process outlives the run; with
the fix it passes and nothing is left.

The intermittent SIGTRAP was Chromium's browser process trapping on its main
thread (systemd-coredump stacks; stripped binary, no log line). Node launches
with Playwright's `chromiumSwitches`, which include `--disable-field-trial-config`
and `--disable-stack-profiler` (Playwright: Chrome for Testing's stack sampling
profiler crashes the browser when it unwinds the main thread); chromiumoxide's
defaults have neither. `browser.rs` now adds both (`CHROME_FOR_TESTING_ARGS`).
Serial `rust_matches_node` loops on chromium-1254: before, 2 SIGTRAPs in 15
runs; after, 0 in 30, with no new chrome core dump. Which of the two switches
is the trigger was not isolated. Evidence: `rust/target/sigtrap/`.
Item 2e91a485 is covered by this change.

### Independent QA: browser watchdog ownership and final serial gate — 2026-11-28

Verified implementation `1fd9d7ba` on `rust-port`. The original unfiltered
serial workspace baseline exited 0 with 858 passed, 0 failed and 20 ignored.
Added a deterministic pipe-handshake regression for late forks from a seen
detached parent and stale PID/start-time rejection, plus success/panic cleanup
checks that preserve an unrelated process (and a no-op completion probe).
The ownership regression itself has a 20-second outer watchdog. Removing the
`.chain(...)` reseeding made it exit 101 with `late child missed`; restoring
the implementation made it pass. Test-owned process-group guards also clean
the deliberately missed child during this mutation.

The final `cargo test --workspace --no-fail-fast -- --test-threads=1` exited 0:
861 passed, 0 failed, 20 ignored. Its browser target passed all 9 tests in
25.39 seconds, including live Node and recorded-fixture parity, explicit
signal-9 exit diagnosis, relaunch, reaping, bounded stalled-runtime teardown,
late-descendant cleanup, success/panic exit status and foreign-process safety.
`cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`
and `cargo deny check` exited 0. An initial clippy error in the new test helper
placement was corrected before these passing gates. Full command evidence,
mutation results, timing observations and limits: `rust/QA-browser-watchdog.md`;
raw logs and exit files: `rust/target/qa66-independent/`.

Conformance harness `npm run test` (205 passed), `npm run lint`,
`npm run typecheck` and `npm run coverage` all exited 0. Contract inventory is
unchanged: HTTP 212/796, WS 4/26 + 6/24, MCP 88/88. This stage did not run
instrumented Rust coverage, a full application conformance comparison or
full-stack web E2E. Proxy table and native-route registry are unchanged; no
route group moved native. Node reference directories, web/TUIs and D1–D5 are
unchanged. No production fix was needed in this QA stage.

All stage-owned test containers were removed by their fixtures; the same
13 pre-existing Rust test containers remain untouched. No arena container,
main Octipus checkout or plugin-store checkout was changed. No push or GitHub
action occurred. The Chromium switches remain a combined mitigation: this
stage did not isolate either switch or repeat the previous 30-iteration stress
loop. No item-66 failure remains in the executed gates. The coordinator can
close item 2e91a485 as covered by `1fd9d7ba` and this independent verification.

### Review fix: immediate relaunch after a Chromium exit — 2026-11-28

The review of `a6df43f5` saw `early_browser_exit_fails_bounded_and_reaps_the_child`
fail once in the unfiltered serial workspace run: the `open` issued right after
the failed `get_text` returned the same "headless browser exited (signal 9)"
error instead of relaunching. Cause: the failing call learns about the exit
from `Running::exited`, which polls `waitid` directly, while `ensure_browser`
judged liveness only by the handler task, which notices the exit on its next
200 ms tick. A retry inside that window reused the dead browser.

`ensure_browser` now asks `Running::alive`, which is false once the handler
finished or `exited` reports an exit, and aborts the stale handler task when it
discards the dead browser. The unit test
`browser::tests::an_exited_browser_is_dead_before_the_handler_notices` pins the
window deterministically with a handler task that never finishes: it SIGKILLs
Chromium, waits until the exit is visible, and requires `alive()` to be false,
then reaps the child. Reverting `alive` to the handler-only check makes it fail
with "exited Chromium reported alive".

Gates in `rust/`: `cargo fmt --check` 0, `cargo clippy --all-targets
--all-features -- -D warnings` 0, `cargo deny check` 0, and
`cargo test --workspace --no-fail-fast -- --test-threads=1` 0 with 862 passed,
0 failed, 20 ignored (log `rust/target/fix3-66/workspace.log`); all nine
browser_parity tests passed. One passing serial run does not prove the
intermittent failure gone; the deterministic unit test covers the race itself.
Proxy table, native-route registry, Node reference directories and D1–D5 are
unchanged. No containers created; no push or GitHub action.

## Item #67 (3i): CLI agent workers — launch, stream parser, process runner — 2026-11-29

### Completed scope

`rust/crates/octipus-tools/src/cli_agent/` (unix only) ports the process side
of Octipus's CLI sub-agents for Claude Code (and the Claude-binary vendors),
Codex CLI and Antigravity:

- `args.rs`: `CLIArgumentBuilder` for the three adapters, with the files a
  launch writes. These are the per-agent MCP config that registers the Octipus
  bridge server (0600), the empty config of a run without a bridge, the locked
  `claude-space.json` of space and personal runs, and Antigravity's isolated
  runtime (`prepareAgyRuntime`: state dir, linked app dir, 0700 temp home,
  managed agent file, settings). It also ports `validateScopedExtraArgs`,
  `assertCliSpaceMode`/`assertCliPersonalMode`, the permission-mode mappings,
  `splitClaudeDisallowedTools`, `stableFirst` and `agyIsolationError`. The
  bridge server's launch is a parameter (`McpLaunch`). Node started
  `node mcp-server/dist/index.js`. The Rust install starts `octipus-mcp`, which
  serves the agent bridge when `OCTIPUS_AGENT_URL`/`_KEY` are set (item 2d).
- `parser.rs`: `CLIOutputParser` for the Claude/Grok stream-json, Codex
  `exec --json` and Antigravity streams. It covers tool use and result
  pairing, file changes with line diffs, commentary, per-message and final
  token reconciliation, background-task tracking and side-effect counters.
  Every emission and callback becomes an ordered `CliSignal`.
- `command.rs`: the shell-command helpers and `redactedCommand`
  (src/utils/command-log.ts), using JavaScript regex semantics via `regress`.
- `run.rs`: the process side of `CLIAgentWorker.executeCLI`. It spawns the
  CLI in its own process group, writes the prompt and keeps stdin open for
  stream-json input. It parses JSONL, including the trailing line without a
  newline and the non-JSON warning with Node's `null` quirk. It answers
  `control_request` through a `PermissionFn` and verifies Antigravity's
  isolation. It stops with SIGTERM, then SIGKILL after 5 s. It keeps an 8 KiB
  stderr tail, handles the timeout, writes the lost-background note, and
  classifies the run as `Completed`, `Failed` or `Stopped`.

### Parity

`tests/cli_agent_parity.rs` runs 22 scenarios against a fake vendor CLI
(`tests/fake-cli.sh`, installed as `claude`, `codex` and `agy`). The Node side
is `tests/cli-agent-peer.ts`, which uses Node's own `CLIArgumentBuilder` and
`CLIOutputParser` with a transcription of executeCLI's process handlers. Each
scenario compares:

- the built argv, stdin, env, cwd and cleanup paths;
- every file the launch wrote, with mode and content;
- the fake's view: argv, cwd, chosen env, and stdin including permission answers;
- every signal, in order;
- the counters, exit code and signal, stderr and the outcome.

The scenarios cover success, resume, the space, personal and plan modes,
permission relay and its failure, non-JSON output, exit codes, Codex
resume/MCP scoping and refusals, timeout, Antigravity success, the four
isolation breaches, the missing terminal result, and build refusals. The
result is zero diff in 10 of 10 consecutive runs of the target. The fixture
`tests/fixtures/cli-agent.json` is recorded with `RECORD_CLI_AGENT_FIXTURE=1`.

### Deviations

- The peer's process loop transcribes executeCLI's spawn, stdout and close
  handlers. The parity is therefore Node builder + parser + transcription vs
  Rust, not the full `CLIAgentWorker`. The worker layer is item 3i-3.
- Rust `build()` refuses `connection.shellGuard`, Grok Build, Mistral Vibe
  and Muse Code. Node runs them. These belong to item 3i-4.
- The run timeout is wall-clock time. Node's `elapsed()` excludes approval waits.
- Node caches the empty MCP config path for the life of the process. Rust
  rewrites the same file on every launch. This is identical when `TMPDIR` is fixed.
- A non-string `message.id` or non-array `content` in a Claude event, and a
  Codex event with an `item` but no `type` (Node throws, so it counts as
  non-JSON), are handled leniently. Lone surrogates from UTF-16 slicing become
  U+FFFD.

### Bugs found and fixed while porting (Rust only)

- A `continue` inside the `select!` arm skipped the stop/kill block, so an
  isolation breach left the CLI running. Stop and kill now run at the top of
  the loop.
- A `read_until` cancelled by another `select!` branch keeps its partial bytes.
  EOF then returned 0 and dropped the trailing line, which was intermittent.
  The buffered partial line is now kept.
- `tempfile` created the Antigravity home with 0755. It now uses 0700, as
  Node's `mkdtemp` does, because the home holds the bridge capability.

### Follow-ups added to the plan

- 3i-2: the CLI tool bridge HTTP server (`cli-tool-bridge.ts`).
- 3i-3: worker wiring (session store and resume retries, steering,
  permission relay, budgets, accounting, credential masking, Codex MCP
  discovery).
- 3i-4: the remaining adapters and the shell guard.

Proxy table and native-route registry are unchanged. Node reference
directories and D1–D5 are unchanged. The stage created no containers.

## Item #68 (3i) independent QA handoff — 2026-11-29

Reviewed implementation `866aff47` and added 12 independent lifecycle and native
MCP launch-configuration checks in
`rust/crates/octipus-tools/tests/cli_agent_lifecycle.rs`. They cover successful
empty output and cleanup, startup failure, missing permission handling, JSON at
EOF, stderr bounds, timeout after pipe EOF, descendant cleanup, SIGKILL
escalation, a parser benchmark, and native `octipus-mcp` configurations for all
three adapters, including executable paths with spaces and Claude's `0600` file
mode. Exact commands, failed reproductions and limits are in
`rust/QA-CLI-AGENT.md`.

Two high-severity lifecycle bugs were reproduced and fixed in Rust: closing both
output streams bypassed the configured timeout by entering an unbounded
`child.wait()`, and PID-only termination left descendants holding pipes alive.
The event loop now polls process exit alongside I/O and its timers, and signals
the private process group. This latter change is an explicit hardening deviation
from Node's POSIX parent-PID-only termination. The existing 22-scenario fixture
does not exercise descendants; its contents are unchanged.

Verification:

- Baseline CLI parity target: exit 0, 4 passed. After the fixes, ten consecutive
  target invocations exit 0, with zero diff across all 22 scenarios each time.
- Final targeted lifecycle/config suite: exit 0, 12 passed. Parser benchmark:
  10,000 messages in 21.843135 ms, observational with no timing threshold.
- From `rust/`: `cargo fmt --all --check`,
  `cargo clippy --all-targets --all-features -- -D warnings`, `cargo deny check`,
  and `cargo test --workspace --no-fail-fast` all exit 0. Captured full workspace
  run: 889 passed, 0 failed, 20 ignored in 659.00 s. The first detached full run
  discarded output and returned no exit code, so it is excluded from the verdict.
- From `conformance/`: `npm test` exits 0 (205 passed, 0 failed),
  `npm run lint`, `npm run typecheck` and `npm run coverage` exit 0. Contract
  coverage is unchanged: HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; the native-group
  coverage gate passes. No instrumented Rust coverage percentage was collected.

Proxy table and native-route registry are unchanged. No Node reference code,
conformance baseline, normalization or CLI parity fixture changed. No stage-owned
container remains; the 19 pre-existing Rust-test container IDs are unchanged.
`octipus-arena-*` was not modified. No branch was pushed and no GitHub action was
taken. D1–D5 are unchanged.

The title's full worker/bridge scope is not yet delivered: 3i-2 still owns the
CLI tool bridge HTTP server, 3i-3 owns full worker wiring, and 3i-4 owns remaining
adapters and the shell guard. Launch/config parity plus the existing MCP client
does not prove a full vendor-to-HTTP-bridge tool call. Full-stack web E2E and full
backend differential comparisons were not rerun for this subprocess-only item.

## Item #68 (3i) review fixes — 2026-11-29

The read-only review of 866aff47 and 9c10d836 reproduced three lifecycle
defects in `rust/crates/octipus-tools/src/cli_agent/run.rs`. All three are fixed,
each with an independent regression test in
`rust/crates/octipus-tools/tests/cli_agent_lifecycle.rs` that fails on 9c10d836
and passes after the fix.

- Stdin backpressure bypassed the timeout. The initial prompt write and the
  permission-response write were awaited on the event loop, so a CLI that never
  read stdin (prompt or answer larger than the pipe buffer) blocked the loop
  forever. Stdin is now owned by a writer task fed through an unbounded channel;
  end of input drops the sender (queued writes flush, then stdin closes) and
  `stop()` aborts the task, closing stdin at once as Node's `stop()` does.
  Tests: `timeout_applies_while_initial_prompt_write_is_blocked`,
  `timeout_applies_while_permission_response_write_is_blocked`.
- SIGTERM-resistant descendants survived a stop. When the leader exited on
  SIGTERM and every pipe had closed (the descendant redirected its streams), the
  loop ended before the pending SIGKILL fired. After the loop, a still-pending
  escalation now polls the process group and sends SIGKILL to it at the end of
  the grace period if any member remains. Runs whose group is already empty
  return immediately. Test:
  `stop_kills_sigterm_resistant_descendant_after_leader_and_pipes_close`.
- Spawn errors (and every other early error return) skipped `cleanup_paths`.
  Removal is now a drop guard taken before the spawn. Test:
  `spawn_error_still_removes_runtime_paths`.

The pipe-EOF timeout fix and private process-group signalling from 9c10d836 are
kept. The group-wide SIGKILL escalation extends the recorded hardening deviation
from Node's parent-PID-only termination. The 22-scenario parity fixture is
unchanged. Follow-ups 3i-2, 3i-3 and 3i-4 remain open.

## Item #69 (3c-2) handoff: swarm spawn policy — 2026-11-29

### Completed scope

Library only, in `rust/crates/octipus-agent/src/swarm/` (no route uses it yet;
the gateway item wires it):

- `call_graph.rs` — `taskFingerprint` (JS `\s`/`trim` whitespace set, Unicode
  lower-casing, UTF-16 artifact sort), `buildTopicPath`, `SwarmCallGraph`
  (`check_spawn` with the fingerprint, parent-topic and ancestor-topic
  refusals and Node's three notices, atomic reservation, `register`,
  `release_fingerprint`, `unregister_fingerprint`, ancestors, escalation
  allowance, counts) and the per-root-session registry `CallGraphs`
  (`getCallGraph` / `peekCallGraph` / `releaseCallGraph`).
- `policy.rs` — runtime role rules and limits (`spawnRefusal`, `UnknownRoleError`
  text, `clampToRoleLimits`) over a caller-supplied `RoleRegistry`; the global
  cap as `RunningAgents` (atomic `try_enter(max)` permit, released on drop) with
  `checkConcurrency`'s refusal; the per-user window adapter
  `check_user_fan_out` over a `FanOutLimiter` trait (empty user never limited,
  limiter failure fails open, Node's `user_rate_limit` note); the `SpawnCache`
  seam (`lookupCacheHit`); the child's tool scope: `resolveChildTools`,
  `stripMutatingTools` (`FILE_CHANGE_TOOLS` moved here, re-exported from
  `octipus-tools::format`), `withoutPersonalOnlyTools`, `personalOnlyReason`,
  `isReadCall`, `commenterMayRun`, `writesWithheld`, composed by `child_tools`
  in Node's order (parent ∩ role, plan mode, space filters).
- `spawn_child_with` runs every gate in Node's order: depth, same role, role
  rules, input guards on `taskBrief`, `parentSummary` and each `ancestry[i]`,
  call graph (duplicate → `cancelled` with the existing node id and notice),
  fan-out, cache (`cache_hit`, no node), per-user window (opt-in), global
  concurrency, budget cascade with the role's limits clamping the child's
  tokens and wall clock. Fingerprint reservation, registration and freeing on
  failure/cancel/drop are drop guards. `spawn_child` keeps its signature and
  runs with an empty `SpawnPolicy`.

### Verification

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-agent --test swarm_policy_parity` | 0 | 3 passed: 69 ops equal Node (`tests/swarm-policy-peer.ts`, real `src/` modules) and the recorded fixture `tests/fixtures/swarm-policy.json` |
| `cargo test -p octipus-agent --test swarm_policy` | 0 | 8 passed |
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --no-fail-fast` (rust/) | 0 | 904 passed, 0 failed, 20 ignored |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 pass; no conformance file changed |

A first plain `cargo test` run stopped at one failure in
`octipus-api/tests/front.rs::dead_upstream_is_a_502_with_json_error_and_a_metric`:
the test's dropped "dead" port was rebound by a concurrent test's upstream (the
502 assertion received another test's 200 echo). It passed 3/3 alone and in the
full `--no-fail-fast` run above; plan item `598abb2b` owns the fix.

Mutation checks (restored afterwards): disabling the fingerprint release on
refusal fails 3 of the 8 behaviour tests; lifting the global cap additionally
fails `concurrent_spawns_never_exceed_the_global_cap`.

No container was created (only pre-existing `octipus-rust-db-test-*`
containers, hours old, remain; `label=octipus-conformance=1` empty). No push,
no GitHub action.

Parity ops: 12 fingerprints (whitespace, case, Unicode, artifact order, fork),
5 topic paths, a 35-step call-graph script over two root sessions (dedup,
reservation/release, parent and ancestor topics, unknown parent, unregister,
escalation, root re-registration, registry release), role rules (11 checks
incl. unknown parent/child) and 6 clamps, 4 concurrency and 5 per-user
decisions (allowed, refused, fail-open, empty user), 32 space classifications
and 9 tool-scope compositions (plan mode, every space role, listen trigger,
narrow and empty parent sets).

Behaviour tests (`tests/swarm_policy.rs`): 30 concurrent spawns over two trees
against a global cap of 5 with two roots running → exactly 3 children run, peak
≤ 5, 27 refusals with Node's note, permits back to 2; 40 concurrent spawns for
two users at 4/minute → exactly 4 each; nine refusal kinds reserve nothing
(`run` never called, no slot, spend, permit or fingerprint left); duplicate,
failure-retry, cache-hit and cache-error flows through the graph; root-session
isolation of graph and cache; role limits lowering budget and enforcing the
wall clock; a dropped spawn freeing slot, permit and fingerprint.

### Deviations (open)

- Fix, known issue #29: `unregister_fingerprint` also gives up the failed
  node's hash ownership, so a refused retry cannot wedge the brief.
- Concurrency is admitted atomically with a held permit; Node only compares
  `getRunningCount()` and the manager's own cap catches races later. Stricter.
- Node ships `checkUserFanOutBudget` but no spawn path calls it; the Rust gate
  exists and is off by default (`SpawnPolicy::user_fan_out`). When on it runs
  before the reserving gates, so a later concurrency/budget refusal has spent
  one window token (no worker or slot side effect).
- A cache read failure returns `Err(SpawnFailure)` (Node throws).
- Not in this item, with owners: the KV-backed `FanOutLimiter` and the
  `swarm_nodes` `SpawnCache` (`findCacheHit` + `incrementCacheHits`) with
  persistence `c98c595d`; `swarm.call_graph_cycle_blocked` / node-completed
  events and the companion maintenance-review scope with the gateway item;
  small-model tool cap, skill loader, lazy discovery and plan-tool gaps with
  routing `07450f90`.

### Proxy table

Unchanged (no route went native).

## Item #69 (3c-2) independent QA handoff — 2026-11-29

Added deterministic cancellation tests at both async admission seams (cache and
per-user limiter), duplicate rejection while admission is pending, successful
retry after dropping that future, and cache-hit precedence over global/per-user
caps while role restrictions still apply. Every path checks that no worker or
budget/global reservation leaks. Replaced the global-cap test's fixed 50 ms
sleep with waiting for all 27 refusals; 20 consecutive invocations passed.

Extended the Node peer with the real `lookupCacheHit` over a controlled
repository seam. Four new recorded operations cover hits in two root sessions,
miss and lookup failure, including session/hash query arguments and preservation
of the cached result's kind/output/spend/duration/notes. The peer checks Node's
hit counter too. All 73 operations match Node and the recorded fixture. This
does not prove the deferred persistent cache adapter or gateway event delivery.

Verification (each exit 0): `cargo fmt --all --check`,
`cargo clippy --all-targets --all-features -- -D warnings`, `cargo deny check`,
and `cargo test --workspace --no-fail-fast` from `rust/`; captured full run:
906 passed, 0 failed, 22 ignored. Focused swarm targets: 13 passed, 0 failed,
two manual benchmarks ignored. Those benchmarks were separately run and passed:
100,000 admission/refusal/release cycles in 8.22588 ms; 1,000 full library
policy/cache-miss/worker cycles in 62.961128 ms (debug, observational).
Peer-specific TypeScript checking also exits 0.

From `conformance/`, `npm test` (205 passed), `npm run lint`, `npm run typecheck`
and `npm run coverage` exit 0. Coverage stays HTTP 212/796, WS 4/26 + 6/24,
MCP 88/88; native-group coverage gate passes. No instrumented Rust coverage
percentage was collected. Exact commands, corrected test-expectation/formatting
failures, evidence and limits: `rust/QA-SWARM-POLICY.md`.

Proxy table/native-route registry unchanged. No production code, Node reference
directory or backend differential baseline changed. Full-stack web E2E and full
backend comparisons were not rerun for this library-only item. The implementation
handoff's deviations and the existing gateway/persistence/routing owners remain
unchanged. No stage-owned container remains; the 19 older test containers remain.
No pushes or GitHub actions. D1–D5 unchanged.

## Item #69 (3c-2) review fix: fingerprint cleanup ownership — 2026-11-29

The review of `7a7ad13e` found a race in `spawn_child_with`. When a registered
child failed or was cancelled, it cleaned up twice: `Registered` dropped first
and unregistered the brief, then the old `Reserved` guard dropped and released
the same fingerprint. Each step took the call-graph lock separately. A retry of
the identical brief on another worker thread could reserve the fingerprint
between the two steps. The stale release then removed the retry's reservation,
because no registered node owned it yet, and a third identical spawn was
admitted.

Fix (`rust/crates/octipus-agent/src/swarm/mod.rs`): `Reserved::register`
consumes the reservation and moves the fingerprint into the registered node.
After that, `Registered` is the only guard that can free the brief. `Reserved`
releases only a fingerprint it still holds, which covers refusals before
registration and dropped futures. The unit test
`swarm::tests::failed_child_cleanup_cannot_free_a_pending_retrys_reservation`
replays the sequence: A fails and unregisters, B reserves and stays pending, a
third spawn is refused, and B's own release frees the brief.

### Deviations (open)

- Added to the item #69 list: Node releases the reservation again after the
  run. That second release is harmless in single-threaded Node, so Rust drops
  it. Observable decisions are unchanged and the 73 parity operations still
  match Node.

### Verification

Run from `rust/`, each exit 0: `cargo fmt --check`;
`cargo clippy --all-targets --all-features -- -D warnings`; `cargo test` with
907 passed, 0 failed and 22 ignored; `cargo deny check`.

Run from `conformance/`, each exit 0: `npm test` with 205 passed (the security
subprocess passed 14), `npm run lint`, `npm run typecheck` and
`npm run coverage`. Coverage is unchanged: HTTP 212/796, WS 4/26 + 6/24, MCP
88/88.

The proxy table is unchanged. No containers were created. Nothing was pushed
and no GitHub action was taken. D1–D5 are unchanged.

## Item #70 (3c-3) handoff: swarm routing, scorers and contract retries — 2026-11-29

### Completed scope

Library only, in `rust/crates/octipus-agent/src/swarm/` (no route uses it yet;
the gateway item wires it):

- `receipt.rs` — `SideEffectCounters` (Node's JSON shape), `mergeCounters`,
  `buildReceipt` (counters `None` → listed in `unavailable`, never zeros),
  `formatReceiptBlock` and the persisted receipt JSON.
- `scorers.rs` — the `Scorer` union (serde, Node's wire shape), `runScorers`
  with the 15 min gate deadline and `notEvaluated`, `non_empty`, `contains`,
  `regex` (ECMAScript semantics via `regress`: UTF-16 code units, `u`/`v`
  code points, `i m s` flags, `y` anchored, V8's flag validation and its
  "Invalid flags" message), `json` (fence tolerant), `side_effect` (receipt
  counters, `filesTouched` rescue, total tool outage ignoring meta tools),
  `any_of`, `renderContractFeedback`, `formatCommandOutput`,
  `looksCatastrophic`, `deriveSchemaScorer` / `deriveCodeDiffScorer` /
  `deriveToolOutageScorer`, `effective_scorers` (Node's gate order) and
  `applyScorerVerdict`. `file_exists` and `command_exit_zero` go through a
  `ScorerHost`; without one they refuse non-retryably exactly as Node does
  for a child with no workspace / no shell tool.
- `attempts.rs` — `runChildAttempts` + `retryOnContractFailure` as
  `run_attempts` over an `AttemptRunner`: one `tool_error` crash retry on a
  new node, one lane-backup attempt for `provider_error`/`tool_error` when
  allowed and the backup differs (model id, or a non-empty different row
  name; a lookup failure keeps the original), contract retries bounded by
  `swarm.contractRetries` on the surviving model/route with the feedback
  leading the original message, guards in Node's order (scorer failures
  present, cancelled parent, non-retryable failure, renderable feedback,
  remaining tokens ≥ `MIN_CHILD_TOKENS` counted from what attempts reported,
  remaining wall ≥ `MIN_RETRY_WALL`), the retry's caps are the remainders,
  unrelated retry failures and worse-and-unchanged retries are discarded,
  the attempt trail (`Recovered after …` / `Still failing after …`),
  `discarded_tokens` and `appliedRoutePolicy`; `preferEarlierAttempt`.
- `mod.rs` — `spawn_child_routed`: the shared gates (`admit`, same order as
  item #69), then the ladder where each attempt runs on its own node (the
  first on the admitted child; later ones fresh budget with the attempt's
  caps and a fresh fan-out allowance, under the parent's cancellation), the
  same-node provider retry, a receipt from the worker's counters and, when
  `ok`, the gate (`contract_failed` on failure, receipt status kept in step).
  The fan-out slot is held across all attempts and its drop charges the sum
  of every attempt node's spend to the parent, also when the spawn future is
  dropped mid-ladder. `ChildResult` gained `discarded_tokens`, `receipt`,
  `scorer_outcome`, `applied_route_policy` and `ChildResult::new`.
  `spawn_child` / `spawn_child_with` behave as before (no receipt/gate).

### Verification

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-agent --test swarm_routing_parity` | 0 | 3 passed: 113 ops equal Node (`tests/swarm-routing-peer.ts`, real `src/` modules; the ladder is `SwarmSpawner.runChildWithRetry` with `singleSpawnAndRun` scripted as Node's own contract-retry test does, backup via the real `resolveModel` over the registry instance) and the recorded fixture `tests/fixtures/swarm-routing.json` |
| `cargo test -p octipus-agent --test swarm_routing` | 0 | 7 passed (fake provider through `spawn_child_routed`) |
| `npx vitest run --project unit src/core/swarm/{quota-fallback,spawner-backup,contract-retry,scorers,receipt}.test.ts` | 0 | Node reference: 4 files, 165 tests (the behaviour the Rust tests mirror) |
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo test --workspace --no-fail-fast` (rust/) | 0 | 917 passed, 0 failed, 22 ignored |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 pass (security subprocess 14); coverage unchanged HTTP 212/796, WS 4/26 + 6/24, MCP 88/88 |

Parity ops: 3 feedback renders, 49 scorer gates (every text/receipt kind,
JS regex flag/Unicode/sticky edges, fenced/invalid JSON, `filesTouched`
rescue, outage with only `spawn_child`, `any_of` retryability, hostless
refusals), 2 receipts + block, 1 counter merge, 5 verdicts, 7
`preferEarlierAttempt`, 6 command-output tails (UTF-16 budgets), 7
catastrophic-pattern checks, 4 derivations, 29 ladder scenarios (primary ok;
backup on provider error; no backup / same model / same id other row /
empty row name; crash retry then backup; crash retry recovery; backup
disabled; lookup throws; budget and timeout are final; contract retry pass,
exhaustion at 2, `contractRetries=0`, drift abort, drained pool, spent wall,
non-retryable failure, aborted parent, unrelated retry failure, worse and
unchanged vs worse with file changes, retry on the backup model after a
backup `contract_failed`, trail truncation at 200 UTF-16 units, shrinking
token remainders).

Behaviour tests (`tests/swarm_routing.rs`): provider error ×2 on the primary
(same node) then the backup on a new node, `used`/`discarded` 30/20 and the
parent charged 50 with the slot freed; scorer fail → retry led by
`PREVIOUS ATTEMPT REJECTED.` → pass, backup never consulted, 140 charged;
retry exhaustion (3 runs, `Still failing after 3`, 300 charged); total tool
outage fails the always-on gate; user quota is final (one run, no backup
lookup); provider quota skips the same-node retry and goes to the backup
once; cancellation during an attempt stops every further attempt (one run,
no backup lookup, spend still charged) and cancellation after a gate failure
starts no contract retry; a spawn dropped during the contract retry charges
both attempts (150) and frees the slot. Mutation checks (restored): summing
only the first node's spend fails 5 of the 7; removing the contract-retry
cancellation guard or the discarded charge of an unrelated retry failure
fails the parity tests.

No container was created (`label=octipus-conformance=1` empty). No push, no
GitHub action.

### Proxy table

Unchanged (no route went native).

### Deviations (open)

- Stricter: a cancelled parent gets no crash-retry or backup attempt (Node
  would register a node that stops at once). Not in the parity vectors for
  that reason; the contract-retry cancel guard is Node's and is.
- An attempt is infallible in Rust (`singleSpawnAndRun` throwing does not
  exist; failures are results), so Node's "contract retry threw → keep the
  original" path has no counterpart.
- Retry attempt nodes get derived ids `<child>-retry<n>` and are not
  registered in the call graph (the first node owns the fingerprint as in
  item #69); Node mints UUIDs and registers each. The gateway/persistence
  item (`c98c595d`) replaces both.
- An invalid regex pattern's reason after `/pattern/flags:` is regress's
  wording, not V8's (`Unterminated group` matched here; others may differ).
  Flag errors use V8's text exactly.
- `formatCommandOutput` / trail truncation cannot keep half a surrogate
  pair; such a cut drops the pair (counts stay JavaScript's).
- `JSON.parse` vs `serde_json`: a lone `\uD800` escape or an out-of-range
  number is invalid JSON here, valid in Node.
- Provider retry on the same node: the receipt uses the last run's counters
  (the real worker accumulates them itself).
- Not in this item, with owners: the `ScorerHost` (file/command checks,
  workspace snapshots, `scorerEnvironmentError`) and `parseScorers`
  → new item `d7342288`; primary lane resolution, executor model, pre-spawn
  availability, the registry-backed `BackupResolver` and fork/ordinary
  messages → new item `887b9ff4`; worktrees, attempt history, verification
  evidence rows, events and persistence → `c98c595d` / gateway item.

## Item #70 independent QA handoff — 2026-11-29

Added five fake-provider tests in `swarm_routing.rs`: zero contract retries,
disabled backup after provider quota, a contract retry staying on the backup
with all three attempts charged, an unrelated quota failure preserving the
original scorer diagnosis while charging discarded spend, and an isolated
100-primary-spawn observational benchmark (88.695495 ms including setup).
No timing threshold. Baseline targeted tests: 7 behaviour + 3 parity passed;
final: 12 behaviour + 3 parity passed, including 113 live Node/fixture results.
The known cancellation-test blind spot remains protected by the ladder parity
scenario; no claim that its fake-provider case alone detects guard removal.

All required gates exit 0: `cargo fmt --all --check`,
`cargo clippy --all-targets --all-features -- -D warnings`,
`cargo deny check`, `cargo test --workspace --no-fail-fast` (922 passed,
0 failed, 22 ignored across 83 target/doc-test summaries), and conformance
`npm test` (205 passed), `npm run lint`, `npm run typecheck`,
`npm run coverage`. Contract coverage unchanged: HTTP 212/796, WS 4/26 +
6/24, MCP 88/88. Native-group ratchet passes. Rust code coverage unmeasured.
Commands, evidence and limits: `rust/QA-item70.md`.

No new product defect reproduced; implementation deviations and follow-up
owners above remain unchanged. Proxy table unchanged; no native route switch,
Node reference edit, push or GitHub action. No stage-owned labelled container
remains; 19 older Rust test containers were left untouched (creation dates
predate this stage; existing cleanup item `3437be9a`).

## Item #70 review fix: JSON scorer nesting depth — 2026-11-29

Review of 546f0e36/71188fcf reproduced a parity defect: the `json` scorer
parsed with `serde_json::from_str`, whose fixed recursion limit rejects
valid output nested 128 levels deep, while Node's `JSON.parse` has no
nesting limit. `scorers.rs` now decides JSON validity with a small
iterative parser (`json_shape`): an explicit container stack, no tree and
no recursion, so neither parsing nor dropping deep model output can
overflow the stack. It returns the top-level object's keys for the
`object`/`requiredKeys` checks; keys are decoded through
`serde_json::from_str::<String>`. As a side effect it now also accepts
lone-surrogate escapes (`"\ud800"`) as `JSON.parse` does; such keys are
left out of the key list because no Rust `String` required key can equal
them.

Parity: 16 new `score` ops in `swarm_routing_parity.rs` (depths 127, 128,
200, an over-closed depth-200 array, required keys beside depth-200
nesting with escaped keys, a lone-surrogate key, trailing commas, leading
zero, exponent forms, `1.`, raw tab in a string, bad escape, broken
literal, two top-level values, missing colon). Fixture re-recorded from
live Node with `RECORD_SWARM_FIXTURE=1` (113 → 129 answers); Rust equals
Node on all 129. With the old `scorers.rs` the fixture test fails at the
depth-128 op. A Rust-only test checks a 1,000,000-level object passes and
an over-closed one fails (too long for the Node peer's argv).

No new deviation; the JSON depth gap is closed. Proxy table unchanged; no
native route switch, Node reference edit, push or GitHub action; no
containers created.

Gates, all exit 0: `cargo fmt --check`, `cargo clippy --all-targets
--all-features -- -D warnings`, `cargo deny check`, `cargo test` (923
passed, 0 failed, 22 ignored), conformance `npm test`, `npm run lint`,
`npm run typecheck`, `npm run coverage` (native-group ratchet passes,
contract coverage unchanged).

## Item #71 (3c-4) handoff: swarm lifecycle persistence and detached children — 2026-11-29

### Completed scope

Library only (no route uses it yet; gateway wiring is plan item
`74afb27c`), in `rust/crates/octipus-core` and `rust/crates/octipus-agent`:

- `octipus-core::swarm` — `LevelDefault`/`LevelDefaults` (moved from the agent
  crate, re-exported there unchanged) and `SwarmConfig::from_settings`, the
  runtime `swarm` section from the resolved settings map: one dotted key per
  leaf over Node's defaults (`perUserSpawnsPerMinute`, `orphanReaperIntervalMs`,
  `contractRetries`, `worktreeIsolation`, `worktreeLinkNodeModules`,
  `levelDefaults.<root|agent|subagent>.<tokens|wallMs|fanOut|maxPendingDetached>`;
  an absent `maxPendingDetached` keeps the depth's own default as
  `getLevelDefault` does). The caller passes `cfg.level_defaults` to
  `SwarmNode::root` and `spawn_child*`.
- `swarm/clock.rs` — `ActiveClock` (`pausedMs`): nested pause guards
  (approval/question waits, awaited children), credited waits (`addPausedMs`),
  `active()`, and `expired(cap)`, which never fires while paused. Every
  `SwarmNode` carries one; the child's wall-clock cap now races
  `child.clock().expired(cap)` instead of a plain `tokio::time::timeout`, and
  an awaited spawn (`SpawnBrief::mode = Await`, the default) pauses the
  parent's clock for the child's run (`onDelegationPause`).
- `swarm/store.rs` — the `SwarmStore` seam (object-safe) and `PgSwarmStore`
  over `swarm_nodes` and `run_events` (`create`, `updateStatus`,
  `cancelIfRunning`, `cancelNodes`, `markCollected`, `findRunningOlderThan`,
  `reapUncollectedDetached`, ledger `append`/`findByRoot`/
  `findRootsWithIncomplete`, `findById`), the persisted `SwarmChildResult` JSON
  both ways, and `SpawnCache` for `PgSwarmStore` (`findCacheHit` +
  `incrementCacheHits`, the item #69 cache seam).
- `swarm/ledger.rs` — `replayEvents`, `computeReconciliation`, `SwarmLedger`
  (`recordSpawn` fails loud, `recordTerminal` best effort, `replay`,
  idempotent `reconcile`, `reconcileAllIncomplete`).
- `swarm/reaper.rs` — `reapOrphanedSwarmNodes` with the liveness gate over a
  `Workers` registry (absent → zombie, blocked or recently active → alive,
  silent > max(threshold, 30 min) → wedged), the uncollected-detached pass,
  stopping every orphan's worker, and `start_periodic` (awaited first pass,
  then every 2 min re-reading the threshold).
- `swarm/detached.rs` — `DetachedChildren` (`DetachedChildManager` + the
  detach branch of `swarm-tool.ts`): pending cap `min(maxPendingDetached,
  fanOut)` with Node's refusal and pending reply, background run (a panic
  settles as `tool_error`), `worker_started` (agent id + steer sink),
  `collect`/`collect_all` (timeout or guidance interrupt leaves the child
  pending with Node's notes; re-registration of an id re-waits), the collect
  wait credited to the parent clock, `redeliver_last`, `cancel_all`,
  `auto_collect_timeout`, the `collect_children` tool body (timeout rules,
  `markCollected` for settled results, `formatCollectedResults`) and the
  `steer_child` tool body with Node's refusal texts.
- Spawner lifecycle (`SpawnPolicy::persist`): each attempt node gets its row
  (model, caps, brief hash, 4 000-unit preview, spawn mode, planned, user,
  workspace) and ledger `spawn` before it runs; a failed write means the child
  does not run (`denied`, `Spawn could not be recorded: …`, row cancelled as
  `spawn_not_recorded`, fingerprint freed). On settle: one `updateStatus`
  (result JSON, error = notes unless ok), one ledger terminal, and
  `swarm.node_spawned` / `swarm.node_completed` through `SwarmEvents`. A spawn
  future dropped mid-run settles the row (`cancelled`, `Spawn dropped before
  the child settled`) and the ledger once from a drop guard on the runtime.

### Verification

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-agent --test swarm_lifecycle` | 0 | 9 passed (in-memory store, fake workers, paused tokio clock) |
| `cargo test -p octipus-agent --test swarm_lifecycle_pg` | 0 | 1 passed (Postgres container, removed on drop) |
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (rust/) | 0 | 939 passed, 0 failed, 22 ignored (923 before) |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | coverage unchanged HTTP 212/796, WS 4/26 + 6/24, MCP 88/88; native-group ratchet passes |

Behaviour tests (`tests/swarm_lifecycle.rs`): configured agent tokens/wall/
fan-out (50 000 / 20 s / 2) reach the spawned child's budget; a child paused
60 s on an approval then working 5 s finishes inside a 20 s cap while the same
work unpaused times out, and the awaiting parent's active time stays < 1 s;
a detached child leaves the parent's clock running until `collect_all`,
whose 20 s wait is credited back; detach/steer/collect with persistence (cap
refusal, not-pending / empty / not-started refusals, delivery, short wait →
`running` + still pending, full collect → both `completed` and collected, one
`result` event each, 2 spawned + 2 completed events, pool 200 charged, slots
free, redelivery); a guidance interrupt returns `timeout` with Node's note
and leaves the child pending; failure, cancellation and a dropped spawn each
produce exactly one row update and one ledger terminal; an unrecorded spawn
(row write fails, or ledger write fails) never runs and frees its brief;
reaper spares blocked and busy workers, cancels zombie and wedged rows and
the forgotten detached child, stops exactly those workers, then is a no-op;
restart reconcile cancels only the in-flight node once.

Postgres test (`tests/swarm_lifecycle_pg.rs`): real rows/ledger for an
awaited child (workspace, parent, mode, tokens, result, planned, model), a
cache hit in a fresh graph of the same root session (`cache_hits` 1, worker
never run) and a miss from another root session, a detached child marked
collected, a simulated crash with in-flight nodes in two root sessions:
`reconcile(root A)` leaves root B untouched, the boot pass reconciles B, a
second pass is a no-op, the reaper cancels the uncollected detached child and
an hour-old zombie, completed rows of both roots/workspaces stay as they were.

Mutation checks (restored): disabling the drop-guard settle fails
`cancellation_failure_and_drop_each_settle_once`; removing the awaited-spawn
pause fails `approval_waits_do_not_consume_the_child_wall_cap`.

No push, no GitHub action. The single test container this item creates is
removed on drop; the 19 older `octipus-rust-db-test-*` containers predate
this stage (cleanup item `3437be9a`).

### Proxy table

Unchanged (no route went native).

### Deviations (open)

- Wall clock: the provider retry on the same node now shares the node's
  clock (Node's behaviour); before this item each retry got a fresh cap.
- `swarm.*` settings outside the schema range keep their default (Node
  refuses them on write and fails the boot parse).
- `findRunningOlderThan` compares against the database clock (Node: app
  clock vs `created_at`); `incrementCacheHits` is one atomic update (Node
  reads then writes).
- The `swarm.node_spawned` budget payload omits `startedAt` and per-pool
  `used` beyond 0; `swarm.node_completed` reports the persisted status.
- `taskBriefPreview` never keeps half a surrogate pair.
- `cancel_all` forgets pending children (as Node); they stop through the
  parent's cancellation token.
- Not in this item, with owners: worktrees (`swarm.worktreeIsolation`,
  receipt worktree report, stale-worktree sweep) → `09a2e3ac`; attempt
  history in collected results, child user-request notices / wake on
  approval, the KV-backed `FanOutLimiter`, Node-peer fixtures for
  `formatCollectedResults` and the ledger fold → `6c2562ce`; boot reconcile,
  periodic reaper, `Workers` over the agent manager, events into the hub and
  the tool registrations → `74afb27c`. Retry attempt nodes keep derived ids
  (`<child>-retry<n>`) until the gateway mints UUIDs.

## Item #71 (3c-4) independent QA handoff — 2026-11-29

QA found and fixed a high-severity active-time accounting bug in
`DetachedChildren::collect_all`: retrospective pause credit allowed the
parent's live wall-cap timer to expire during collection, and dropping the
collection future lost the entire credit. Two paused-Tokio regressions failed
on the implementation (exit 101). Collection now holds a pause guard throughout
the wait; completion and future cancellation both release it.

Added `rust/crates/octipus-agent/tests/swarm_collect_clock.rs`: live expiry
across a collect/guidance interrupt, dropped waits, zero timeout/empty collect,
overlapping approval pauses, and a fake worker through `spawn_child` that
collects for 30 seconds under a 10-second active cap and then works 2 seconds.
An explicit observational benchmark verifies 1,000 detach/collect cycles
(35.398686 ms under workspace-test load, no latency pass threshold).

Verified commands and actual process exits: `cargo fmt --all --check` 0;
`cargo clippy --all-targets --all-features -- -D warnings` 0;
`cargo deny check` 0; `cargo test --workspace --no-fail-fast` 0
(944 passed, 0 failed, 23 ignored). Baseline lifecycle + Postgres tests passed
10/10; the final added target with `--include-ignored --nocapture` passed 6/6.
Conformance `npm test`, `npm run lint`, `npm run typecheck`, and
`npm run coverage` each exited 0 (205 tests passed; native-group ratchet passed).
HTTP coverage remains 212/796, WS 4/26 + 6/24, MCP 88/88. No instrumented Rust
coverage percentage is claimed. Full evidence, development failures and scope
limits: `rust/QA-swarm-lifecycle.md`.

Proxy table and native-route registry unchanged; no route switched native,
and no differential backend compare or full-stack web E2E was run for this
library-only item. Persisted-state isolation across root sessions/workspaces
is verified; filesystem/worktree isolation remains `09a2e3ac`. Tool and worker
wiring, gateway events, and single-owner boot/reaper operation remain
`74afb27c`; neither deployed integration nor simultaneous Node/Rust reaping is
certified here. Other implementation deviations and their owners above remain
unchanged. No new user decision, push, or GitHub action. All stage-created test
containers were removed; only the 19 pre-existing labelled test containers
remain, untouched, and no `octipus-arena-*` container was touched.

## Item #71 (3c-4) review fixes: settlement windows and gate-aware persistence — 2026-11-29

The read-only review of `4e29137a` reproduced four correctness defects. All four are fixed in `rust/crates/octipus-agent/src/swarm/`. Each has a regression in `rust/crates/octipus-agent/tests/swarm_lifecycle.rs`. Before the fix, the four regressions failed (9 passed, 4 failed). After the fix, they pass (13/13).

1. **The routed spawn persisted its result before the receipt and scorer gate ran.** `spawn_child_routed` wrote the `swarm_nodes` row and the ledger terminal before the attempt's receipt was built and before the scorer gate ran. A gate-rejected output was therefore stored as `completed`. The result cache serves `status = 'completed'` rows, so it could serve that rejected output. `run_child` is now split into `begin` and `end`. The routed attempt writes the row, the ledger terminal and `swarm.node_completed` only after the receipt and gate have been applied. A rejected attempt now persists as `contract_failed` with the scorer notes. Regression: `a_gate_rejected_attempt_persists_as_contract_failed`.
2. **A dropped batch collection lost the results it had already received.** When a `collect_all` future was dropped, the children it had already settled were gone from the pending list and could not be redelivered. `collect_all` now marks the whole batch as `last_collected` up front. A drop guard calls `redeliver_last` when the batch never reaches the caller, so the settled children return to pending with their results. Regression: `a_dropped_collect_all_keeps_already_settled_children`.
3. **A spawn dropped during start persistence was not settled.** `Settle` was only created after the row and the ledger `spawn` had both been written. It is now armed before the first write. A drop during the start writes cancels the row with `SPAWN_DROPPED` (if it exists) and closes the ledger. A recorded start failure disarms the guard after its own `spawn_not_recorded` cleanup. Regression: `a_spawn_dropped_mid_start_settles_its_row_and_ledger`.
4. **Terminal persistence disarmed its guard before the writes finished.** `finish` disarmed the guard before awaiting the writes. `Settle` now tracks which writes are still owed: the row and the ledger terminal. Each is cleared only after its await completes. A drop during `finish` writes the remaining steps with the child's real terminal `NodeUpdate`, not `cancelled`. Regression: `a_spawn_dropped_mid_finish_settles_with_its_real_terminal`.

The spawn futures grew past `clippy::large_futures`, so `run_node` is now boxed inside `run_child` and the routed attempt. There is one known limit, marked with a `ponytail:` comment. If a dropped `INSERT` is still in flight, it may commit after the drop's cancel has already run. The reaper's running-older-than sweep is the backstop for that case.

Verification (exit codes): `cargo fmt --check` 0, `cargo clippy --all-targets --all-features -- -D warnings` 0, `cargo deny check` 0, `cargo test` (workspace) 0 with 948 passed, 0 failed and 23 ignored. Conformance `npm run test`, `lint`, `typecheck` and `coverage` each exited 0. The native-route registry and `coverage.json` are unchanged. The proxy table is unchanged. No route was switched to native, nothing was pushed and no GitHub action was taken. No containers were created. Open deferrals are unchanged: `09a2e3ac` (worktree isolation) and `74afb27c` (gateway, worker and boot/reaper integration).

## Item #72 (3c-5) handoff: pipeline manager walker, checkpoints and status transitions — 2026-11-29

### Completed scope

New module `rust/crates/octipus-agent/src/pipeline_walk.rs`. It is library code; no route uses it yet. It ports the Node pipeline manager's walk over the item #43 graph library (`compile_template_to_graph`, `validate_graph`, `select_edge`, `route_exhausted`, `is_retry_exhausted`). It writes the same tables Node writes: `pipelines`, `pipeline_nodes`, `pipeline_edges`, `pipeline_checkpoints` and `plan_items`.

- **Template validation.** `createAndRun` is ported: the `maxRetries` override (0–10), compile-and-refuse of a bad graph, persistence of nodes and edges, and the entry checkpoint. A `foreach` head takes its first body stage's approval flag and role.
- **Checkpoints.** `WalkState` serialises to and hydrates from checkpoints with `serializeWalk`/`hydrateWalk` semantics: lenient per field, and `None` without a cursor or with a malformed handoff timestamp. A checkpoint is saved before every node entry, keeping the newest 50.
- **The walk itself.** Ported: pause and stop checks at each boundary, the consumed pause request, the token-pool pause (`poolExhaustedSummary`, en-US digit grouping), `MAX_STEPS`, and unknown nodes. Also ported are visit counting and step approval (Approve / Skip / Stop, unanswered → paused, `autoApproveUnattended` with nobody watching).
- **Human and loop nodes.** `human` nodes are ported, including unanswered → paused and asking again on resume. So is the `foreach` head: closing the finished item, failing on an empty plan, plan approval, auto-approval, the `maxPlanItems` cap that skips the rest with Node's reason, and claiming the next item. Retry budgets and the handoff chain reset per item, and prerequisite deferral works through `deferredItems`.
- **Step visits.** Prompt composition is ported: `expandPromptTemplate`, the item block, QA feedback, contract feedback and the producesPlan refinement note. Contract failures retry on their own budget, and a planner that leaves no items is a contract failure. An empty reply or a worker failure fails the pipeline, with remaining items listed.
- **QA routing.** Ported: verdict repairs (`VERDICT_REPAIR_LIMIT` 2, then `audit_gate_failed` stops the run), coverage re-audits, `qa_fail` feedback, and escalation when retries run out. Abort fails the run. Continue Anyway still ends as `failed`, as Node does: `unescalatedQaFailure` stays set.
- **Edges, handoffs and outcome.** Edge traversal is counted in memory and on the row. Forward handoffs are built. The final summary is completed (with `completedAt`) or `STOPPED at … (outcome)` and `failed`, with sources appended.
- **Run lifecycle.** `runGraphInner`'s lease (one walker per pipeline per process), cancellation → `stopped`, and failure bookkeeping (running items → failed, remaining items in the summary) are ported. So are `pause`, `stop` (running and awaiting nodes → pending, the walk is cancelled), `reconcileInterrupted` and `resume`. Resume covers the newest checkpoint or a rewind to `fromSeq` that deletes later checkpoints, `freshAttempt`, a refusal when the recipe has changed, and a skipped current item → loop head.

Effects sit behind `PipelineEffects`: `run_stage`, `gate_verdict`, `ask`, `handoff` and `format_handoffs`. The QA verdict contract and correction prompts, and the interrupted-attempt note, belong to the effect as well.

### Verification

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (rust/) | 0 | 952 passed, 0 failed, 25 ignored (+4 unit tests, +2 Docker-gated tests) |
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored` | 0 | 2 passed (Postgres container + Node peer) |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 tests passed; coverage unchanged: HTTP 212/796, WS 4/26 + 6/24, MCP 88/88 |

`tests/pipeline_walk_parity.rs::walker_matches_node` runs 17 scenarios through Node and through Rust. The Node side is `tests/pipeline-walk-peer.ts`: the real `PipelineManager` with `spawnWorker`, `requestApproval` and `actionRecovery.reviewPipeline` stubbed, as `pipeline-loop.test.ts` does. Both sides run on one migrated Postgres. For every scenario it compares:

- the worker calls (stage, item, and feedback / contract / repair markers) and the questions asked;
- pipeline status, `completedAt` and the summary head;
- node visits and status, plan-item status and error, and edge traversals;
- every checkpoint's node, steps, item, traversals, contract retries, verdict repairs, pending feedback, pending rejection, loop marks and attempt.

The 17 scenarios cover:

- a successful two-item loop;
- a QA retry;
- QA exhaustion with abort, and with continue twice;
- audit (verdict-repair) exhaustion;
- a contract retry;
- the item cap;
- the plan rejected, unanswered, approved, and auto-approved when unattended;
- a human node answered, and a human node unanswered then resumed;
- a step skipped, and a step unanswered;
- a stop during QA, then resume;
- a pause request, then resume.

All 17 traces are equal. The test also asserts the expected outcomes, so a regression shared by both sides cannot pass as parity. After a stop or pause, resume repeats no completed stage: Plan and item one's Implement keep one visit each.

`reconcile_then_resume_reruns_only_the_interrupted_node` is Rust only. It simulates a crash inside item two's QA. A running pipeline refuses to resume. `reconcile_interrupted` pauses the pipeline and resets the node to pending; a second pass is a no-op. Resume re-runs only `QA:item two`. A rewind with `fromSeq` and `freshAttempt` re-runs only Implement and QA.

Mutation check (then restored): removing the per-item traversal reset makes the `success` scenario differ from Node.

The test containers were removed on drop. The 19 pre-existing labelled containers are untouched, and no `octipus-arena-*` container was touched. Nothing was pushed and no GitHub action was taken.

### Proxy table

Unchanged. No route went native, and `native-routes.json` is unchanged.

### Deviations (open)

- **Test-only stand-ins.** The parity test uses a test gate in place of `gateQaVerdict` (a JSON block is judged; anything else is an unparseable verdict repair) and stub handoffs. The real gate, handoffs, QA prompts and attempt ledger are item `51998aea`. Until then `qaAttempts` is carried and reset per item but never appended to, and the escalation has no best-attempt note.
- **Paths not ported here** (item `16953043`):
  - evidence hooks and `verifyCommand`; a resume of the `finalEvidence` checkpoint just ends the walk;
  - `assertStageEvidence` (contract failures come from the effect today);
  - coordinator-owned criteria;
  - structured-handoff stops (`deferredUntil`, `blockedOnDecision`, `stopped`, `environmentBlocked`) and uncertain actions;
  - environment and policy rechecks;
  - permission profiles and environment or profile auto-approval;
  - overnight escalation;
  - the budget warning and acknowledgement at item boundaries;
  - companion budgets;
  - stage partial-output persistence;
  - the resume watchdog and replay review;
  - run events, gateway events, chat messages and notifications.
- **Queued plan edits.** The Rust walker refuses `pendingItemEdits` with an error rather than walking a plan the user changed (`applyItemEdits` is in `16953043`).
- **Work-plan projection.** Plan-item and pipeline writes do not run the `syncWorkPlan` projection. The octipus-tools plan projection wraps them when the walker is wired (`74afb27c`).
- **Metadata writes.** Metadata updates merge with jsonb `||` and remove keys with `-`, where Node writes a spread copy. The result is equal for the keys the walker writes. Node's handling of `pendingItemEdits` is not needed, because the walker refuses that case.

## Item 72 independent QA handoff — 2026-11-29

Expanded `pipeline_walk_parity` from 17 to 23 Node/Rust scenarios and added five
checkpoint/prompt/retry-boundary unit tests plus an opt-in serialization
benchmark. New scenarios cover empty plans/replies, exhausted contract retries,
audit repair recovery, approval timeout/resume and repeated human waits. The
crash/reconcile/rewind test also checks refused resumes leave saved traces
unchanged and exhausted visit counters execute no stage effects.

The new tests reproduced two defects before fixing them: a checkpoint carrying
`steps=u32::MAX` panicked before the visit guard, and manual plan/step approvals
lost `approved_by`. Saturating the step increment and persisting manual approvers
fix both. Human-input and automatic-approval actor semantics still match Node.
The scripted contract-failure effect now emits Node's exact error text.

Focused tests exit 0: five unit tests; both Postgres integration tests with all
23 differential traces equal; one explicit benchmark (10,000 checkpoint round
trips in 249.792247 ms). All four Rust gates exit 0, including
`cargo test --workspace --no-fail-fast`: 957 passed, 0 failed, 26 ignored,
661.71 s, default parallelism. Full command evidence and the initially failing
regressions are recorded in `rust/QA-item72-pipeline-walker.md`.

Conformance gates exit 0: 205 tests, lint, typecheck and coverage ratchet. Coverage
is HTTP 212/796, WS client-to-server 4/26, server-to-client 6/24, MCP 88/88.
Proxy table and `native-routes.json` are unchanged; pipeline routes remain
proxied. Frozen reference directories match the input commit `d41b21c1`.

Existing effect/evidence/projection/wiring deviations above remain open under
`51998aea`, `16953043` and the gateway integration items. Additional source-review
gaps (human field/option metadata and caller-supplied stop events) are tracked by
new prerequisite `9927d5b6-1cdb-498e-95cb-8a5e312b4f36` before native pipeline
routes; no runtime failure is claimed for those untested adapter paths.
Rust line coverage and full-stack web E2E are not measured by this item.
Separate source-review prerequisite `a74ffbe4-56e6-4dcd-9683-0d41a13f6d82`
adds a runtime audit of plan approval timeout/resume at the foreach head. Its
first-visit approval condition needs a dedicated reproduction before native
routes; no runtime failure is claimed by this QA for that untested path.
Final container checks show the same 19 pre-existing labelled Rust-test
containers and no conformance containers; none created here remain. No push,
GitHub action, or arena-container operation ran.

## Item #71 (3c-4) review fixes, round 2: cancellation windows — 2026-11-29

The read-only review of HEAD `91978dd4` reproduced three remaining correctness defects in the swarm lifecycle. All three are fixed in `rust/crates/octipus-agent/src/swarm/`. Each has a permanent regression in `rust/crates/octipus-agent/tests/swarm_lifecycle.rs`; the in-memory store can now also hang `mark_collected`. With the fixes stashed, the three regressions failed (13 passed, 3 failed). With the fixes, the file passes 16/16.

1. **A `collect_children` cancelled during `mark_collected` lost the collected results.** `collect_all` disarmed its drop guard as soon as the batch settled, but the tool then awaited `mark_collected` for each result before returning the formatted answer. A drop in that window removed the children from pending without delivering them. `collect_children` now holds its own `Undelivered` guard until the formatted answer is returned, so a drop at any point restores the settled children through `redeliver_last`. Rows already marked collected in the store stay marked; the next collection marks them again. Regression: `a_collect_dropped_mid_mark_collected_keeps_the_results`.
2. **A replacement generation collected by a dropped batch was not restored.** `last_collected` recorded the generation each id had when the batch started. When a child was re-registered while the batch waited, `collect` correctly switched to the new generation, but `redeliver_last` then compared the stale batch generation with `latest` and skipped the restore. `last_collected` now holds ids only. `redeliver_last` restores the entry the batch actually collected, as long as its generation is still the newest registration and the id is not pending again. Regression: `a_dropped_batch_restores_a_replacement_generation`.
3. **Parent cancellation did not interrupt pending durable-start writes.** `Life::start` awaited `create_node` and the ledger `spawn` without watching the child's cancellation, so a stop during a slow or hung write left the spawn blocked. The writes now race `child.cancelled()`. On cancellation the writes are abandoned, and the child returns `cancelled` with Node's cascade note (`Cascaded cancellation at <id>: <reason>`) and its own node id. The armed `Settle` is given that terminal `NodeUpdate` and writes it once on drop: the row becomes `cancelled` with the cascade reason, and the ledger gets one `cancel` terminal. The child never runs, and its fan-out slot is released. `terminal_update` is shared with `finish`. Regression: `parent_cancel_interrupts_a_pending_durable_start`.

Known limit (unchanged, marked `ponytail:`): an abandoned `INSERT` may still commit after the settlement runs. The reaper's running-older-than sweep is the backstop. The ledger already tolerates a terminal that arrives before its `spawn`.

Verification (exit codes): `cargo fmt --check` 0, `cargo clippy --all-targets --all-features -- -D warnings` 0, `cargo deny check` 0, `cargo test` (workspace) 0 with 960 passed, 0 failed and 26 ignored (log: `conformance/runs/fix71-r2-cargo-test.log`). Conformance `npm run test` (205 passed), `lint`, `typecheck` and `coverage` each exited 0. The native-route registry and the proxy table are unchanged. No route was switched to native, nothing was pushed and no GitHub action was taken. No containers were created. Open deferrals are unchanged: `09a2e3ac` (worktree isolation) and `74afb27c` (gateway, worker and boot/reaper integration).

## Item #73 (3i-2) handoff: CLI tool bridge server — 2026-11-29

### Completed scope

`rust/crates/octipus-tools/src/cli_agent/bridge.rs` ports `startCliToolBridge`
(src/core/cli-tool-bridge.ts). This is the loopback HTTP capability server
that the `octipus-mcp` agent bridge and the `agent-bridge-client` shell
fallback call. It is a library: wiring it into the CLI worker belongs to
3i-3. The port covers:

- **Auth and routing.** A 256-bit key per bridge, compared in constant time
  (`subtle`). Any non-empty `Origin` is refused, and so is a wrong or missing
  `Authorization` (401). A closed or inactive run answers 410. `GET /tools` and
  `POST /call` match exactly; anything else is 404.
- **Listing.** The retry-key schema is added to tools that change something
  (`replaySafety`, `permissionAction`; not to tools whose schema already takes
  the key, nor to unqueued tools). `call_discovered_tool` is listed when only
  core tools are advertised, and a dispatched call keeps the exact membership
  check.
- **`POST /call`.** The 1 MiB limit (413). `Invalid JSON tool call`. The
  `callSchema` check with zod 4's issue messages and order: name, then
  arguments, then unrecognised keys. The refusals `TOOL_BLOCKED`,
  `TOOL_PERMISSION_DENIED` and `TOOL_NOT_REGISTERED_FOR_AGENT`, each with
  `executed: false`. An unexpected executor fault gets a flat 500 and the
  detail is logged only.
- **Queue.** One FIFO chain per worker. Read-only context tools
  (`get_pipeline_status`, `monitor__*`, `answer_pipeline_approval` and the
  `unqueued` option) skip it. A queued call whose caller left is never
  executed.
- **Deadlines.** The queue-wait clock starts when the call ahead settles or
  expires. The execution clock is `timeoutMs` plus the tool's own timeout,
  which is the largest of the requested `timeout` (or the schema default),
  `executionTimeoutMs` and the floor. Delegation waits (`longWait`) have no
  bridge clock. Approval waits pause the clock and re-arm it in full
  afterwards. `endApprovalWait` returns 400 `approval_timeout`. Timeout
  messages say whether execution may have started. Node's `setTimeout`
  clamping is ported.
- **Retry key.** `clientRequestId` replays a settled result with the replay
  note, or joins a call that is still running. A conflicting fingerprint
  returns `CLIENT_REQUEST_ID_REUSED`. A failed or `isError` call is forgotten.
  A retry that joins a queued call dropped before it ran runs the call itself.
  The key is stripped from the arguments unless the tool's schema takes it.
  The retry-key set is bounded at 500 entries, in insertion order.
- **Hooks.** `abandoned` fires when a started call loses its caller or its
  deadline. `undelivered` and `delivered` fire when a result is ready after
  the caller has gone. `delivered` does not fire for a reply to a destroyed
  response; this is Node's behaviour, found by the parity run.
- **`close()`.** Idempotent. It cuts every connection, which settles their
  calls as caller-gone, and stops listening.

### Parity

`tests/cli_tool_bridge_parity.rs` runs 25 scenarios against Node's own
`startCliToolBridge`, through the peer `tests/cli-tool-bridge-peer.ts`, and
against the Rust bridge. Both sides get the same HTTP request sequence and the
same commands: gate release, deactivate, disable tools, approval end,
`toolNames` and close. The test compares:

- every status and body;
- transport errors;
- command replies;
- the executor calls in order, with their arguments;
- the `abandoned`, `undelivered` and `delivered` hooks.

The scenarios cover:

- auth, origin and routes;
- listing schemas;
- discovered tools;
- refusals, malformed calls and faults, including the exact 1 MiB boundary;
- an inactive run, including one that goes inactive while a call is queued;
- retry-key replay, conflict, empty keys, key order, failure, a queued join
  and key ownership;
- the queue bound with unqueued reads;
- the execution timeout, the tool's own timeout and its default, the floor,
  `longWait` and `executionTimeoutMs`;
- approval approved, denied and timed out;
- an undelivered result;
- a dropped queued write;
- close with calls in flight.

Results:

- Zero diff in 4 of 4 consecutive runs.
- The Rust trace also equals the recorded Node fixture
  (`tests/fixtures/cli-tool-bridge.json`, recorded with
  `RECORD_CLI_TOOL_BRIDGE_FIXTURE=1`).
- Mutation check, then restored: not stripping the retry key makes 5
  scenarios differ.

`rust/crates/octipus-mcp/tests/agent_bridge_rust.rs` runs the real
`octipus-mcp` binary against the Rust bridge:

- `agent-bridge-client tools` and `call`: retry-key replay, `isError` exits 1,
  a refusal exits 1 with `Agent bridge rejected request (400)`, and a wrong key
  gets 401.
- The stdio MCP server in bridge mode: `initialize`, `tools/list`, a
  successful `tools/call`, and a refused call returned as an `isError` result.

### Deviations

- **`requestTimeout`.** Node's `server.requestTimeout` (30 s for the whole
  request, checked lazily) is approximated by a 30 s cap on reading the body,
  answered with 408 and a JSON body. The 10 s header timeout is hyper's
  `header_read_timeout`.
- **Response headers.** Rust sends `Content-Length`; Node uses chunked
  encoding. Status, body, `Content-Type` and `Cache-Control` are the same.
- **`delivered` timing.** It fires when hyper drops the response body, that
  is, after the write. Node fires it on the end callback.
- **JSON parsing.** `serde_json` refuses lone-surrogate escapes and numbers
  outside the f64 range, which `JSON.parse` accepts. Those bodies get
  `Invalid JSON tool call`.
- **Key source.** The key is read from `/dev/urandom`; the crate's
  `cli_agent` module is unix only.

### Verification

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (rust/) | 0 | 965 passed, 0 failed, 26 ignored (includes both new targets) |
| `cargo test -p octipus-tools --test cli_tool_bridge_parity` | 0 | 4 consecutive runs, zero diff vs Node and vs the fixture |
| `cargo test -p octipus-mcp --test agent_bridge_rust` | 0 | 2 passed |
| `npm test` / `lint` / `typecheck` / `coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 passed; coverage unchanged: HTTP 212/796, WS 4/26 + 6/24, MCP 88/88 |

Proxy table and native-route registry are unchanged. Node reference
directories and D1–D5 are unchanged. No containers were created. Nothing was
pushed and no GitHub action was taken.

## Item #73 independent QA handoff — 2026-11-29

QA of `e05b1782` adds three raw-JSON differential scenarios, the 500-entry
retry-cache boundary regression, and an opt-in loopback benchmark in
`rust/crates/octipus-tools/tests/cli_tool_bridge_parity.rs`. Trace comparison
also refuses unequal trace counts. The scenarios cover nested fingerprint
ordering, array-order conflicts, tool-scoped retry keys, recovery after executor
faults, validation order and null arguments.

The new regression reproduced one medium-severity parity defect: stripping
`clientRequestId` with `Map::remove` moved the last argument property into its
place. Node's `delete` preserves argument order. An executor that serializes
arguments returned different text. `shift_remove` fixes it; the regression
failed with exit 101 before the fix and passes after it. Existing Node fixtures
and reference code are unchanged.

All four Rust gates exit 0, including default-parallel
`cargo test --workspace --no-fail-fast`: 967 passed, 0 failed, 27 ignored.
Three consecutive focused bridge target runs each exit 0 with 3 passed,
0 failed, 1 ignored, retaining zero diff against the 25-scenario live Node
peer and recorded fixture. MCP bridge integration exits 0 with 2 passed.
Explicit benchmark exits 0: 200 measured new-client round trips after 20 warmups
per backend; Node median/p95 11.72/15.69 ms, Rust 9.97/11.41 ms, observational.

Conformance `npm test`, `npm run lint`, `npm run typecheck`, and
`npm run coverage` all exit 0; 205 tests pass. Contract coverage is unchanged:
HTTP 212/796, WS client-to-server 4/26, server-to-client 6/24, MCP 88/88.
Exact command evidence, reproduction and limits are recorded in
`rust/QA-item73-cli-tool-bridge.md`. No instrumented Rust coverage or full-stack
web E2E was run for this library-only item.

Proxy table and native-route registry are unchanged. Existing recorded
protocol deviations remain; worker wiring is still 3i-3. No stage-owned test
container remains; the 23 pre-existing labelled containers were left untouched.
No arena container was operated on. No push or GitHub action was taken.

## Item #73 review fixes — 2026-11-29

The review found two defects that Node's single thread cannot produce.

Simultaneous retries of one `clientRequestId` could all miss the retry cache
and each execute the tool (88 executions over 50 rounds, Node 50), because the
lookup and the later `remember` took the `keyed` lock separately on a
multi-threaded runtime. Lookup, fingerprint conflict check, enqueue and
reservation now happen under one `keyed` guard (lock order `keyed` → `queue` →
`queue_bounded`). `enqueue` also swaps `queue_bounded` under the queue lock and
returns the predecessor's `bounded`, so concurrent queued calls start their
queue-wait clock from their real predecessor rather than a racy read.

Finished keyed calls kept the bridge alive after close and drop through the
cycle `Inner.keyed → Keyed.call → Call.inner → Inner`. `Call.inner` is now a
`Weak<Inner>`; the `abandoned` hook is skipped once the bridge is gone.

`rust/crates/octipus-tools/tests/cli_tool_bridge_races.rs` adds both
regressions (50 rounds × 8 simultaneous same-key requests must execute 50
times with 7 replays per round; an executor-captured sentinel must be released
after keyed calls, close and drop). Both fail on 13ee72dd and pass with the
fix. The Node-peer parity target still gives zero diff. No protocol deviation
was added; proxy table and native-route registry are unchanged.

## Item #74 (3i-3) handoff: CLI agent worker layer — 2026-11-29

### Completed scope

`rust/crates/octipus-tools/src/cli_agent/worker.rs` ports the worker layer of
`CLIAgentWorker.executeCLI` (src/core/cli-agent-worker.ts) around the process
runner from item 3i. `CliWorker::execute_cli` runs one vendor CLI invocation
with its single cold retry. Services owned by other subsystems are reached
through the `WorkerHost` trait: repositories, the quota tracker, cost
accounting, the permission decision path, credential redaction, the agent
service and prompt dumps. The port covers:

- **Checks before launch.** The CLI tool table (`getCLIToolConfig`, including
  the per-adapter `isQuotaError` patterns) and the native-tools refusal. Also
  the row settings and credential owner, the quota pre-check and the spend
  check. The missing-cwd rule for a borrowed dev-mode project path, and the
  worktree override.
- **Vendor session reuse.** `cli_agent/session_store.rs` ports the store keys,
  `fingerprintRun`, the stored-record check and the in-process child claims.
  The worker computes the fingerprint for root and keyed children, with the
  legacy Codex fingerprint. It mints the Claude id as UUIDv7 or takes the Codex
  id from the stream. For a resumed run it builds the resume delta and the
  history bounded by `boundColdHistory`. Session records are written early,
  when the vendor announces or answers, through a sequential chain, then at the
  end of the run. A child stopped by a limit keeps its confirmed id; a child
  over budget drops it. A dead session triggers one cold retry. A prompt that
  is too long triggers one tightened cold retry.
- **Run environment.** `cliEnvFor` and `buildChildEnv`, including the personal
  CLI home. The bridge variables, the host's runtime environment and the
  credentials to mask. A managed scratch directory sets
  `TMPDIR`/`TMP`/`TEMP`. Codex MCP discovery (`codex mcp list --json` from the
  run's PATH) and Codex runtime-info telemetry.
- **Live steering.** Steering over Claude's stream-json input, through the new
  `RunHooks` and `Control` interface of `run.rs`. The interrupt waits for a tool
  boundary. The tool-use batch is registered first. The control-response is
  acknowledged, and an interrupted cancellation counts as success. Guidance is
  submitted as one user turn, and its acknowledgement adds it to the messages.
  The 30 s acknowledgement timeout is armed, unacknowledged guidance goes back
  to the queue on close, and `steer()`/`stop()` work from outside the run loop.
- **Limits and failures.** The permission relay and its failure. The turn
  limit (`onTurn`/`onTurnCount`) and the billable-token budget kill
  (`BudgetExceededError`). The aborted-run result. Quota detection with
  `providerResetAt` and `markExhausted`. The run-error and exit-code failures,
  with `cliDiagnostics`.
- **Telemetry and accounting.** Usage accounting: thought stats, Antigravity
  step usage, and character estimates when the vendor reports none. Native
  tool flow observation and root commentary delivery. `cliRun`/`cliContext`
  metadata through `observeContext`, prompt dumps and execution diagnostics.

`run.rs` gained `run_cli_hooked` (with hooks, a control channel and one timer)
and `RunSpec::mask` (runtime credential masking of events, samples, trailing
text and stderr). `RunOutcome` now carries the raw `text` and `run_error`.
`run_cli` keeps its signature and behaviour, and the 22-scenario fixture and
the lifecycle suite are unchanged. `environment::runtime_path_in` takes the
run's home explicitly.

### Parity

`tests/cli_agent_worker_parity.rs` runs 13 scenarios through two paths, both
against the fake vendor CLI `tests/fake-cli-worker.sh` (multi-spawn, interrupt
and user-uuid acknowledgement, Codex MCP listing):

- **Node.** Node's real `CLIAgentWorker.executeCLI`, through the peer
  `tests/cli-agent-worker-peer.test.ts` run under vitest, with the repositories
  and services mocked.
- **Rust.** `CliWorker`, with a host that behaves like those mocks.

Both sides run in the same root, so fingerprints compare raw. The test
compares:

- every agent event in order;
- each turn's result or error (name, message, `resetsAt`, `cliDiagnostics`);
- what every spawn saw: argv, cwd, chosen environment, and stdin with the
  steering, interrupt and permission lines;
- the final `cliSessions` and every session-store write;
- usage records, quota marks and metadata patches;
- flow observations, commentary and prompt dumps;
- the worker's final state;
- the parser counters.

The scenarios cover:

- resume across two turns;
- the dead-session retry;
- the prompt-too-long retry;
- the budget kill;
- a keyed child over its turn limit;
- the permission relay and its failure;
- live steering;
- a user stop;
- the post-run quota and the quota pre-check;
- masking with a character estimate;
- a Codex thread with MCP discovery.

Results:

- Live comparison: zero diff.
- The full target (live, recorded fixture, non-degenerate check) passed in
  3 of 3 consecutive runs.
- The recorded fixture is `tests/fixtures/cli-agent-worker.json`, recorded
  with `RECORD_CLI_AGENT_WORKER_FIXTURE=1`. Fingerprints, UUIDs, clock
  timestamps and scratch names are numbered.
- Mutation check, then restored: removing `finish_interrupt` on the
  interrupted result makes `claude-steering` differ from the fixture.

### Deviations

- **Scope.** This item is `executeCLI` and the steering, permission and budget
  handling around it. The `run()` layer is not here: bridge startup and bridged
  tool execution, the run-context block, follow-up turns, the auto-collect of
  detached children, inline UI, approval waits and terminal bookkeeping. It is
  the new item 3i-5.
- **Space runs** are refused (`openSpaceToolHome` is not wired). The 30 s
  interrupt-timeout path has no scenario. Both belong to the new item 3i-6.
- **Codex context reading.** Live reading (`codexContextReader`, every 5 s and
  at close) is not ported, and nor is prompt-composition telemetry
  (`measureCliPayload`, `recordLatestComposition`, context fill). The worker
  saves `cliRun` only; the peer strips `promptComposition` from the patch.
- **Muse and Vibe.** The Muse allowance quota and Vibe's buffered output do
  not apply, because `build` refuses both adapters (item 3i-4).
- **Steering wake timing.** Node wakes in a microtask after each stdout
  chunk; Rust settles after each line. The two are equal when the CLI blocks
  on input between the events that matter, as Claude does at tool boundaries.
  `steer()` from outside reaches the loop as `Control::Wake` after the current
  line; Node calls `wakeForGuidance` synchronously.
- **Live-guidance write failures** are not restored to the queue at write
  time. The close path returns unacknowledged guidance instead.
- **Launch files.** The bridge's MCP config file is removed at the end of each
  invocation. Node removes it at the next launch or at the end of the run.
- **Small ceilings.**
  - The fingerprint sorts tool names in byte order, where Node uses
    `localeCompare`.
  - `providerResetAt` reads RFC 3339 only.
  - The scratch directory has no cross-process sweeper.
  - The run timeout is wall-clock time; this is unchanged from 3i.
- **Side-effect counters** are the invocation's parser only. The worker-level
  merge belongs to 3i-5.

### Verification

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (rust/) | 0 | 975 passed, 0 failed, 27 ignored |
| `cargo test -p octipus-tools --test cli_agent_worker_parity` ×3 | 0 | 3 passed each run |
| `npm run test` / `lint` / `typecheck` / `coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 passed; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88 (unchanged) |

Proxy table and native-route registry are unchanged. Node reference
directories and D1–D5 are unchanged. No containers were created. Nothing was
pushed and no GitHub action was taken.

## Item #74 independent QA: worker boundaries — 2026-11-29

Added six differential scenarios (19 total): exact billable-token cap, one
token below the cap, permission denial, exhausted prompt-too-long retry,
tool-use/tool-result burst steering, and resume with a null conversation
generation and a legacy clear marker. The fake CLI's `@burst` directive emits
the next protocol lines together. Explicit outcome assertions prevent a
shared failure on both sides from counting as successful boundary coverage.
The original 13 scenarios are retained. The fixture was recorded
from Node only, after the live comparison passed; normalization is unchanged.

Four session tests cover valid reuse, mismatched and malformed records,
strict clear-time boundaries, reentrant claims, per-session/per-key isolation,
release ownership, and eight simultaneous claimants with exactly one winner.
Tests use isolated temporary directories and unique claim names. No API route
changed; integration coverage exercises worker/process/host communication.

Found and fixed a medium-severity parity bug in `session_store.rs`:
`conversationGeneration: null` suppressed the `clearedAt` fallback. Reproduce
with `cargo test -p octipus-tools --test cli_agent_session_boundaries
null_generation_falls_back_to_clear_marker_like_node -- --exact` from `rust/`.
Before the fix this exited 101, `0 passed; 1 failed`, with `left: ""` versus
`right: "2001-01-01T00:00:01Z"`. Filtering null before falling back restores
Node's `sessionGeneration` behavior. The Node peer and Rust host now initialize
turn generation from their canonical helpers; the peer's former hand-set
empty generation could not exercise legacy resume. An intermediate QA
assertion caught this fixture-setup error (combined target exited 101 with
four session passes, three parity passes and one parity failure); corrected
setup and the outcome assertion now pass, including a real `--resume` launch.

### Commands and evidence

All Cargo commands below run from `rust/`; npm commands run from
`conformance/`. No test retries are enabled.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test cli_agent_worker_parity` (baseline) | 0 | 3 passed, 0 failed |
| `RECORD_CLI_AGENT_WORKER_FIXTURE=1 cargo test -p octipus-tools --test cli_agent_worker_parity rust_worker_matches_node -- --exact` | 0 | 1 passed; live Node/Rust zero diff, fixture from Node |
| `cargo test -p octipus-tools --test cli_agent_session_boundaries` | 0 | 4 passed, 0 failed |
| `cargo test -p octipus-tools --test cli_agent_worker_parity --test cli_agent_session_boundaries` ×3 (final) | 0 each | 8 passed, 0 failed, 1 manual benchmark ignored; parent PATH variants `/home/patrice/.cargo/bin:/usr/bin:/bin`, `/home/patrice/.cargo/bin:/usr/local/bin:/usr/bin:/bin`, and inherited PATH |
| `cargo test -p octipus-tools --test cli_agent_worker_parity` ×3 (final) | 0 each | 4 passed, 0 failed, 1 manual benchmark ignored each; 19 scenarios zero diff |
| `cargo test -p octipus-tools --test cli_agent_worker_parity permission_round_trip_benchmark -- --ignored --exact --nocapture` | 0 | 1 passed; 20 samples after warm-up; final p50 13.518463 ms, p95 14.933136 ms, max 16.220592 ms |
| `cargo fmt --all` (format preparation) | 0 | |
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` | 0 | 205 passed, 0 failed |
| `npm run lint` | 0 | Checked 53 files; no fixes applied |
| `npm run typecheck` | 0 | |
| `npm run coverage` | 0 | HTTP 212/796 (26.6%); WS 4/26 (15.4%) + 6/24 (25.0%); MCP 88/88 (100%) |
| `bash -n rust/crates/octipus-tools/tests/fake-cli-worker.sh` (repository root) | 0 | shell syntax valid |
| `node_modules/.bin/biome lint --write --stdin-file-path=src/worker-peer.test.ts --error-on-warnings < rust/crates/octipus-tools/tests/cli-agent-worker-peer.test.ts > rust/target/qa-item74-peer-lint.ts` (repository root) | 0 | root lint rules; `cmp` of input and output exits 0, no source changed |

The benchmark includes fake-process spawn, permission relay and cleanup,
with mocked services. It has no timing threshold and makes no live-provider
or Node-relative performance claim. No instrumented Rust line coverage was
collected. npm warns `Unknown env config "store-dir"`; commands still exit 0.
The direct peer lint probe exited 1, `No files were processed in the specified
paths.` (root configuration excludes `rust/`). A `--config-path=conformance`
stdin probe exited 1, `The given configuration file
(/home/patrice/Github Rep/octipus-rust/conformance) is not a root configuration.`
The root stdin probe without `--write` exited 1, "The contents aren't fixed.
Use the `--write` flag to fix them." The final stdin command above is the
successful check; its output is byte-identical to the peer source.

Full workspace verification and final cleanup evidence are recorded below.
The first detached full-workspace invocation discarded output
and exit status; it is not counted as passing evidence. A subsequent run
captures both under ignored `rust/target/qa-item74-workspace.{log,exit}`.

That captured `cargo test --workspace --no-fail-fast` run exited 101:
978 passed, 2 failed, 28 ignored (sum of target summaries); the only failing
target was `cli_agent_worker_parity`. It exposed a second, test-only defect: both worker
fixture checks fail when a detached shell's inherited PATH lacks the operator
Go-bin entries present while recording. The parsed expected/got diff contained
only `spawns.0.env.4` and `spawns.1.env.4` (PATH); live Node/Rust equality still
passed. Child PATH is now fixed to the scenario's fake bin, an isolated
`runtime/bin` Node symlink, and `/usr/bin:/bin`. Runtime-home additions still
compare exactly. Node discovery uses the installed runtime, including when it
lives outside system directories. Re-recorded all 19 Node worker traces with
that deterministic input; the original scenarios change only their PATH
entries. No PATH normalizer was added. The final complete run uses separate
`rust/target/qa-item74-workspace-final.{log,exit}` evidence.
An independent parsed diff against `git show HEAD:rust/crates/octipus-tools/tests/fixtures/cli-agent-worker.json`
confirmed exactly 16 changed fields across the original 13 scenarios, all
spawn PATH entries; the remaining six scenarios are new.

Proxy table and native-route registry are unchanged. No new route group went
native, so no HTTP baseline was re-recorded or full-stack web E2E claimed.
All deviations in the preceding implementation handoff remain, except that
burst-output steering now has a differential regression. The 30 s interrupt
timeout remains item 3i-6; outer `run()` integration remains item 3i-5. Do not
reinterpret the worker-layer gate as completion of those deferred items.

### Final workspace gate and cleanup

`cargo test --workspace --no-fail-fast` from `rust/` exited **0** on the
corrected tree: **980 passed, 0 failed, 28 ignored**, summed across 93 target
summaries including doc-tests. The final worker target itself reports
`4 passed; 0 failed; 1 ignored`; its manually invoked benchmark passed
separately. The ignored exit-status file contains `0`. All four Rust gates
and all four conformance gates passed before the local commit.

Read-only cleanup check, repository root:
`docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"`
exited 0. Its final 23 names are exactly the pre-existing test containers;
no container from this stage remains. Those existing containers were left
untouched. Tool discovery exposed no dedicated Docker tool in this stage,
so this listing used the registered shell. No `octipus-arena-*` container
was touched. `git diff --check` exited 0. Changes are limited to the worker
session helper, Rust-side tests/peer/fixture, this handoff and the changelog.
Frozen `src/`, `mcp-server/`, `web/`, proxy/native registries, D1–D5 and all
other checkouts are unchanged. Nothing was pushed; no GitHub action occurred.

Next stage: review the null-generation compatibility fix and test PATH
pinning, preserving exact live comparison. Continue outer worker wiring and
the space/interrupt-timeout work only in their existing 3i-5/3i-6 items.

### Item #74 review fix: scratch-base ownership — 2026-11-29

The review found that `Scratch::create` accepted an existing
`octipus-owned-temp-<uid>` base without checking it, because a recursive
`mkdir` succeeds on a pre-existing symlink to a directory or on a directory
owned by another user. A planted base would then receive the run root, the
owner marker and the CLI's `TMPDIR`. Node's `createManagedTemporaryDirectory`
already refuses this (`src/core/temporary-directory.ts:102`). The Rust worker
now runs the same check through `owned_base`: `lstat` must show a real
directory owned by the current uid, otherwise it fails with Node's message
"Managed temporary directory base is not an owned directory". The regression
test `scratch_rejects_unsafe_bases` covers a symlinked base (nothing is
written into the symlink target) and a root-owned base, and it checks that
creation works once the base is safe. The parity fixtures are unchanged, and
this adds no deviation.

## Item #75 (3i-4) handoff: Grok Build, Mistral Vibe, Muse Code and the shell guard — 2026-11-29

### Completed scope

Rust `build()` no longer refuses Grok Build, Mistral Vibe, Muse Code or
`connection.shellGuard`. New modules under `rust/crates/octipus-tools/src/cli_agent/`:

- `shell_guard.rs` ports `src/core/cli-shell-guard.ts`. `block_reason` is
  `shellGuardBlockReason`, with JavaScript regex semantics through `regress`
  and WHATWG URL parsing through `url`. `hook_output` is the hook script's
  stdin-to-stdout body, for both the Claude/Codex and the Antigravity
  dialect. Node ran a generated `.cjs` file with `node`. In Rust the hook is
  the new `octipus cli-shell-guard` subcommand, which needs no configuration
  and fails open. `hook_command(exe)` builds its command line.
- Launch wiring in `args.rs`:
  - Claude gets `--settings claude-shell-guard.json`. A space or personal run
    gets `claude-space-guarded.json` instead.
  - Codex gets `--dangerously-bypass-hook-trust -c hooks.PreToolUse=[…]`.
  - `BuildEnv.shell_guard_hook` carries the command. A guarded launch without
    one is refused, never run unguarded.
- `vendors.rs`:
  - Grok Build: `prepareGrokRuntime`, including the isolated `GROK_HOME`,
    `config.toml`/`managed_config.toml`/`prompt.txt`, the state directory
    keyed by login and workspace, the linked sessions directory and the env.
    Also `grokToolIsolationError`, which `run.rs` checks on `system/init`.
  - Mistral Vibe: `buildVibeArgs`, `resolveVibeMode`, the per-launch
    `VIBE_HOME` seeded from `~/.vibe` (`getOrCreateVibeHome`), and
    `injectVibeMcpServer`, both scoped and unscoped (the latter with the
    `~/.octipus/mcp-token` fallback). Also vibe's `parseOutput`.
  - Muse Code: `buildMuseArgs` (MSP over stdio, `museTurn`), `mspLine`,
    `museProtocolStep`, `museWorkspaceFor`, `prepareMuseHome` (including
    `muse skills list --json`, which switches every skill off),
    `disposeMuseHome` (the login move-back, with the mtime/size stamp),
    the stale-home sweep and `museSessionLogExists`.
- `toml_js.rs`: TOML parsing through the `toml` crate, keys in file order,
  plus a byte-exact port of smol-toml 1.9 `stringify`.
- `parser.rs`:
  - `parseMuseEvent`: error responses, unanswerable requests, turn and
    model-attempt events, agent-message deltas and completions, tool calls
    (including the ones muse refused before they ran), context and token
    usage, allowance, and the terminal turn.
  - `museAllowance` and the new `CliSignal::Allowance`.
  - `postParseBufferedEvents` for vibe and Antigravity.
- `run.rs`:
  - Buffered output (`RunSpec.buffer_output`): the running thought at spawn,
    raw stdout, and the answer parsed at close with post-parsed tool events.
  - The muse turn write and stdin end (`museProtocolStep`); stdin stays open
    while a turn is pending.
  - Muse counts as isolation-verified at start.
  - Grok's init isolation check.
- `worker.rs`:
  - The Muse home is prepared before the build and disposed when the
    invocation ends.
  - A missing Muse session log means a cold start.
  - When the allowance is spent (`usedPercent >= 100`), `markExhausted` runs
    with the vendor's reset time, and the quota failure takes the vendor's
    reset.
  - The per-launch `VIBE_HOME` is removed.
  - Vibe runs are buffered.
  - Quota patterns are corrected for Vibe and Muse (Muse includes
    `isProviderQuotaMessage`).
  - The Grok model pattern `cli/grok-build` was missing; the Rust table only
    had `cli/grok`.
  - New `WorkerSetup` fields: `shell_guard_hook` and `bridge_tool_names`.

### Parity

`tests/cli_agent_parity.rs` grew from 21 to 39 scenarios against the fake CLI,
now also installed as `grok`, `vibe` and `muse`. `muse skills list` prints
`$FAKE_CLI_SKILLS`. The new scenarios are:

- **Shell guard:** Claude guarded, Claude space-guarded, Codex guarded.
- **Grok Build:** success with bridged `use_tool`; resume with a tool-isolation
  breach; output before init; no bridge; tools set on the row.
- **Vibe:**
  - a bridged buffered run with `tool_calls`, tool results and the
    last-assistant answer;
  - an unscoped run whose seeded config has existing `[[mcp_servers]]` and the
    token fallback, with non-JSON output;
  - no config and a failing exit;
  - an invalid permission mode.
- **Muse Code:**
  - a full MSP turn with skills switched off, the linked login with a fixed
    mtime, images, effort from `extraArgs`, bridged and refused tool calls,
    deltas incl. a non-text field, token, context and allowance events with
    the tie on the later reset;
  - a quota-stopped resumed turn;
  - `sessionNotFound` on resume;
  - an unanswerable request;
  - no bridge;
  - a permission mode on the row.

The Node peer (`tests/cli-agent-peer.ts`) follows executeCLI's handlers. It
covers the buffered stdout path, the `museProtocolStep` writes, the Muse/Grok
isolation rules and the worker's muse prepare/dispose and `VIBE_HOME` removal.
Its `muse` binary is resolved through `configuredCliBinary`, which loads the
server config, so the harness passes test-only `MASTER_KEY`/`JWT_SECRET`/
`SESSION_SECRET`.

Normalisation adds: `grok-<rand>`, `grok-build/<id>`, `vibe-home-<rand>`,
`muse-home-<rand>`, `muse-ws/<id>` and UUIDs (muse command ids are UUIDv7).

The guard has its own differential check, run in the same test against Node:

- 57 commands through `shellGuardBlockReason` vs `block_reason`;
- 11 hook payloads through Node's real generated hook script (`node shell-guard.cjs`)
  vs `hook_output`.

The guard's fixture is `tests/fixtures/cli-shell-guard.json`.

Results:

- Live Node vs Rust: zero diff.
- Full target: 5 tests, passed in 5 of 5 consecutive runs.
- The 21 existing recorded scenarios are byte-identical after re-recording,
  which was done from Node only.
- Mutation check: dropping the allowance tie-break makes `muse-turn` differ
  from the fixture. Restored afterwards.

### Deviations

- **Shell guard hook.** In Rust the hook is the `octipus` binary, not a Node
  script. The parity runs pass Node's hook command string as
  `shell_guard_hook`, so the launch files compare equal. Node's
  `shell-guard.cjs` is filtered out of the file snapshots. The decision and
  the hook output are compared separately (above).
  `bin/octipus/tests/process.rs` runs the real subcommand.
- **Windows.** The Codex `.cmd` wrapper and stdin prompts for vibe are not
  ported; the crate is unix-only. Antigravity gets no shell guard, as in
  Node's code.
- **TOML.** Datetimes are re-written as strings, and integers beyond ±2^53
  lose precision. smol-toml keeps a `TomlDate` and refuses such integers.
  Vendor configs hold neither.
- **Grok turn limit.** Grok's `--max-turns` without a finite limit is
  `Infinity`, where Node prints `undefined`. The worker always passes a
  finite limit.
- **Buffered parsing.** The buffered path applies vibe's `parseOutput`,
  because vibe is the only buffered agent CLI.
- **Muse skills error text.** The message for a failed `muse skills list` is
  worded differently from Node's `execFile` error text. This affects the
  error path only.
- **No worker-level parity yet.** The worker-level parts above are ported but
  not yet covered by `cli_agent_worker_parity` (unchanged, still passing).
  New follow-up item 3i-4b covers that, together with filling
  `bridge_tool_names`/`shell_guard_hook` from the run layer (3i-5).
- **Space runs** are still refused by the worker; this belongs to 3i-6.

### Verification

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --check` (rust/) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (rust/) | 0 | |
| `cargo deny check` (rust/) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (rust/) | 0 | 989 passed, 0 failed, 28 ignored |
| `cargo test -p octipus-tools --test cli_agent_parity` ×5 | 0 | 5 passed each run |
| `npm run test` / `lint` / `typecheck` / `coverage` (conformance/) | 0 / 0 / 0 / 0 | 205 passed; HTTP 212/796, WS 4/26 + 6/24, MCP 88/88 (unchanged) |

The proxy table and the native-route registry are unchanged. The Node
reference directories and D1–D5 are unchanged. No containers were created.
Nothing was pushed and no GitHub action was taken.

## Item #75 (3i-4) independent QA — 2026-11-29

Verified the existing fake-CLI differential before adding tests: `cargo test
-p octipus-tools --test cli_agent_parity` exited 0 (5 passed). Added three
executable integration tests in `rust/bin/octipus/tests/process.rs`: byte-exact
Node-recorded hook responses for both vendor dialects, public-read and malformed
input behavior (including non-string commands and invalid UTF-8), and executing
the generated hook command from a binary path containing spaces. Each process
runs with a cleared environment and isolated temporary working directory.

Extended the missing-hook builder regression to Claude Code and Codex CLI,
covering `None`, empty strings and whitespace-only strings. Added an opt-in,
threshold-free decision benchmark in `cli_agent_parity.rs`.

### Finding and regression evidence

**Medium: blank shell-guard commands were accepted.** With `shell_guard=true`
and `shell_guard_hook=Some("")`, Claude returned a successful `BuiltCommand`
whose hook had no executable command. The filtered regression command below
exited 101 before the fix (0 passed, 1 failed), panicking on
`Result::unwrap_err()` because the builder returned a successful command.
`BuildEnv::hook()` now rejects empty and whitespace-only commands, using the
same error as a missing hook. The regression passes for both adapters. This
is a Rust builder-configuration boundary; valid launch traces retain zero diff
against Node. `CHANGELOG.md` records the operator-visible refusal.

The first expanded-test attempt also exited 101 (4 passed, 1 failed, 1 ignored):
`Codex CLI: Scoped Codex launch requires discovered MCP configuration; refusing to launch an unscoped CLI run`.
That was a test setup error: Codex validates discovery before checking its hook.
The test now supplies `codex_mcp_servers=Some(vec![])` to reach the intended boundary.

Correction to the implementation handoff: the unchanged recorded fixture has
**39 adapter scenarios, 55 guard-command decisions and 11 hook outputs**, rather
than 57 guard-command decisions. No fixtures were re-recorded in this QA stage.

### Verification

Rust commands use `rust/`; npm commands use `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test cli_agent_parity` | 0 | baseline: 5 passed; five consecutive runs before the blank-hook regression and five after its fix: 5 passed, 1 opt-in benchmark ignored each |
| same command, initial expanded-test setup | 101 | 4 passed, 1 failed, 1 ignored; corrected Codex discovery prerequisite |
| `cargo test -p octipus-tools --test cli_agent_parity shell_guard_without_a_hook_is_refused_not_ignored` (before fix) | 101 | 0 passed, 1 failed; empty-hook acceptance reproduced |
| `cargo test -p octipus --test process cli_shell_guard -- --nocapture` | 0 | twice: 4 passed, 0 failed |
| `cargo test -p octipus-tools --test cli_agent_parity shell_guard_decision_benchmark -- --ignored --nocapture` | 0 | 1 passed; 40,000 decisions in 34.768611664 s (debug build, concurrent test load; observational only) |
| `cargo fmt --check` / `cargo fmt --all --check` | 0 | baseline and final formatting gates |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | baseline and after the fix |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (intermediate native run) | 0 | 992 passed, 0 failed, 29 ignored; log: `rust/target/qa75-workspace.log` |
| `cargo test --workspace --no-fail-fast` (final native run, started after the fix) | 0 | 992 passed, 0 failed, 29 ignored; log: `rust/target/qa75-workspace-final.log` |
| `npm test` | 0 | twice: 205 passed, 0 failed |
| `npm run lint` | 0 | 53 files checked, no fixes |
| `npm run typecheck` | 0 | no diagnostics |
| `npm run coverage` | 0 | ratchet and native-group gates passed |

The first workspace attempt through Octipus codemode reported
`Execution timed out after 300000 ms`; it supplied no process exit code.
Its cargo process continued and later ended. That attempt is not counted as a
passing gate. Native runs capture actual process exits and separate logs.
Npm emitted the non-fatal warning
`Unknown env config "store-dir". This will stop working in the next major version of npm.`

Contract coverage is unchanged: HTTP 212/796 (26.6%), WS client-to-server 4/26
(15.4%), WS server-to-client 6/24 (25.0%), MCP 88/88 (100%). No instrumented Rust
line/branch coverage was collected. This stage ran live adapter/guard Node-vs-Rust
differentials, not a fresh whole-HTTP comparison or full-stack web E2E run.

Worker-level Muse allowance/session-log and Vibe cleanup/accounting parity stays
with existing item 3i-4b; run-layer wiring stays with 3i-5 and Space runs with
3i-6. The preceding handoff's Windows, TOML, Grok finite-limit and Muse skill-error
text deviations remain open. The proxy table/native-route registry, frozen
reference directories, web/TUIs and D1–D5 are unchanged. No push or GitHub action.
Final `docker ps -a --filter label=octipus-rust-test=1` inventory contains only
the 29 pre-existing test containers seen during the initial inventory. All
stage-created test containers were removed by the harness; pre-existing
containers, including every `octipus-arena-*` container, were left untouched.

## Item #76 (3j) handoff: WS gateway coverage — 2026-11-29

### Completed scope

Coverage first, as the item asks. The new conformance-owned scenario
`gateway-native` (`conformance/src/gateway-scenario.ts`, last in
`src/scenarios.ts`) sends, on `/gateway`, every message type the `gateway` and
`gateway-ws` suites leave out:

- the handshake refusal (`auth_error` and the 4001 close), `ping`/`pong`, a
  refused resource `subscribe`, `unsubscribe` and the `subscribed`
  acknowledgement;
- the agent frames on an idle session: `agent.stop`, `approval.respond` and
  `permission.respond` for unknown ids (with the `permission.pending`
  re-snapshot), `session.stop` (two `session.stopped` events), `replay` (after
  an event, without `afterEventId`, a missing session), another user's
  `session.stop`/`replay`/`chat.steer` refusals, `chat.steer` with mode `steer`
  refused, `chat.interject` (a side answer from the fake provider), `voice.set`;
- a seeded space `conf-gateway` with one note and one pending edit proposal:
  `space.subscribe` (refused and accepted), `file.leases` (lease taken and
  released over REST), the live document from two tabs (`doc.join`, an invalid
  and a not-joined `doc.update`, `doc.awareness`, a relayed `doc.update`, a
  stale-epoch update and its resync, `doc.saved` after the debounce,
  `doc.proposals` on the proposal's reject, `doc.status` on space archive and
  unarchive, `doc.leave`, `doc.closed` when the note is archived);
- a room created over REST: `room.subscribe` (refused and accepted),
  `room.typing` before subscribe, `room.post` (a message and a `/help`
  command), `room.read`, `room.typing`, `room.cancel_queued` (NOT_QUEUED),
  `room.unsubscribe`, `room.subscribe` with `afterMessageId` (`room.catchup`);
- `remote.frame` while visiting is off (`remote.event` with the refusal).

Live-document frames carry Yjs bytes whose client ids are random per process
and an `epoch` of 9 random bytes. A new normalisation rule
(`canonicalDocFrames` in `conformance/src/normalize.ts`, unit-tested in
`conformance/test/doc-frames.test.ts` with negative cases) decodes them per WS
stream: epochs and Yjs client ids are numbered by first appearance; updates
become their structs (clock, length, origins, inserted text) and delete set;
state vectors become `[client, clock]` pairs; awareness updates become
`[client, clock, state]` entries. Undecodable bytes are kept raw under
`{ undecodable }`, because the key `update` otherwise matches
`RULES.timeKeys` and would be masked as a clock value.

Code review of e8bb6e27 found three gaps in that rule, fixed in the follow-up
commit. Structs dropped their `parent` reference and every non-string content
payload (`ContentAny`, `ContentFormat`, `ContentEmbed`, `ContentBinary`,
`ContentType`, ...), so drift in those parts was invisible; each struct now
carries `parent` (root type name or `c<n>:<clock>`) and its full content under
`payload`. Client labels followed wire order, which `Y.encodeStateAsUpdate`
derives from the numeric client id (descending), so two equivalent
multi-writer histories could compare unequal. Clients new in a frame are now
labelled by what they wrote (rendered with unlabelled refs as `?`), and
structs, delete sets, state vectors and awareness entries are emitted in label
order. Non-string `state`/`update`/`stateVector` values passed through raw and
a number under `update` was then masked as `<time>`; every non-string is now
kept as `{ undecodable }`. Whole-path regressions (canonicalisation followed
by `normalize`) live in `conformance/test/doc-frames.test.ts` and
`doc-frames-edge.test.ts`; all three fail against the previous rule.
`baseline/40-gateway-native.json` was re-recorded from Node because of the
representation change only (new `parent` and `payload` keys; labels and
content unchanged); no other baseline file changed.

Two ordering races were found and fixed in the suite, not normalised away.
`ping` is answered by the hub directly, while `room.presence` and
`space.presence` are published after an asynchronous name lookup, so the
suite waits for those events explicitly before its ping/pong barrier.

### Coverage

`npm run coverage` (exit 0): WS client→server 26/26 (was 4/26), WS
server→client 23/24 (was 6/24), HTTP 217/796 (was 212; side effect of the
REST calls the scenario makes), MCP 88/88. `ping`, `pong` and `events_dropped`
are counted through the scenario's `covers`. `ping`/`pong` are dropped from the
comparison by `RULES.dropWsTypes`, but the suite asserts the pong's
`serverTime`. `events_dropped` is declared by the contract and the client, but
no Node code sends it (`grep` finds only `protocol.ts:765` and
`client.ts:438`). The suite asserts that no received frame has that type.

Not covered: `remote.link`. Node sends it only when an outbound federation link
that was up closes (`visitor-client.ts` `linkClosed` → `visitor-ops.ts`
`announce`). A self-link is refused (`host-server.ts:511`), so it needs a second
install as host. That is new plan item 3j-2 (`e98d5184`), inserted before 3k.
**The item's acceptance criterion "24/24" is not met: 23/24.**

### Native flip: not done (deviation)

`/gateway` is still proxied to Node. One gateway socket is stateful, so it can
only go native all at once, and its handlers need parts that do not exist in
Rust yet:

- chat.send/steer/interject turns need the Rust agent runtime wired into a
  gateway (`74afb27c`, `29b45833` 3i-5, the root turn runner);
- `doc.*` needs the live-document hub (`e26b8cb8` 4e yrs);
- rooms/spaces need presence and the room turn queue (4f-3);
- voice mode needs 4d;
- `remote.*` needs the federation visitor.

The flip is the new plan item 3j-3 (`1bcb2442`), inserted before the Phase 4
gate. The groups the consistency audit marked MOVE-WITH-3j (task writes,
notification pushes, `doc.proposals`, space-note writes), and the hub-publishing
parts of 3k (`efc1246d`), wait for it. The coordinator should reorder 3k after
3j-3 or narrow it to routes that publish nothing on the hub.

### Baseline re-record

`npm run baseline` was re-recorded. Besides the new `40-gateway-native.json`,
recordings 18–39 changed. Scenarios 00–17 are byte-identical. The cause is
upstream #595 (`9c7e9823`, merged in `e3c282ce`): it changed the `codemode` tool
description in `src/tools/codemode.ts`, after the last baseline commit
(`20fd2bbd`). Prompt compositions show `codemode` chars/tokens and the totals
derived from them. Because the token counts changed, DB rows sorted by canonical
form moved, which renumbers `session_id`/`run_id` labels and permutes
`iteration` values in sorted cost rows. The failing-assertion list is the
pre-existing set (health, tools, experts, skills, messaging, channels, gateway,
expert-routing-flow, expert-registry-parity).

### Verification (exit codes)

| Command (cwd) | Exit | Notes |
|---|---|---|
| `npm run baseline` (conformance) | 0 | 41 recordings; failing list = pre-existing set |
| `npm run compare` (conformance), ×2 after the presence fix | 0, 0 | "No differences from the baseline" |
| `CONFORMANCE_TARGET=rust npm run compare` ×3 | 1, 0, 0 | run 1: only `39-vault-native` `GET /api/vault` credential order (known flake, items `11fce4fe`/`0a133e1c`; neither backend has an ORDER BY); runs 2 and 3 clean |
| `npm test` (conformance) | 0 | 208 passed (incl. 3 new doc-frame tests; `qa.test.ts` inventory gained `gateway-native`) |
| `npm run lint` / `npm run typecheck` (conformance) | 0 / 0 | |
| `npm run coverage` (conformance) | 0 | ratchet and native-group gates passed |
| `cargo fmt --check` / `cargo clippy --all-targets --all-features -- -D warnings` / `cargo deny check` (rust) | 0 / 0 / 0 | no Rust source changed |
| `cargo test` (rust) | 0 | 992 passed, 0 failed, 29 ignored; log `conformance/runs/item76-cargo-test.log` (git-ignored) |

The first Node compare after the initial baseline failed once on the
`room.presence` race described above. The suite was fixed, three subset
recordings were compared pairwise with zero differences, and the baseline was
re-recorded before the two clean compares.

### Proxy table

Unchanged. `/gateway` and `/ws` are proxied to Node, and `native-routes.json`
is unchanged.

### Open deviations

- WS server→client coverage is 23/24 (`remote.link`, item 3j-2).
- `/gateway` is not native (item 3j-3).
- `events_dropped` is covered as absent. A native gateway must not send it
  either, unless Node starts to.

No push, no GitHub action. Containers: each conformance run removed its own
`octipus-conformance-*` database (`docker ps -a --filter label=octipus-conformance=1`
is empty). Pre-existing `octipus-rust-db-test-*` containers from earlier stages
and the `octipus-arena-*` containers were left untouched.

## Item 76 independent QA handoff — 2026-11-29

Verified implementation commit `82be8851` on `rust-port`. Added nine isolated,
deterministic tests in `conformance/test/doc-frames-edge.test.ts`: valid empty
updates, delete ranges, corrupt updates/vectors/awareness, invalid non-string
fields, epoch-label reset, non-mutation, unrelated/empty frames, and the real
`canonicalWsFrames` → `normalize` → `diff` comparison path. The observational
benchmark decoded 1,000 updates in 8.14 ms; no timing threshold was imposed.
No production implementation or baseline recording was changed by QA.

### Acceptance verdict

| Criterion | Verdict | Evidence |
|---|---|---|
| WS coverage 26/26 c2s and 24/24 s2c | **Not met** | 26/26 and 23/24; only `remote.link` remains uncovered (3j-2, `e98d5184`) |
| Node and Rust zero diff twice | Met | Four fresh compares exited 0, with all 41 recording files matching |
| Four Rust gates exit 0 | Met | Commands below |
| Native gateway, event bus and replay buffer | **Not delivered** | `/gateway` and `/ws` remain proxied; native flip deferred to 3j-3 (`1bcb2442`) |

Do not close the original item as a completed native gateway. The split has
delivered conformance preparation only. Preserve the MOVE-WITH-gateway groups
until 3j-3; coordinator must reorder the hub-publishing parts of 3k after that
flip, or narrow 3k accordingly. `events_dropped` remains asserted absent.

### Verification

| Command | Cwd | Exit | Result |
|---|---|---|---|
| `npm test` (before edits) | conformance/ | 0 | 208 passed, 0 failed |
| `npm test` (intermediate) | conformance/ | 0 | 216 passed, 0 failed |
| `npm test` (final) | conformance/ | 0 | 217 passed, 0 failed |
| `npm run lint` | conformance/ | 0 each, three runs | Final: 56 files checked |
| `npm run typecheck` | conformance/ | 0 each, three runs | No errors |
| `npm run coverage` | conformance/ | 0 each, two runs | HTTP 217/796 (27.3%); WS 26/26 (100%), 23/24 (95.8%); MCP 88/88 (100%) |
| `CONFORMANCE_TARGET=node npm run compare` | conformance/ | 0, 0 | No differences from the baseline |
| `CONFORMANCE_TARGET=rust npm run compare` | conformance/ | 0, 0 | No differences from the baseline; vault-order flake did not recur |
| `cargo fmt --all --check` | rust/ | 0 | Clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | rust/ | 0 | Clean |
| `cargo test --workspace --no-fail-fast` | rust/ | 0 | 992 passed, 0 failed, 29 ignored; default parallelism |
| `cargo deny check` | rust/ | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm run catalog:check` | repository root | 0 | Catalog is current |
| `git diff --check` | repository root | 0 | Clean |

The comparison result is parity, not a claim that all reference assertions
pass. Each target's final index records 40 scenarios, 1,249 assertions:
1,232 passing, 17 pre-existing failures, zero unmatched provider requests.
`gateway-native` itself has 15 passing assertions, zero failures. The existing
failing scenario set is health, tools, experts, skills, messaging, channels,
gateway, expert-routing-flow and expert-registry-parity. Coverage numbers above
measure contract operations/messages/tools, not source statement coverage.

Logs (git-ignored): `conformance/runs/item76-qa-{node,rust}-{1,2}.log`
and `conformance/runs/item76-qa-cargo-test.log`; each records the actual command
exit status as `EXIT_CODE=0`. The registered QA tool set did not expose
`run_test_container`; commands ran through registered host `shell__run` /
`shell__run_background`. Existing dependencies required no installation.

### Baseline audit correction

`git diff --exit-code 82be8851^ 82be8851 -- conformance/baseline/0*.json
conformance/baseline/1[0-7]-*.json` exited 0: recordings 00–17 are unchanged.
Upstream #595 (`9c7e9823`) does change the codemode description, and recording
18 shows its section growing from 2,690 chars / 673 tokens to 3,021 / 756,
with derived prompt totals and canonical row/identity ordering changes.

However, the earlier handoff's attribution of all 18–39 drift to #595 is
incomplete: recording 35 also changes `GET /api/tasks?due=today` from HTTP 500
to 200 with an empty task list. This matches upstream #596 (`997690c7`),
merged by `e3c282ce`. This is a real reference behavior correction, not
normalization noise. QA did not re-record or alter the baseline.

### Scope and cleanup

Proxy table and `native-routes.json` are unchanged. No push, no GitHub action,
no edits to `src/`, `mcp-server/`, `web/` or the user's main Octipus checkout.
After all gates, `docker ps -a --filter label=octipus-conformance=1` is empty;
remaining `octipus-rust-test=1` containers were created before this QA run
(latest remaining creation: 2026-11-29 17:31 CET). Test-created containers
were removed by their harnesses. No arena container was touched.

### Item #76 follow-up: document content opaque to key rules — 2026-11-29

A QA regression showed that decoded Yjs content was still subject to the
generic key rules in `normalize`: a map entry `{ updatedAt: 1700000000000 }`
and `{ updatedAt: 1800000000000 }` both rendered as `<time>`, so a native
gateway that wrote a different value would have compared equal (false parity).
The same applied to keys such as `createdAt`, `token` and `id`, to JSON-looking
strings (re-parsed as `$json` and masked), and to awareness states.

`canonicalDocFrames` now marks each successfully decoded `state`, `update`,
`stateVector` and awareness result (in-process `WeakSet`, no change to the
recorded shape). `normalize` treats a marked object as user document data:
keys are sorted and string patterns still apply (uuid labels, path
replacements), but no key rule (time, redact, id, anchor, clock sections) and no
JSON-in-string parsing. Frame-level protocol keys (`savedAt`, `noteId`, …) keep
the normal rules. `{ undecodable }` wrappers are unchanged.

New tests in `conformance/test/doc-frames-edge.test.ts` ("decoded document
content is opaque to key rules"): two fail against `9d43dadf`'s
`normalize.ts` (Yjs map keys, awareness state keys); two guard the
unchanged behaviour (uuid labels inside content, frame-level time masking).

No baseline was re-recorded: recorded doc content holds only text, cursor
anchors (numbers) and a uuid user id, which normalise identically under both
rules, confirmed by the compares below.

| Command | Cwd | Exit | Result |
|---|---|---|---|
| `npm test` | conformance/ | 0 | 223 passed, 0 failed |
| `npm run lint` | conformance/ | 0 | Clean |
| `npm run typecheck` | conformance/ | 0 | No errors |
| `npm run coverage` | conformance/ | 0 | WS c2s 26/26, s2c 23/24 |
| `npm run compare` (Node) ×2 | conformance/ | 0, 0 | No differences from the baseline |
| `CONFORMANCE_TARGET=rust npm run compare` ×2 | conformance/ | 0, 0 | No differences from the baseline |
| `cargo fmt --all --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo deny check`, `cargo test --workspace --no-fail-fast` | rust/ | 0, 0, 0, 0 | 992 passed, 0 failed, 29 ignored; logs `conformance/runs/item76-opaque-*.log` |

Still not met for #76: WS s2c 23/24 (`remote.link`, item 3j-2 `e98d5184`,
needs a second Node install as federation host) and native `/gateway`, event
bus and replay buffer (item 3j-3 `1bcb2442`, depends on agent wiring, yrs
DocHub, rooms, voice and the federation visitor). Proxy table and
`native-routes.json` unchanged.

## Item #76 independent QA of document-content fixes — 2026-11-30

Verified HEAD `6b8c22e4` (including `9d43dadf` and the subsequent opaque-content
fix). Added six deterministic tests in
`conformance/test/doc-content-boundaries.test.ts`: nested scalar boundaries and
array order through both doc.update and doc.sync; own __proto__ properties and
ordinary object prototypes; multi-byte-length Unicode awareness and null removal;
the exemption's scope, repeatability and input immutability; and an observational
benchmark of the full canonicalWsFrames → normalize path. Each document is
isolated and destroyed; awareness fixtures use lib0's varuint encoder.

Baseline `npm test` exited 0 (223 passed, 0 failed). Initial added-test run
exited 1 (226 passed, 2 failed): `Error: Unexpected content type` came from
putting a constructor-bearing object into Yjs, and
`AssertionError [ERR_ASSERTION]` came from assuming canonical frame order
matched input order. Corrected the test fixtures: prototype-shaped JSON is
tested through awareness; assertions select frames by type.

The finalized six tests all fail against normalize.ts from `9d43dadf`
(negative-control child runner exit 1, 0 passed, 6 failed); current implementation
passes them. The probe used a disposable copy under conformance/ and removed it
in finally without replacing the implementation under review. Exact child command
and output are in `conformance/runs/item76-qa2-mutation.log`.

| Command | Cwd | Exit | Observed result |
|---|---|---|---|
| `npm test > runs/item76-qa2-test.log 2>&1` | conformance/ | 0 | 229 passed, 0 failed; full-path 1,000-frame benchmark 75.85 ms, no timing threshold |
| `npm run lint` | conformance/ | 0 | 57 files checked, no fixes |
| `npm run typecheck` | conformance/ | 0 | No errors |
| `npm run coverage` | conformance/ | 0 | HTTP 217/796; WS c2s 26/26, s2c 23/24; MCP 88/88; native-group ratchet green |
| `CONFORMANCE_TARGET=node npm run compare` ×2 | conformance/ | 0, 0 | 41 recordings, no differences from baseline each run |
| `CONFORMANCE_TARGET=rust npm run compare` ×2 | conformance/ | 0, 0 | 41 recordings, no differences from baseline each run |
| `cargo fmt --all --check` | rust/ | 0 | Clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | rust/ | 0 | Clean |
| `cargo deny check` | rust/ | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` | rust/ | 0 | 992 passed, 0 failed, 29 ignored (summed across 93 result summaries) |
| `git diff --check` | repository root | 0 | Clean |

Run logs: `conformance/runs/item76-qa2-{test,cargo-test,node-1,node-2,rust-1,rust-2}.log`.
No instrumented line/branch coverage or backend performance comparison is claimed.
Existing malformed-document and payload-type tests also passed in the full suite.

No new implementation failure was found by these tests. Item #76's acceptance
remains unmet: s2c `remote.link` is missing (3j-2, `e98d5184`), and
`/gateway`, event bus and replay buffer remain proxied (3j-3, `1bcb2442`).
These comparisons prove hybrid parity, not a native gateway implementation.
Preserve MOVE-WITH-gateway boundaries and the existing dependency order.

Proxy table, native-routes.json and baseline unchanged. No push, GitHub action,
or edits to src/, mcp-server/, web/ or the user's main Octipus checkout.
After gates, no octipus-conformance=1 containers remain. All remaining
octipus-rust-test=1 containers predate this stage (newest 2026-11-29 17:31 CET).
Harnesses removed this stage's containers; no arena container was touched.
Container inspection used the authorized shell because no dedicated container
listing integration was registered.

### Item #76 — `remote.link` coverage (3j-2 scope) delivered, stage 2026-11-30

This stage closed the WS coverage gap that kept item #76 at s2c 23/24. It did
the work of plan item 3j-2 (`e98d5184`) inside #76, because "24/24" is one of
#76's acceptance criteria. The native `/gateway` flip (3j-3, `1bcb2442`) is
still not done.

**What changed.**

- `conformance/src/run.ts`: `startStack(label, extraEnv, peer)`. `extraEnv`
  may now be a function of the backend port, so a peer can set `PUBLIC_URL`
  to its own origin. With `peer = true`, the stack always runs Node, whatever
  `CONFORMANCE_TARGET` is. It also gets its own work dir, database container
  and log (`backend-<label>-peer.log`), and it leaves the running stack's
  labelled containers alone. `peerReplace` holds the peer's per-run literals.
  The recorder adds them in front of the run's replacements.
- `conformance/src/remote-link-scenario.ts`, new scenario `remote-link`
  (`41-remote-link.json`, last). First it deletes vault-native's undecryptable
  `federation.identity` stand-in, so that joining can generate this install's
  real identity. It then starts a peer Node host (`FEDERATION_MODE=host`,
  `FEDERATION_LAN_CIDRS=127.0.0.1/32`). Outside the recording, the host's admin
  creates a space and an editor invite. The backend under test turns visiting
  on through `PUT /settings/batch` and joins with the federated link. A gateway
  socket then sends `remote.frame space.subscribe` and receives the wrapped
  `subscribed`. The host is then stopped. The socket receives `remote.event`
  `SERVER_SHUTDOWN`, followed by `remote.link { state: 'down' }`. Finally the
  socket closes and visiting goes off again, so no redial outlives the
  scenario.
- These values vary per run and are replaced:
  - the host origin and address;
  - the invite token;
  - the host instance id, plus its grouped fingerprint, 12-character badge and
    8-character prefix;
  - this install's 8-character label in the member handle.

  The host key is already masked as `<b64>`.
- `conformance/test/qa.test.ts`: `remote-link` is added to the conformance-owned
  scenario list. `conformance/README.md` describes the new scenario.

**Baseline.** `npm run baseline` exited 0. It added `41-remote-link.json` and
updated `index.json`. Recordings 00–40 are byte-identical to HEAD. A first
attempt was discarded. It was recorded across the UTC midnight boundary, and
the date-named trajectory file reset `jsonl_line` in recordings 26–40. Its join
also failed on the seeded identity row, which the scenario now deletes. The set
of scenarios that fail their assertions is unchanged from the committed
baseline.

**Gates (this stage).**

| Command | cwd | Exit | Result |
|---|---|---:|---|
| `npm test` | conformance/ | 0 | 229 passed, 0 failed |
| `npm run lint` | conformance/ | 0 | 58 files, no fixes |
| `npm run typecheck` | conformance/ | 0 | No errors |
| `npm run coverage` | conformance/ | 0 | HTTP 218/796; WS c2s 26/26, **s2c 24/24**; MCP 88/88 |
| `npm run compare` ×2 (Node) | conformance/ | 0, 0 | No differences from the baseline |
| `CONFORMANCE_TARGET=rust npm run compare` ×2 | conformance/ | 0, 0 | No differences from the baseline |
| `cargo fmt --all --check` | rust/ | 0 | Clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | rust/ | 0 | Clean |
| `cargo deny check` | rust/ | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast` | rust/ | 0 | 992 passed, 0 failed, 29 ignored (93 summaries) |

Run logs are under `conformance/runs/item76-rl-*.log`. No `octipus-conformance=1`
containers remain.

**Still open for #76.** `/gateway`, the event bus and the replay buffer are
still proxied to Node. The Rust compares prove hybrid parity, with the Rust
front proxying `/gateway`; they do not prove a native gateway. The flip stays
in 3j-3 (`1bcb2442`), which depends on these items, all still pending:

- the gateway wiring (`74afb27c`);
- 3i-5 (`29b45833`);
- 4e yrs (`e26b8cb8`);
- 4f-3 rooms (`8e0fd770`);
- 4d voice (`53a1d536`);
- the federation visitor.

The `remote-link` scenario now pins the visitor-side `remote.*` behaviour that
a native gateway must reproduce. Item 3j-2's scope is delivered here, so the
coordinator can close 3j-2 against this stage's evidence. The proxy table and
native-routes.json are unchanged.

## Item #76 independent QA: remote-link race and peer boundaries — 2026-11-30

Started on clean `rust-port` at `d50ec31e`. This stage adds seven deterministic
tests in `conformance/test/remote-link.test.ts` and fixes a conformance scenario
race found by the required independent comparisons.

### Finding and fix

**Medium: stopping after a federated space-subscription ACK races presence.**
Initial Node comparisons both exited 0. The first Rust comparison exited 0;
the second exited 1 with 27 differences, all in `41-remote-link.json`.
A wrapped `space.presence` event arrived between `subscribed` and
`SERVER_SHUTDOWN`. Its presence and peer-derived username badge depended on
whether the asynchronous room-presence fanout beat host shutdown. Reproduction
evidence: `conformance/runs/item76-rlqa-rust-2.log` and the preserved recording
`conformance/runs/item76-rlqa-presence-race.json`.

The scenario now sends the allowed `remote.frame ping`, checks the wrapped
`pong` and matching remote-space id, then stops the host and awaits link-down.
The visitor tracks link use for ping too (`visitor-ops.ts:649`), without joining
the room-presence resource. Shutdown and link-down remain recorded and compared.
The new recording/comparator tests require the wrapped pong, shutdown error,
matching space id, down state and visiting-off cleanup; injected missing-link,
wrong-space and changed-error recordings must fail comparison. No normalization
mask was added.

A full Node candidate recording was generated with
`npm run record -- runs/item76-rlqa-fixed-baseline` (exit 0). Only
`baseline/41-remote-link.json` was copied into the baseline. Recordings 00–40
and `index.json` were checked byte-for-byte unchanged. The only recording
delta is the forwarded ping, its pong acknowledgement and the test name; the
DB snapshot is unchanged. `conformance/README.md` documents the new probe.

This isolates remote-link coverage from successful federated subscription and
presence coverage. That positive subscription path needs its own deterministic
scenario. Added prerequisite item `f4f322f0-e04f-4f95-90f5-fec2bd7453b1` before
native flip `1bcb2442`, after checking existing plan items. It must await and
validate presence explicitly and normalize only identified peer identity
literals, without masking arbitrary remote events.

### Tests and evidence

The seven new tests cover overlapping peer literals, generic-host replacement
precedence, state/role/invalid-type changes, unrelated hosts, independent
normalization contexts, input immutability, duplicate and ordered remote events,
nested remote pong retention, recording integrity and directory comparison
rejection cases. Temporary comparison data uses `tmpdir()` and is removed in
`finally`. A 1,000-iteration normalization benchmark has no timing threshold.

| Command | cwd | Exit | Result |
|---|---|---:|---|
| `npm test` (initial baseline) | conformance/ | 0 | 229 passed, 0 failed |
| `npm run test` (new tests, before race fix) | conformance/ | 0 | 236 passed, 0 failed |
| `npm run test` (final) | conformance/ | 0 | 236 passed, 0 failed, 0 skipped |
| `npm run lint` (before and after fix) | conformance/ | 0, 0 | 59 files, no fixes |
| `npm run typecheck` (before and after fix) | conformance/ | 0, 0 | No errors |
| `npm run coverage` (before and after fix) | conformance/ | 0, 0 | HTTP 218/796; WS 26/26 c2s, 24/24 s2c; MCP 88/88 |
| `CONFORMANCE_TARGET=node npm run compare` ×2 (initial) | conformance/ | 0, 0 | Zero diff |
| `CONFORMANCE_TARGET=rust npm run compare` ×2 (initial) | conformance/ | 0, 1 | Second run reproduced presence race |
| `CONFORMANCE_TARGET=node npm run compare` ×2 (final) | conformance/ | 0, 0 | 42 recordings, zero diff each |
| `CONFORMANCE_TARGET=rust npm run compare` ×2 (final) | conformance/ | 0, 0 | 42 recordings, zero diff each |
| `cargo fmt --all --check` | rust/ | 0 | Clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | rust/ | 0 | Clean |
| `cargo deny check` | rust/ | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast` | rust/ | 0 | 992 passed, 0 failed, 29 ignored; summed 93 result summaries |

A preliminary Rust gate loop discarded stdout and did not retain per-command
statuses. It is not used as gate evidence; the four Rust commands above were
rerun with separate logs and explicit exit-status capture. Tests used registered
host `shell__run` / `shell__run_background`: `run_test_container` was not
available in tool discovery. Dependencies were already installed.

Final conformance stdout excerpt:

```text
ℹ tests 236
ℹ pass 236
ℹ fail 0
ℹ skipped 0
```

Contract coverage is operation/message/tool coverage, not line coverage; no
line-coverage percentage was collected. The 17 existing failing assertions in
nine reference scenarios remain recorded baseline behavior, with no unmatched
provider requests. Zero diff does not mean those assertions passed.
Remote-link itself passed 5/5 assertions in both targets.

The observational benchmark reported 42.22 ms for 1,000 peer normalizations.
Final live remote-ping/host-stop/link-down durations were Node 751/610 ms and
Rust-front 617/525 ms. These include host shutdown and concurrent gate load;
they are observations, not a native-gateway performance claim.

Logs are `conformance/runs/item76-rlqa-*.log`, with final conformance/comparison
logs prefixed `item76-rlqa-fixed-`. Rust status and aggregate evidence are in
`item76-rlqa-rust-status.log` and `item76-rlqa-cargo-test.log`.

### Acceptance, scope and cleanup

All three enumerated QA checks pass: WS 26/26 + 24/24; Node/Rust zero diff twice
each; four Rust gates exit 0. The original native gateway/event-bus/replay-buffer
criterion remains undelivered, so #76 must not be marked native or fully done.
`/gateway` remains proxied; `native-routes.json` and MOVE-WITH-gateway boundaries
are unchanged. These comparisons prove hybrid parity. Native flip remains
`3j-3 / 1bcb2442` after its dependencies and the new subscription test item.

No backend-reference, web, MCP-server or Rust implementation files changed.
No push, GitHub action or main-checkout operation occurred.
Cleanup verified zero conformance containers and zero stage-created Rust test
containers. The 31 remaining Rust-test-labelled containers were all created
before this stage (latest 2026-11-29 23:21 UTC); they were left untouched.
Evidence: `conformance/runs/item76-rlqa-cleanup.log`. Arena containers untouched.

## Item #77 (3c-5d): human-input field metadata and stop-event provenance — 2026-11-30

Closes the two source-review gaps item #72 QA tracked under
`9927d5b6-1cdb-498e-95cb-8a5e312b4f36`.

### Completed scope

- `StageSpec.human_fields: Vec<HumanField>` carries `StageTemplate.humanFields`
  (`key`, `label`, optional `options`). `Ask::Human` now carries what Node's
  `runHumanNode` hands the approval channel and the `human_input_required`
  event: the approval title `Pipeline "<title>" — <node>` with the
  "Answer with one line per field" block, the button `options` (only when a
  single field with non-empty options is the answer), and the `fields` form
  metadata.
- `PipelineManager::stop` takes `Option<&StopActor>` (`user_id`, `event`),
  mirroring Node's `stop(pipelineId, actor?: { userId, event })`. An explicit
  stop records `reason: explicit_user_stop`, the actor's user id and its event;
  a system stop keeps `pipeline_stop` / `system_or_unknown` / `pipeline_stop`.
- The walker differential (`rust/crates/octipus-agent/tests/pipeline_walk_parity.rs`
  with `pipeline-walk-peer.ts`) adds three scenarios: `human_choice` (one
  choice field), `human_form` (three fields: with options, without, with an
  empty option list) and `stop_actor` (explicit stop with event
  `chat_stop_command`). Every scenario now also compares each human question's
  title, question, options and fields (Node side: the `requestApproval` stub plus
  the emitted `human_input_required` event) and the persisted
  `metadata.interruption` (reason, actor, event, checkpoint; `at` by presence).
  The no-field case is covered by the existing `human_*` scenarios.

Observed in both backends: after a stop the aborted walk rewrites the
pipeline summary to the generic stopped text, so "stopped by user" does not
survive in `summary`; provenance survives in `metadata.interruption`. Not a
deviation (both agree).

### Remaining approval-adapter limitations

Rust still has no production approval adapter or gateway emission: nothing
maps `Ask::Human` to `requestApproval` (title, options, `kind: question`) or
publishes `pipeline_event` / `human_input_required` with `fields`; that stays
with the gateway integration and pipeline-route items. No caller passes a
`StopActor` yet; the pipeline stop route must pass the user id and its event
when it goes native. Node's `stop` also clears the resume watchdog and aborts
a replay in progress; those have no Rust counterpart yet (resume replay review
is not ported, see item #72 handoff). No template-to-`StageSpec` builder
exists in Rust yet; it must copy `humanFields` when added.

### Verification (exit codes)

- `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored`: 0
  (2 passed, all 26 scenarios Node = Rust)
- `cargo fmt --check` 0, `cargo clippy --workspace --all-targets --all-features -- -D warnings` 0,
  `cargo deny check` 0, `cargo test --workspace --no-fail-fast` 0 (992 passed,
  0 failed, 29 ignored)
- conformance `npm test` 0, `lint` 0, `typecheck` 0, `coverage` 0
  (HTTP 218/796, WS 26/26 + 24/24, MCP 88/88)

Proxy table and `native-routes.json` unchanged; pipeline routes remain proxied.
No frozen reference file (`src/`, `mcp-server/`, `web/`) changed. Logs:
`conformance/runs/item77-*.log`. All Rust-test containers this stage created were
removed; the remaining labelled ones predate the stage and were left untouched.
Arena containers untouched. No push or GitHub action.

## Parallel plan-item lanes (R1–R8, `parallel-pipeline-requirements.md`) — 2026-11-30

Branch `feature/parallel-pipeline-items` (based on `rust-port` `dba537d1`), not pushed. The walker can now run plan items in parallel lanes. No route uses the walker yet, so nothing changes at runtime until the pipeline routes go native.

### Completed scope

- **Lane data (R1).** New module `rust/crates/octipus-agent/src/pipeline_lanes.rs`. `LaneSpec` holds `dependsOn` (item ids), `touches` (paths, globs or named resources; absent means "touches everything") and `parallel` (`auto` | `serial`). It is stored in `pipelines.metadata.itemLanes[<item id>]`, because `plan_items` has no column for it and its schema belongs to the Node migrations. `parse_lane_spec` and `validate_depends` refuse a malformed field, an unknown id, a self-dependency and a cycle. Some resources always run alone (`ALWAYS_SERIAL`): `db-schema`, `schema-migrations`, `conformance-baseline`, `recorded-baseline`, `plan-document`, `src/db/migrations`, `conformance/baseline` and `docs/plans`. Each `touches` entry is normalized (`normalize`): `\` counts as `/`, and `.` components, duplicate and trailing slashes are dropped while `..` is folded. An absolute path or one that escapes the repository is refused by the plan tools and treated as "touches everything" when it is found in stored data. Globs use `*`, `?` and `[` as wildcards, and a glob stands for everything under its literal prefix. Overlap is tested on the normalized literal prefixes, including against the always-serial prefixes, which is conservative.
- **Plan tools (R1).** `plan__add_items` reads the three fields from each item object. A `dependsOn` entry may name an existing item by id or title, or another item of the same call by title. `plan__update_item` reads them from its arguments and changes only the fields given. An invalid value is reported as a tool error and nothing is written. Valid values are stored in the same transaction as the plan write. The handler schemas are unchanged, so the Node parity fixtures (`plan_parity`, conformance `08-tools`) still match.
- **When lanes run (R8).** Lanes need three things: the effect returns worktrees (`PipelineEffects::lanes()`), the limit is above 1, and an open item declares `touches`. An open item with a saved lane checkpoint also keeps the lane scheduler, at limit 1 too, so lowering `maxParallelItems` to 1 before a resume does not bypass that item's worktree and checkpoint; a fresh run at limit 1 with no lane state takes the serial walker. The limit is `metadata.maxParallelItems` (the user's value), else `StageSpec.max_parallel_items` (the template default), else 1. Otherwise the serial walker runs unchanged.
- **Scheduler (R2).** `PipelineManager::run_lanes` starts eligible items in ordinal order. An item is eligible when its dependencies are merged (or skipped), its `touches` do not overlap a running item, and no item that must run alone is involved. Starting also needs a free lane under the limit and room in the budget. An item that cannot start is recorded as `queued (<reason>)`, never failed. Agent slots are not checked at start. Each lane stage spawn takes its slot atomically in the effect, and `StageRun.keep_free_slots` (1 in a lane, 0 in the serial walker) tells the spawn to leave one slot free for interactive chat. A spawn the effect refuses returns `StageResult::AtCapacity`. The lane then waits `CAPACITY_BACKOFF` and runs the stage again from the walk state it started with, spending neither a lane step nor a node visit, and shows `queued (waiting for a free agent slot)`. The serial walker keeps its own retry unchanged. `PipelineEffects::free_agent_slots` was removed.
- **Worktrees (R3).** `GitLanes` creates one branch (`octipus-lane/<id8>`) and one worktree per item from the last green run-branch commit (`LaneCtx.green`: the tip when the lanes start, then the tip after each merge whose gates passed). A worktree never starts from a merge whose gates are still running. `StageRun.cwd` carries the worktree path to every stage of that item. The worktree is removed after a merge, a requeue, a failure or a skip, on every exit path including a lane error. It is kept while the lane is blocked on a decision or halted. The orphan sweep (`GitLanes::reap`) runs when the lanes start and keeps worktrees whose item has a lane checkpoint.
- **Merge lane (R4).** Merges go one at a time through a `tokio::sync::Mutex`. The post-merge gates (`PipelineEffects::post_merge_gates`) run on the merged tree under the heavy-gate semaphore, sized by `metadata.heavyGateLimit` (default 1). The same semaphore reaches every lane stage as `StageRun.heavy_gate`, and the effect holds a permit while it runs a heavy command such as a full workspace test run. If the merge conflicts, it is aborted. After a merge, every exit except green gates resets the run branch to the last green commit: a red gate, a lane error and a skip during the gates. If that reset fails, the scheduler halt is latched before the merge lock is released and the run is set `failed`. Under the merge lock, before it merges, a lane rechecks its item status, cancellation, the scheduler halt, a pending pause request and the pipeline status (`paused`, `stopped`, `failed`). If any of them stops the run, the lane ends `halted` without merging and keeps its worktree and checkpoint. In both cases the item goes back to `pending` with `itemLanes[id].parallel = "serial"`, and its next first-stage prompt carries the failure as QA feedback. The history records that the `touches` declaration was wrong. An item becomes `done` only after its merge is green.
- **Lane isolation (R5).** The following affect only their own lane: a QA escalation (an abort or an unanswered escalation fails only that item), a `human` node in the loop body, a `requiresApproval` sign-off, a stage failure, a refused spawn and a lane error (a database or git failure inside the lane). A lane never returns an error to the scheduler. If the scheduler itself fails, it stops the other lanes at their next stage boundary and waits for them before it returns the error. A failed item is marked `failed`, and the run fails only once no other lane can continue. The whole run pauses only on a user pause request, an explicit "Stop Pipeline" answer, at the budget gate, or when nothing runs and nothing can start (for example, every remaining item waits on a decision or on a failed dependency). A pause request stops the lanes at their next stage boundary. Answering a question or approval in a lane leaves the run status alone.
- **Approvals in lanes.** A body stage whose `pipeline_nodes.requires_approval` is set gets the serial walker's sign-off gate in its lane (`approve_step(…, lane = true)`): auto-approval for `autoApproveUnattended` when unattended, Skip routes past the stage, and "Stop Pipeline" pauses the run. An unanswered approval (timed out or expired) blocks only that lane.
- **Lane checkpoints and decisions.** At each stage boundary a lane saves its walk state in `metadata.lanes[<item id>].checkpoint`. When the body is finished, the checkpoint is saved at the loop head, so a lane halted while it waits for the merge lane resumes straight into the merge without running its body again. An unanswered question or approval records `metadata.lanes[<item id>].decision` (`kind`, `nodeKey`, `node`, `attemptId`) and `blocked`. The item returns to `pending` and keeps its worktree and checkpoint, and the other lanes continue. When nothing else can progress, the run pauses with "Plan-item lanes wait on decisions: …". On resume, the item continues from its saved stage in its saved worktree, so only the decision is asked again. Halted lanes (pause, stop or a scheduler error) resume the same way. Items left `running` by an interrupted run go back to `pending` when the lanes start. A missing worktree starts the item again from the first body stage.
- **Skips.** A lane reads its item's status before each stage, before its merge and after the gates (both under the merge lock), and again when its result is recorded. A skipped item stops, is not merged, and its worktree is removed (`skipped` in `laneHistory`).
- **Budget (R6).** The forecast per item is the average of `tokensByItem` over finished items. Each running item reserves `max(0, forecast − its spend)`. A new lane starts only if `spent + reserved + forecast ≤ pool`. `metadata.laneBudget` shows the pool, spent, reserved, forecast per item, spend per lane, spend per hour, the lane count and the limit. The pool, `maxParallelItems` and `heavyGateLimit` are read again on every scheduler pass (at most every `LANE_TICK`, 1 s), so changing them needs no pause. When the limit is lowered, running items finish and no new item starts.
- **Visibility (R7).** `metadata.lanes[<item id>]` holds each item's title, stage, worktree, queue reason, merge state (`working`, `queued`, `merging`, `gating`, `merged`, `requeued`, `failed`, `skipped`), evidence, `checkpoint`, `blocked` and `decision`. `metadata.laneHistory` records every scheduling decision: `started`, `queued` (with its reason, written when the reason changes), `merged`, `requeued_serially`, `failed`, `blocked`, `halted` and `skipped`.
- **Counters.** Visits and tokens on `pipeline_nodes`, and `tokensByItem`, are now incremented in SQL, so concurrent lanes do not overwrite each other. The serial result is the same.

### Tests

`rust/crates/octipus-agent/tests/pipeline_lanes.rs` uses a throwaway Postgres (Docker, removed on drop), real git repositories in a temporary directory and scripted stages:

| Test | Requirement | Asserts |
|---|---|---|
| `r1_depends_on_and_touches_order_lanes` | R1 | B (depends on A) and C (overlaps A) are queued with their reasons and start only after A merged; B and C then run together (lane peak 2) |
| `r2_three_lanes_for_five_items_in_ordinal_order` | R2 | `maxParallelItems=3` with five items: starts in ordinal order, lane peak 3, the fourth starts after the first merge, a refused spawn waits and nothing fails |
| `r3_each_lane_sees_only_its_own_worktree` | R3 | during Testing each lane sees only its own file; both files are on the run branch afterwards; no worktree is left; an orphan worktree is reaped |
| `r4_conflicting_merge_is_requeued_serially_and_finishes_green` | R4 | the second append to one file conflicts, is requeued serially with `merge conflict` evidence in its next prompt, and merges green; the file reads `base\nA\nB\n` |
| `r5_a_decision_blocks_only_its_lane` | R5 | B and C merge while A waits on its question; the run stays `running`; after the answer A merges; each item is asked once |
| `r6_budget_reserves_running_items` | R6 | a pool that fits two more items starts exactly two; the third waits for budget and starts after a merge; `laneBudget` fields are present |
| `r8_default_limit_and_missing_touches_stay_serial` | R8 | with the default limit, or with no `touches`, items run one at a time with no lane metadata |
| `approval_required_stage_is_signed_off_per_lane` | R5 | a `requiresApproval` body stage is signed off once per lane; "Skip" skips that stage for that item only |
| `expired_decision_resumes_only_its_lane_from_its_stage` | R5, R8 | A's question expires; B and C merge; the run pauses on the decision with A's worktree, checkpoint and decision kept; `maxParallelItems` is lowered to 1; resume asks A again and continues from the question in its kept worktree (each item's Implement runs once, A's change is merged) |
| `capacity_waits_spend_nothing_and_keep_a_slot_free` | R2 | every spawn is refused for 2.5 s, then a cap of 3 allows two lane workers; the run completes without pausing, Implement and QA have exactly 3 visits, and at most 2 workers run at once |
| `red_post_merge_gate_rolls_back_and_new_lanes_start_green` | R3, R4 | a lane opened while R's merge is being gated starts without R's change; the red merge is rolled back (3 merge commits in the end) and R is redone and merged |
| `skip_during_work_stops_the_lane_without_merging` | R5 | an item skipped during Implement runs no QA, is not merged, stays `skipped`, and its worktree is removed; the other item merges |
| `pause_while_queued_for_merge_keeps_the_lane_for_resume` | R4, R5 | B waits for the merge lane while A's post-merge gates run and the user pauses; A merges green, B does not merge and keeps its worktree and checkpoint; resume merges B without running its body again |
| `failed_rollback_stops_queued_merges` | R4 | A's gate is red and the rollback fails (read-only directory) while B waits for the merge lane; the run fails and B is not merged |
| `unapproved_plan_starts_no_lane_until_signed_off_on_resume` | R5, known issue #30 | the plan sign-off expires on the first run and the first resume; neither starts a lane or runs a body; the resume that gets the sign-off runs both items in lanes (lane peak 2). Reverting the head gate to `visits == 1` fails it |
| `lane_error_and_qa_abort_do_not_stop_sibling_lanes` | R5 | an injected database error in one lane and a QA escalation without an answer in another fail only their own items; the other two merge; no worktree is left |

Unit tests in `pipeline_lanes.rs` cover overlap, wait reasons and lane-spec parsing and validation. `octipus-tools/tests/plan_parity.rs::r1_plan_tools_accept_and_validate_lane_fields` covers the tool side. A mutation check passed and was reverted: removing the overlap check fails r1, and removing the lane limit fails r2. After the review fixes, each of these mutations was applied alone, failed its test, and was reverted: removing the lane approval gate, removing the worktree for blocked lanes, counting capacity retries as steps, spawning with `keep_free_slots = 0`, basing worktrees on `HEAD`, removing the per-stage skip check, returning lane errors to the scheduler, escalating QA failures as in the serial walker, and dropping path normalization. For the re-review findings, each of these mutations was applied alone, failed its tests, and was reverted: removing the halt recheck under the merge lock fails `pause_while_queued_for_merge_keeps_the_lane_for_resume` and `failed_rollback_stops_queued_merges`, and ignoring lane checkpoints at limit 1 fails `expired_decision_resumes_only_its_lane_from_its_stage`.

### Verification (cwd `rust/`, revision `89339865`)

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (default parallelism) | 0 | 1003 passed, 0 failed, 29 ignored |
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored` | 0 | 2 passed; all 26 Node/Rust scenarios equal; the test file is unchanged |

After the review fixes (cwd `rust/`, revision `0f6bcd74`):

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (default parallelism) | 0 | 1010 passed, 0 failed, 29 ignored; the lane suite has 13 tests |
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored` | 0 | 2 passed; the test file is unchanged |

After the re-review fixes N1 and N2 (cwd `rust/`):

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` (default parallelism) | 0 | 1012 passed, 0 failed, 29 ignored; the lane suite has 15 tests |
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored` | 0 | 2 passed; the test file is unchanged |

To run the Node peers, the worktree needed `npm ci --ignore-scripts` at the root and `npm run build` in `mcp-server/`. Without the `mcp-server` build, `cli_agent_parity` and `cli_agent_worker_parity` fail with "CLI tool bridge is not built". This is an environment requirement, not a code failure. Conformance gates were not run; no route, `native-routes.json` entry or frozen reference file changed.

### Deviations and gaps (open)

- **Storage.** Lane data, lane state and history live in `pipelines.metadata` (`itemLanes`, `lanes`, `laneBudget`, `laneHistory`), not in `plan_items` columns or `run_events`.
- **Not ported or not wired:**
  - `update_pipeline_items` (the Node root-runner tool) has no Rust counterpart.
  - The plan tool schemas and descriptions do not mention the new fields, because the Node fixtures pin them. The planner prompt is not changed.
  - No route sets `maxParallelItems` or `heavyGateLimit`, and the pipeline view has no override controls for them.
  - The work-plan projection does not show lanes (it is not wired to the walker at all yet).
  - No production effect returns `GitLanes` or post-merge gates, or honours `keep_free_slots` and `heavy_gate`, yet.
- **Resume.** A decision that expired is asked again only when the run is resumed. No approval id is carried through `PipelineEffects::ask`, so `decision` records the node and attempt instead. The green commit is not persisted. A crash between a merge and its gates leaves that merge on the tip.
- **Capacity waits.** The test proves that a refused spawn spends no step or visit. It does not run more than 500 refusals, because that would take more than 250 s at `CAPACITY_BACKOFF`.
- **Shared node rows.** `pipeline_nodes` status, input and output show the latest lane's visit. The per-item truth is in `metadata.lanes`.
- **Heavy gates.** A stage's heavy commands are limited only if the effect acquires `StageRun.heavy_gate`. No production effect exists yet.
- **Failure semantics.** A lane whose audit repairs are exhausted, which has no route left, or whose QA escalation is aborted or not answered, fails its item instead of stopping the run at once. The run ends `failed` once nothing else can progress.
- **Provider limits.** Provider rate-limit backoff per lane is not modelled; it belongs to the stage effect.

## Item #77 independent QA — 2026-11-30

Test-only QA of `dba537d1`, on `rust-port`. The existing ignored walker
integration target first passed unchanged (2 tests, 26 differential scenarios).
Expanded `pipeline_walk_parity.rs` with two unit tests for the `HumanField`
wire shape and malformed inputs, and eight additional differential scenarios:
one text field with absent options, empty options, one Unicode option, explicit
empty fields, a choice timeout followed by resume, a rejected choice, an
explicit actor stop followed by resume, and empty actor/event strings.

The expanded target passed (4 tests, 34 Node/Rust scenarios). Assertions also
pin the interruption checkpoint and confirm resume retains the complete human
question metadata and explicit-stop provenance. Each integration test uses its
own throwaway migrated Postgres; no live database is used. No runtime changes
were needed.

Approval-adapter limitations remain as documented above: no production mapping
of `Ask::Human` to approvals/gateway events, no native stop-route actor caller,
no template-to-`StageSpec` builder, and no Rust watchdog/replay cancellation
counterpart. These tests prove the walker boundary, not that future adapters
are wired. Pipeline routes remain proxied; `native-routes.json` and the proxy
table are unchanged. Frozen `src/`, `mcp-server/`, and `web/` are unchanged.

Verification performed from `rust/` unless noted:

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored` (baseline) | 0 | 2 passed, 26 scenarios |
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --include-ignored` | 0 | 4 passed, 34 scenarios, 48.42 s |
| `cargo fmt --all --check` | 0 | No differences |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | 0 | No warnings |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| conformance `npm test` | 0 | 236 passed, 0 failed |
| conformance `npm run lint` | 0 | 59 files checked |
| conformance `npm run typecheck` | 0 | No errors |
| conformance `npm run coverage` | 0 | HTTP 218/796 (27.4%), WS 26/26 + 24/24, MCP 88/88 |

Coverage above measures contract operations, not Rust line coverage. Conformance
also ran its existing observational benchmarks without timing thresholds. No
production approval-flow performance claim is made. npm emitted its existing
`Unknown env config "store-dir"` warning; Node emitted its localStorage
experimental warning. Negative-case conformance fixtures printed expected
failure messages while their assertions passed.

Full workspace gate: `cargo test --workspace --no-fail-fast` exited 0, with
994 passed, 0 failed and 29 ignored across 93 test/doc-test targets. Evidence:
`conformance/runs/item77-qa-cargo-test.log` and its `.exit` sidecar. The ignored
walker integrations were run separately by the command in the table above.
Cleanup verified only the 31 pre-existing Rust-test-labelled containers remain
(latest creation 2026-11-30 00:21 CET, before this stage); all containers this
stage created were removed by their test fixtures. Arena containers untouched.
No push, GitHub operation, or main-checkout change occurred.

## Item #78: foreach plan approval after a timeout and resume — 2026-11-30

### Finding

Node's `runForeachNode` (`src/core/agent/pipeline-manager.ts:4044`, `:4049`)
asks for plan sign-off only when the loop head's `visits === 1`. A resume
re-enters the head at visit 2, so after an unanswered ("Nobody answered the
plan approval in time. Resume the pipeline to be asked again.") or rejected
("Plan rejected by user.") plan approval, the resume runs every item body
without asking and never records an approval. The Rust walker had ported the
same check. Recorded as known issue #30.

### Change

- `rust/crates/octipus-agent/src/pipeline_walk.rs` `run_foreach`: plan sign-off
  is gated on the loop head's `approved_at`, read from the database (the walker
  caches node rows for the whole walk), instead of its visit count. Automatic
  approval for unattended runs uses the same gate.
- `rust/crates/octipus-agent/tests/pipeline-walk-peer.ts` and
  `pipeline_walk_parity.rs`: both backends now record a snapshot after the first
  run and after each resume (pipeline status, summary head, question and worker
  call counts, node visits and status, plan-item status). Five new scenarios:
  `plan_wait_resume`, `plan_wait_twice`, `plan_wait_then_reject`,
  `plan_reject_resume`, `plan_wait_resume_unanswered`.

### Deliberate deviation (known issue #30)

The five scenarios must equal Node up to the first pause (snapshot 0). After
the resume Rust asks again: an unanswered or rejected answer pauses the run
again with no item body started and no approval recorded; an approval records
`approved_by` and runs the items. The test also asserts Node's defective trace
(one question, run completed, no approval recorded), so a future upstream fix
fails the test and forces a re-baseline. All other 34 walker scenarios still
compare in full. Node reference unchanged; no upstream patch written.

Superseded on 2026-11-30: Node is fixed by upstream #611 (`c3a1f4c8`), merged
into `rust-port` with `472a4e8d`. The five scenarios compare in full; see
"Upstream pull #611–#615" below.

### Verification (exit codes)

| Command | Exit | Result |
|---|---:|---|
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored` | 0 | 2 passed, 39 scenarios |
| `cargo fmt --all --check` | 0 | No differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | No warnings |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast` | 0 | 994 passed, 0 failed, 29 ignored, 93 targets |

Conformance gates were not rerun: `conformance/` is unchanged by this item.
Containers: the parity fixtures removed their own; the 31 pre-existing
Rust-test-labelled containers (newest 2026-11-30 00:21 CET) are untouched.

## Item #77 follow-up QA: lane metadata boundary — 2026-11-30

Test-only verification at `6631bb8b`, preserving the later #78 changes and
D1–D5. Added complete `Ask::Human` payload capture and one lane integration
regression in `tests/pipeline_lanes.rs`: no fields, single Unicode-labelled
choice, multiple fields with absent/empty options; lane A times out while B
finishes, then resume repeats A's exact payload without rerunning Implement.
No runtime changes. Existing serial metadata and stop provenance parity passed
(2 ignored integration tests; 39 scenarios, including #78's five explicit
known-issue-#30 deviations). No new deviations found.

All required gates exit 0: fmt, pedantic workspace clippy, deny, full workspace
tests (1016 passed, 0 failed, 29 ignored), conformance test (236 passed), lint,
typecheck and coverage. HTTP coverage remains 218/796 (27.4%); WS 26/26 +
24/24; MCP 88/88. Full command evidence, wrapper-timeout recovery, benchmark
limits and cleanup: `rust/QA-item77-lanes.md`. Cargo's saved exit sidecar is 0;
the wrapper's 300000 ms timeout did not indicate a failed test process.

Proxy table and native-route registry unchanged; pipeline routes still proxied.
Approval-adapter, native stop caller, template builder, gateway emission and
watchdog/replay cancellation limitations remain as above. No production
approval-wiring or load-performance claim. Pre/post Docker inventories match
(33 pre-existing labelled containers); all containers created here removed.
No push, GitHub operation, or change to frozen reference directories.

## Item #79 (3j-2) — `remote.link` coverage verified, stage 2026-11-30

The scope of 3j-2 was delivered under item #76 (`d50ec31e`, `fcdd0c0c`): the
`remote-link` scenario (`conformance/src/remote-link-scenario.ts`, recording
`41-remote-link.json`, run last) starts a second Node install as federation
host and records `remote.link { state: 'down' }` from real gateway traffic.
This stage made no code change; it re-verified the acceptance criteria on
`564604c4`.

- Coverage: `npm run coverage` exit 0 — HTTP 218/796, WS c2s 26/26, WS s2c
  24/24, MCP 88/88. `remote.link` is covered by recorded traffic: the baseline
  recording contains the frame and no scenario declares a `ws:remote.link`
  covers claim.
- `CONFORMANCE_TARGET=node npm run compare` ×2: exit 0, 0 (zero diff).
- `CONFORMANCE_TARGET=rust npm run compare` ×2: exit 0, 0 (zero diff).
- conformance/: `npm test` exit 0 (236 passed), `npm run lint` exit 0,
  `npm run typecheck` exit 0.
- rust/: `cargo fmt --all --check` 0, `cargo clippy --all-targets
  --all-features -- -D warnings` 0, `cargo deny check` 0,
  `cargo test --workspace --no-fail-fast` 0 (1016 passed, 0 failed, 29 ignored).
- Containers: none created by this stage remain (docker name list identical
  before and after). Older `octipus-rust-db-test-*` containers from earlier
  stages (4–12 h old) are still present; they were not created here.

Proxy table unchanged. No new deviations.

## Upstream pull #611–#615 into `rust-port` — 2026-11-30

Merged upstream `main` through `ac3fa09a` (`472a4e8d`): #611 plan sign-off on
resume (known issue #30), #612 MCP agent-message receipts, #613 pipeline lanes
use the run's `repoPath` (known issue #32), #615 WorkspaceFS treats a backslash
as a POSIX filename character (known issue #33), plus the dependency bumps
#606–#610 and #614. The only conflict, `CHANGELOG.md`, keeps both sides.

### Re-baselines

- `walker_matches_node`: the five known-issue-#30 scenarios (`plan_wait_resume`,
  `plan_wait_twice`, `plan_wait_then_reject`, `plan_reject_resume`,
  `plan_wait_resume_unanswered`) are no longer deviations. Node now asks again
  on resume, so all 39 scenarios compare in full; the assertions on Node's
  defective trace are removed. The deliberate deviation recorded under item #78
  is closed.
- `conformance/baseline/26-mcp-tools.json`, entry `mcp[84]`
  (`octipus_send_agent_message` to an unknown agent): #612 changed Node from a
  `-32602 Invalid tools/call result` protocol error to the tool result
  `Failed to message agent: Agent not found` with `isError: true`. The Rust
  target already produced the new result, so both compares showed the same
  three differences against the stale baseline. Only this entry was replaced,
  copied from the Node recording; no other recording changed.
- `docs/plans/octipus-known-issues.md`: #30, #32 and #33 now say fixed in Node.

### Verification (exit codes)

| Command | Dir | Exit | Result |
|---|---|---:|---|
| `npm run test:reference` | root | 0 | 1237 files passed, 23 skipped; 15200 tests passed, 250 skipped |
| `npx vitest run src/security/workspace-fs.test.ts` | root | 0 | 50 passed |
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored walker_matches_node` | rust/ | 0 | 1 passed (39 scenarios, full compare) |
| `CONFORMANCE_TARGET=node npm run compare` ×2 (before baseline fix) | conformance/ | 1, 1 | only `26-mcp-tools` `mcp[84]` (#612) |
| `CONFORMANCE_TARGET=rust npm run compare` (before baseline fix) | conformance/ | 1 | same three differences |
| `CONFORMANCE_TARGET=node npm run compare` ×2 | conformance/ | 0, 0 | 42 recordings, zero diff |
| `CONFORMANCE_TARGET=rust npm run compare` ×2 | conformance/ | 0, 0 | 42 recordings, zero diff |
| `npm test` / `lint` / `typecheck` / `coverage` | conformance/ | 0 / 0 / 0 / 0 | 253 + 14 passed; HTTP 218/797, WS 26/26 + 24/24, MCP 88/88 |
| `cargo fmt --all --check` | rust/ | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | rust/ | 0 | |
| `cargo deny check` | rust/ | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast` | rust/ | 0 | 1024 passed, 0 failed, 29 ignored, 94 targets |

The HTTP operation count rose from 796 to 797 with the merge; the uncovered
operation is not in a native group (coverage gate exit 0). Proxy table and
native-route registry unchanged. No new deviations. No push, no GitHub
action. Containers created by the parity and conformance runs were removed by
their fixtures.

## Item #30 (R1 61804377): accepted conformance deviations — 2026-12-17

Coordinator decision, 17 Dec 2026 20:30 UTC: Node bugs are fixed in Rust and
are not reproduced, and Node is deleted in 6ab. The three differences the
final Rust differential run `20261217T200912Z-2092838-26468` still shows
against the Node baseline are accepted deliberate deviations. They are the
reviewed list that section 1 point 2 refers to and that
`conformance/README.md` means by "accepted deviation recorded in the plan".

| Id | Recordings | Node (baseline) | Rust | Pinned by | `octipus-known-issues.md` |
|---|---|---|---|---|---|
| D-R1-1 | `46-documents-native` `$.http[10]`, `$.http[11]` | Raw document download returns a `{path, size}` object, not the file | File bytes | `chunk_d_native.rs::chunk_d_routes_stay_native` | entry 78 |
| D-R1-2 | `44-channels-native`, `45-mcp-native`, `46-documents-native` `$.db.audit_log` row status and digest | Audit row records 200 for the unconfigured Teams callback's 503 | Audit row records 503 | `chunk_d_native.rs::unconfigured_teams_callback_audits_the_status_it_sends` | entry 79 |
| D-R1-3 | `48-models-recording` to `58-health-native` `$.db.capabilities` digest (rows listed in 48) | `mcp` capability path `<repo>/mcp-server/dist/index.js` | Path of the native `octipus-mcp` executable | `capabilities::tests::mcp_capability_records_the_native_executable_path` | entry 79 |

These three explain all 14 differing recordings of that run. Per-recording
mapping and the capability digest check are in `docs/handoffs/61804377.md`.
The committed baseline and the Node reference are unchanged. No compare
normalisation rule hides the differences, so a strict compare keeps
reporting them. The local reference patch that would have changed Node was
deleted unapplied.

D-R1-4 (recorded in the R1 QA follow-up) is outside the recordings: channel
unbind decodes `externalId` once, and Node decodes it a second time
(`channel-bindings.ts:80`). It is pinned by
`tests/r1_channel_unbind.rs::unbind_decodes_the_external_id_once` and is
`octipus-known-issues.md` entry 80. No recording uses a `%` escape, so it adds
no compare difference.

## Final summary and handoff (item bba0f02f) — 2026-12-21

This section closes pipeline `1b1a42d5`. It reports only results that a command produced, either in this stage or in a named earlier gate record. Where a result comes from an earlier commit, the commit and run are named. Nothing was pushed, and no GitHub issue or pull request was opened, commented on or merged during this item.

### State of `rust-port`

- Tree checked: lane `octipus/lane-bba0f02f-e5f57d50` at `1f091ebd` (the merge of the context-hooks lane `cbd396e1` into `rust-port`).
- Plan state at the start of this item (`plan__list_items`): 254 items done, 142 skipped, 1 running (this item). No item is pending or blocked. Most skipped items were superseded or merged into later items such as R1 `61804377`, KI-C `ad09077b` and 6ab `2e2e9836`/`b5fb2e55`. The user skipped the marketplace item `32681921`.
- Decisions D1–D5 are unchanged. D6 (WASM components under wasmtime), D7 (soak on a dump of the local database), D11 (nextest and the gate-run supervisor), D13 and D14 (no Node at runtime) were recorded by their items. On 18 Dec 2026 the user decided that Windows is supported only through WSL2 or Docker. On 20 Dec 2026 the user decided that functional parity is the bar: harmless deviations are accepted when they are documented.

### Definition of done (§1)

| Requirement | Result | Evidence |
|---|---|---|
| Backend in Rust, no Node proxy | Met | `9b8242fb` deleted `proxy.rs`, `OCTIPUS_UPSTREAM_URL`, the upstream health probe and the upstream metric. `GET /health` answers `{"status":"ok"}`. |
| MCP server in Rust | Met | `mcp-server/` is deleted. `octipus-mcp` serves all 88 tools (`npm run coverage`: MCP 88/88). |
| Plugins in Rust | Met, with the marketplace skipped by the user | All 82 plugin ops are native (P3r, `e4b3812a`). Per D6 the plugin runtime is WASM under wasmtime. Marketplace item `32681921` was skipped. |
| No TS/JS dependency in the backend | Met for the build and the runtime | See the Node-dependency check below. |
| web/ and the TUIs unchanged | Met in behaviour, not in source | The clients were changed where they imported backend code. `067f9363` (backend deletion) touched 21 `web/` files: each changed one import, for example `web/lib/gateway.ts` now imports the protocol types from `src/shared/gateway-protocol` instead of `src/core/gateway/protocol`. The same commit changed 25 TUI and `bin/` files: `tui-pi` push-to-talk now calls `POST /api/voice/transcribe` and `/api/voice/speak` (`src/tui-pi/voice.ts`), and `tui-editor` reads `GET /api/mcp/servers` instead of loading the in-process backend. Upstream dependency bumps and merged upstream features also changed `web/` (`git diff --stat 9480b9ad 1f091ebd -- web src/tui-* src/client src/modules src/shared`: 120 files). The full-stack web E2E (83 passed, see below) is the evidence that the UI behaves as before. `src/` keeps only `client`, `modules`, `shared`, `tui-*` and `test-helpers` (321 files). This is the client closure that D3 keeps. `src/db` is gone. |
| Migrations as plain SQL in Rust (Phase 7) | Met | `f14052fd` moved them to `rust/crates/octipus-db/migrations/` (214 SQL files, the last one `0213_parallel_plan_items.sql`). `764f992b` checks Node-era upgrades against the Rust-owned suffix. |

### Node-dependency check (this stage, at `1f091ebd`)

- `grep -rn -E 'Command::new\("(node|npm|npx|tsx)"\)' crates --include='*.rs'` from `rust/` returns one hit, `crates/octipus-models/src/js.rs:421`. That hit is inside `#[cfg(test)] mod tests` (line 298), where a float-formatting parity test compares against Node. It is not production code.
- `cargo tree -e normal --prefix none -p octipus | grep -icE '^(node|napi|deno|v8)[ -]'` prints 0.
- `rust/Dockerfile` uses Node only in the `web` build stage (`FROM node:24.22.1-bookworm AS web`) to build the web bundle. The runtime stage is `debian:bookworm-slim`. The last image check found no `node`, no `npm` and no `node_modules` in the image: `install-fresh.sh` at `4f4df4ef`, run `20261219T032655Z-1674687-8531`, exit 0, recorded in `docs/handoffs/b5fb2e55.md`. Not rerun here. `rust/Dockerfile` changed after that run (`f14052fd`, migrations moved), so this image check is historical.
- Node remains only as the frozen conformance reference (`conformance/node-reference/`). It runs only in tests.

### Proxy table, final state

There is no proxy. `rust/crates/octipus-api/native-routes.json` lists 88 groups and 823 routes, all served by Rust. No route is forwarded and no request is handed over to Node. Paths that Rust does not serve answer 503 (`front.rs`, `native.rs` tests). The cron topic owner defaults to the Rust process, and the retired value `node` is rejected.

### Gate record reused (D11)

The latest full gate ran at `2e0edf92` (`docs/handoffs/cbd396e1.md`, "Gate record (after the LiteLLM fix)"). `git diff --stat 2e0edf92 1f091ebd` touches only `docs/handoffs/cbd396e1.md` and `docs/plans/octipus-known-issues.md`, so that record still covers the product code. It reported:

| Command | Exit | Counts |
|---|---:|---|
| `cargo fmt --all --check` | 0 | Clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | Advisories, bans, licenses and sources OK |
| `scripts/gate-run.sh start` (`cargo nextest run --workspace --no-fail-fast`, run `20261221T015017Z-15771-31800`) | 0 | 3,379 passed, 0 failed, 47 skipped; `cleanup=ok` |
| `npm test` (conformance) | 0 | 524 passed, 0 failed |
| `npm run lint` (conformance) | 0 | 121 files |
| `npm run typecheck` (conformance) | 0 | |
| `npm run coverage` (conformance) | 0 | HTTP 797/797, WS 26/26 c2s and 24/24 s2c, MCP 88/88 |

This stage reran the following from `rust/` at `1f091ebd`: `cargo fmt --all --check` (exit 0), `cargo deny check` (exit 0, `advisories ok, bans ok, licenses ok, sources ok`) and `cargo clippy --all-targets --all-features -- -D warnings` (exit 0). This stage did not rerun the full workspace suite or the conformance suite.

### Coverage

`npm run coverage`: HTTP 797/797 operations, WS 26/26 client-to-server and 24/24 server-to-client messages, MCP 88/88 tools (the 2e0edf92 record above). The plan's request listed 796 HTTP operations. The contract now has 797 because of the model-list alias (`e171cceb`).

### Differential conformance and full-stack E2E on the final tree

Address Review of this item reran both compares and the full-stack E2E on the product tree of `1f091ebd`. The lane was prepared with `bash conformance/scripts/lane-setup.sh` (exit 0, frozen Node reference built) and `npm ci` in `web/` (exit 0). The three commands ran in order under one supervisor, `rust/scripts/gate-run.sh start` run `20261221T022632Z-627177-20450` (`state=success`, `cleanup=ok`). The `compare` script built the release binaries `octipus` and `octipus-mcp` itself. Each command's exit code was printed to the run log:

| Cwd | Command | Exit | Result |
|---|---|---:|---|
| `conformance/` | `CONFORMANCE_TARGET=rust npm run compare` | 1 | `59 recording(s) differ from the baseline`. Every delta is attributed below. |
| `conformance/` | `CONFORMANCE_TARGET=node npm run compare` | 0 | `No differences from the baseline` (59/59) |
| `conformance/` | `BACKEND=rust npm run fullstack -- --workers=2 --timeout=90000 --reporter=dot` | 0 | `83 passed (35.5s)`. The API was real and the model provider was fake. |

The Rust deltas were grouped by JSON path, with uuid labels and array indices stripped. Every path matches the attribution table of the KI-C item (`docs/handoffs/ad09077b.md`, "Rust compare: every delta"), which extends the b5fb2e55 list:

| Recording | Delta in this run | Owner |
|---|---|---|
| `00`–`58` | `$.db.capabilities` digest; in `00` also row order and ids | #88 (wider D-R1-3, accepted) |
| `04` | `GET /models/health` lists the bootstrap provider | #85 (accepted) |
| `26` | MCP `get_pipeline` of a missing id: HTTP 404, so the tool returns `isError` | #10 |
| `44`–`46` | Teams callback audit row records 503 | D-R1-2 / #79 (accepted) |
| `46` | Raw document download returns the file | D-R1-1 / #78 (accepted) |
| `48` | `mcp` capability path | D-R1-3 / #88 (accepted) |
| `51` | `pg_dump` error text | #87 (accepted) |
| `54` | `planView` and `usage` in `GET /pipelines/:id`; 404 for a missing id, 400 (`Invalid pipeline id: expected a full UUID`) for a malformed id | #19, #20, #10 |
| `54`–`58` | Audit, pipeline, plan-item, checkpoint, run-event and session digests and uuid labels | Label shifts that follow from `54` (KI-C table) |

Two entries of the KI-C table did not appear in this run. The equal-score order swap in `37` `http[96]` was accepted by the owner on 20 Dec 2026 and is not deterministic. The log prints at most 40 paths per recording, so the `54` work-plan revision delta (#24) may be among the unprinted ones. No delta comes from KI #86: `32`–`40` differ only in the capabilities digest. Section 1 point 2 permits the remaining strict differences through the reviewed lists. No normalisation rule hides them.

Earlier results that this stage did not rerun:

- `install-fresh.sh` and `upgrade-from-node.sh`: both exit 0 at `4f4df4ef` (`docs/handoffs/b5fb2e55.md`). The upgrade run left 146 table snapshots unchanged across migrate and seed. The install and upgrade scripts changed after that run (`f14052fd` moved the migrations, `764f992b` checks Node-era upgrades against the Rust-owned suffix), so these results are historical for the final tree.
- Database-copy soak (D7, `docs/handoffs/2e2e9836.md`): HTTP and cost verdict green. Both backends had a 0.74 % rate of 5xx or transport errors. p95 latency was 47 ms for Node and 70 ms for Rust.

### Accepted deviations from Node

| Id / KI | Deviation |
|---|---|
| D-R1-1 / #78 | Raw document download returns the file bytes. Node returns `{path, size}`. |
| D-R1-2 / #79 | The audit row records the 503 actually sent by the unconfigured Teams callback. Node records 200. |
| D-R1-3 / #79, #88 | The `mcp` capability path names the native `octipus-mcp` binary. |
| D-R1-4 / #80 | Channel unbind decodes `externalId` once. Node decodes it twice. |
| #85 | Model health reports the bootstrap provider that Node's stale cache hides. |
| #87 | A scheduled backup without `pg_dump` reports a different error text. |
| #10 | A missing pipeline id answers 404 and a malformed one 400. Node answers 200 with an error body. The MCP `get_pipeline` tool therefore returns `isError`. |
| #19, #20 | `GET /pipelines/:id` adds `planView` and `usage`. |
| #24 | A plan-item write that changes nothing does not bump the visible work plan's revision. |
| `37` `http[96]` | Two knowledge-search results with an equal score may come back in the other order (owner decision, 20 Dec 2026). |
| #86 (closed) | Was a deviation from 18 to 20 Dec. Fixed by `1c4a47da`: Rust audits two vault reads per secret `set`, as Node does. The final-tree compare above shows no #86 delta. |
| #89 | No native Windows backend. Windows runs through WSL2 or Docker (user, 18 Dec). |
| `octipus doctor` | Hints still say `npm run setup`/`npm run dev`, because `ops_parity` compares them byte for byte with the frozen Node doctor (`rust/crates/octipus-cli/src/doctor.rs:134,147,172`). |

### Open items for the user

1. **KI #72:** license review of the redistributed embedded Postgres shared libraries (`docs/handoffs/9ad3da88.md`). An owner must sign it off before the distribution ships.
2. **KI #91:** after a lane merges, the next item does not start while a stale decision is still recorded. **KI #92:** fan-out subagents build without a disk, RAM or concurrency cap (only a host-side mitigation is in place). Both are pipeline-host issues, found on 19 Dec, and neither has an owner item.
3. **KI #31 recurrence (20 Dec, `7f4ce9e7`):** a monitor wake-up delivered as steering during a running turn caused the same `ede_diagnostic` failure on the running Node host. The Rust fix `39054a5c` classifies interrupted turns by the worker's own state. That should cover this case too, but no test yet uses a monitor wake-up as the trigger.
4. **KI #51/#52:** the mobile-client halves (showing escalation and question prompts) are deferred. Clients are outside the port. **KI #38:** the TUI resize e2e flake is deferred to the TUI renderer.
5. **Upstream patches** under `docs/plans/upstream/` (9 files) were never sent by this pipeline. Any outward action needs the user's own decision.
6. **Installer state (corrected in Address Review).** The installers no longer install a Node backend. `scripts/install.sh` checks for git, curl and cargo, builds `octipus` and `octipus-mcp` with `cargo build --release --locked` and runs `octipus setup --non-interactive`. `scripts/update.sh` rebuilds the Rust backend and imports a Node-era install. `scripts/install.ps1` only prints the WSL2 and Docker instructions (#89). There is no `scripts/update.mjs`. `bin/octi` still runs Node, but only for the clients: the web UI server (`node web/serve.mjs` or `npm run dev`) and the TUIs (`node --import tsx`). It has no backend start function. One stale comment at `bin/octi:385` still refers to the removed `start_backend`. No plan item tracks that comment.
7. **Nothing is pushed.** `rust-port` exists only locally. Pushing it or opening a pull request is the user's decision.
