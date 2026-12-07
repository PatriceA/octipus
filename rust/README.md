# Octipus Rust backend

Cargo workspace for the Rust port of the Node backend. The port follows
`docs/plans/rust-port-plan.md`: a Rust front owns the public port and forwards
everything it does not serve itself to the Node backend (strangler proxy),
while `conformance/` proves parity against the recorded Node baseline.

## Layout

| Path | Contents |
| --- | --- |
| `crates/octipus-core` | Configuration (same env names and `.env` rules as Node), shared error types, and failure classification (`FailoverReason` / `RecoveryAction`, port of `src/core/errors/classification.ts`) |
| `crates/octipus-db` | Postgres pool, the migration runner over `src/db/migrations`, the `kv_store` / `kv_queue` / `LISTEN`/`NOTIFY` storage shared with Node (`kv`, `queue`, `pubsub`), and the system-data seeds (`seed`, data in `contract/seeds.json`) |
| `crates/octipus-api` | The HTTP front: native routes, strangler proxy to Node (HTTP + WebSocket), `web/dist` |
| `crates/octipus-mcp` | Binary `octipus-mcp`, the port of `mcp-server/`: stdio and HTTP+SSE transports, backend auth, module/capability gating, compact toolset, run-scoped agent bridge. Tool definitions come from `contract/mcp-tools.json` |
| `crates/octipus-models` | Model provider clients in three wire dialects (OpenAI-compatible, Anthropic Messages, Ollama native): whole and streamed completions, tool-call assembly, usage normalisation, classified errors |
| `crates/octipus-agent` | The agent loop (port of `src/core/agent-worker.ts` and the modules it calls): root `general`-role turn, tool loop, compaction, input/output guards, failure streak, mid-run steering, role prompt composition from the same `roles/<role>/prompt{,.lite}.md` files (`insta` snapshots in `tests/snapshots`). Not wired to routes yet |
| `crates/octipus-rag` | Knowledge retrieval (port of `src/core/rag/knowledge-scope.ts` and the searches of `src/core/rag/embeddings.ts`): knowledge scopes incl. guest folders, vector-only, full-text, hybrid (BM25 + pgvector, RRF) and any-term hybrid search with Node's SQL; ranking parity with Node on a fixed corpus with fake embeddings (`tests/rag_parity.rs`, `tests/fixtures/rag-ranking.json`). Not wired to routes yet |
| `crates/octipus-tools` | Built-in tools (port of `src/tools/*`) and the tool executor's call and result shaping (`src/core/tool-executor.ts`, `src/tools/base-tool.ts`): `ToolGroup`/`call` with the required-parameter check, near-miss tool names, model-facing result text, the agent-loop adapter `format::agent_tools`, `WorkspaceFs` (personal workspace sandbox) and the `filesystem` group (11 handlers). Parity with Node's handlers in `tests/filesystem_parity.rs` (`tests/filesystem-peer.ts`, `tests/fixtures/filesystem.json`). Not wired to routes yet |
| `bin/octipus` | The `octipus` binary: `octipus serve`, `octipus migrate`, `octipus seed` |

## Running

```sh
cd rust
OCTIPUS_UPSTREAM_URL=http://127.0.0.1:3001 cargo run -- serve
```

Migrations (run from the repository root, where `src/db/migrations` lives):

```sh
DATABASE_URL=postgres://… cargo run --manifest-path rust/Cargo.toml -- migrate
# or: octipus migrate --migrations-dir /path/to/src/db/migrations
```

`octipus migrate` continues the Drizzle journal (`drizzle.__drizzle_migrations`)
exactly like Node's `npm run db:migrate`: a database migrated by Node is not
migrated again, and Node continues where Rust stopped. It honours
`SKIP_MIGRATIONS=true` and uses the `DB_*` pool settings. All pending
migrations run in one transaction under a Postgres advisory lock that also
locks the journal table, so a Node migrator starting meanwhile waits and then
applies nothing. When migrations are pending and another session of the
database may be a migrator (it is inside a transaction, or its last statement
touched the journal), `octipus migrate` rolls back, waits and retries for up to
a minute, then fails without applying anything; a Node migration in progress
is therefore waited out, and nothing is ever applied twice. A long-running
transaction of a serving Node app can delay it the same way. See `crates/octipus-db/src/migrate.rs` for the exact
differences from Node. A caller waits for a pooled connection without limit, as
with postgres-js; `DB_CONNECTION_TIMEOUT` bounds opening the first connection.
`octipus serve` does not migrate: until phase 7 the Node backend migrates on
its own start and owns the schema.

`octipus seed` applies the seeds Node's boot runs (preset pipeline
templates, skills, skill-topic assignments, roles; src/index.ts order) with
Node's idempotent rules: missing rows are inserted, untouched shipped content
is refreshed, user edits are kept. A failing step is logged and the others
still run; the command then exits non-zero. `octipus serve` does not seed:
until cutover Node seeds on its own start. The data is `contract/seeds.json`,
regenerated from the Node code by `npx tsx --import ./scripts/md-loader.mjs
contract/scripts/capture.ts seeds`; parity is checked by `npm run seeds` in
`conformance/`.

The migration guard also treats sessions with redacted activity (different
login roles without activity visibility) or disabled `track_activities` as
unsafe. Pending work waits and then fails without applying anything; close
those sessions or restore activity visibility before retrying. An already
current database still permits a no-op migration without waiting.

Configuration is read from the environment and from `.env` exactly like
`src/config/bootstrap-loader.ts` and `src/config/load-env-file.ts` do
(`ENV_FILE`, else `./.env`; variables already set win; skipped when
`NODE_ENV=test`). One difference: a malformed `.env` stops the Rust binary,
where Node only prints a warning.

Variables that exist only on the Rust side:

| Variable | Required | Meaning |
| --- | --- | --- |
| `OCTIPUS_UPSTREAM_URL` | yes | `http://` origin of the Node backend (no path) |
| `WEB_DIST_DIR` | no | Directory of the built web app; must exist when set. Unset: `web/dist` if it exists, else no static serving |
| `OCTIPUS_CRON_OWNER` | no | `node` (default) or `rust`. With `rust`, `octipus serve` runs the schedule-hook cron loop (`crates/octipus-api/src/cron.rs`) and Node must run with `OCTIPUS_BACKGROUND_WORKERS=off`, which also stops Node's other cron sweeps. Needs `DATABASE_URL`; refuses to start while an enabled schedule hook uses an action Rust cannot run yet (`webhook` and `n8n_workflow` run natively; n8n reads the `n8n.url` setting or `N8N_URL`, and the `n8n_api_key` system secret or `N8N_API_KEY`). It also LISTENs on `octipus_task_wakeups` and marks role heartbeats for wakeups relayed from Node (`crates/octipus-api/src/task_wakeups.rs`). No `tasks:queue` consumer starts (`task_queue.rs` has no handler for Node's task types yet), so those tasks stay queued. Any other value is an error |
| `EMBEDDED_DB_PORT` | no | `STORAGE_MODE=embedded` only: loopback port of the bundled Postgres; unset or `0` picks a free port per start |

### Embedded mode (`STORAGE_MODE=embedded`, decision D1)

Where Node runs PGlite in-process, the Rust binary runs a bundled
PostgreSQL 18.7 with pgvector 0.8.7 (`bin/octipus/src/embedded.rs`, through
`postgresql_embedded`). `serve`, `migrate` and `seed` start it on
`127.0.0.1` and stop it when they exit; nothing is downloaded at runtime. Under
`DATA_DIR` it keeps the extracted binaries (`postgresql-<v>-pgvector-<v>/`),
the cluster (`postgres/`, initialised with the bundled ICU's `en-US` collation
with punctuation ignored at the first level, so text sorts like the
`en_US.UTF-8` reference databases, and PGlite's character classes `C.UTF-8`), `postgres.credentials` (0600, generated passwords) and,
while running, `postgres.json` (0600: port, URLs, binary directory). The
backend connects as `octipus`, a non-superuser without `BYPASSRLS` that owns
the `octipus` database, so row-level security applies (PGlite runs as a
superuser). While Node still sits behind the front, it connects to the same
server as an external database (`DATABASE_URL` from `postgres.json`; see
`conformance/scripts/start-rust-front.sh`). A front killed with SIGKILL leaves
the server running; stop it with `pg_ctl stop -D DATA_DIR/postgres`.

The bundle is built into the binary by `bin/octipus/build.rs`: the
`theseus-rs` PostgreSQL archive for the target plus pgvector from the PGDG
Debian package (the build the `pgvector/pgvector` images run; a local compile
differs in the last float32 bits of distances), both pinned by SHA-256, cached
in `~/.cache/octipus/pg-bundle` (`OCTIPUS_PG_BUNDLE_CACHE`). The first build on
a machine therefore needs the network, `curl` and `tar` with xz support. Only `x86_64-unknown-linux-gnu`
is pinned; other targets, and `OCTIPUS_PG_BUNDLE=off`, build without the bundle
and embedded mode then refuses to start.

**Upgrading a Node embedded install.** A PGlite directory is a wasm32 cluster
that no native server opens, so `serve` refuses a `DATA_DIR` holding one. Run
once, with the old Node install still present:

```sh
STORAGE_MODE=embedded DATA_DIR=… octipus import-pglite --node-install /path/to/old/octipus
```

It renames `DATA_DIR` to `DATA_DIR.pglite-backup-<unix time>` (kept
untouched), dumps a copy through the old install's PGlite
(`bin/octipus/src/pglite_bridge.mjs`, the only Node code the upgrade runs) with
the bundled `pg_dump`, restores it into a fresh embedded cluster as `octipus`,
and checks every table's row count and content digest against the source. Any
failure moves the original back.

### Strangler front

`octipus serve` owns the public port (`API_HOST:API_PORT`). Run Node on an
internal port and point `OCTIPUS_UPSTREAM_URL` at it. Routing lives in one
table, `crates/octipus-api/src/lib.rs`:

| Route kind | Requests | Answered by |
| --- | --- | --- |
| `native` | `GET /health`, `GET /metrics`, and the contract route groups listed in `crates/octipus-api/native-routes.json` (needs `DATABASE_URL`; without it they are proxied) | Rust |
| `static` | `GET`/`HEAD` outside the backend prefixes, file present in the web dist (extensionless path: `index.html`) | Rust |
| `proxied` | everything else, every WebSocket upgrade, and the rest of `/api`, `/v1`, `/a`, `/__artifacts__`, `/octipus-artifact-client.js`, `/gateway`, `/federation`, `/ws` | Node |

Native contract routes run behind `crates/octipus-api/src/pipeline/`, a port of
Node's request pipeline (src/api/server.ts, src/api/http/app.ts): session,
API-token and cookie auth, workspace/space resolution, module guard, rate
limits, auth guard, error and validation shapes, CORS and security headers,
audit shadow. Requests that need Node state Rust does not own yet (artifact
host configured, admin impersonation, user without a default workspace) are
handed to Node unchanged before any counter moves.

Proxy behaviour:

- Request and response bodies stream (SSE, uploads); only the TCP connect to
  Node has a deadline (5 s). Node unreachable → `502 {"error":"upstream unavailable"}`
  and `upstream_errors_total{kind="connect"}`.
- Method, path and query bytes, status and all end-to-end headers (multiple
  `Set-Cookie`, duplicates, `Host`) pass unchanged; hop-by-hop headers
  (RFC 9110 §7.6.1 and those named in `Connection`) are dropped.
- WebSocket upgrades are forwarded with their handshake headers; after Node's
  `101` the connection becomes a byte tunnel, so frames, pings and close codes
  pass untouched. A non-`101` answer is returned as is.
- `X-Forwarded-For` and `X-Real-IP` are **replaced** by the TCP peer,
  `X-Forwarded-Host` is set to the original `Host`, and `http` is appended to
  `X-Forwarded-Proto`.

**Operators must add the front's address (`127.0.0.1` when both run on one
host) to Node's `security.trustedProxies`.** Node honours forwarded headers
only from trusted peers (`src/security/client-ip.ts`); without the entry every
client shares the front's address, i.e. one rate-limit and login-lockout
bucket. The front is meant to be the edge: forwarded client addresses from a
proxy in front of it are not kept.

Endpoints served by Rust (top level, so they never shadow Node's `/api/*`):

- `GET /health` – always `200 {"status":"ok","upstream":"up"|"down"}`; the
  upstream is probed at `/api/health/live` with a 2 s timeout.
- `GET /metrics` – Prometheus text, gated like Node's `/api/metrics`: `404`
  while `METRICS_TOKEN` is unset, `401` unless the token is sent as
  `Authorization: Bearer <token>` or `?token=<token>`. Series:
  `http_requests_total{route_kind,status}`,
  `http_request_duration_seconds{route_kind}`, `upstream_errors_total{kind}`.

Logging uses `LOG_LEVEL` (pino names; `fatal` maps to `error`, `silent` turns
logging off) and `LOG_FORMAT` (`pretty`, anything else is JSON; unset means
pretty on a terminal and JSON otherwise), as in `src/utils/logger.ts`.
SIGINT and SIGTERM drain in-flight requests before exit.

## Quality gates

Run in `rust/`:

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo deny check   # cargo install cargo-deny --locked
```

`cargo test` needs Docker and the repository's `node_modules` (`npm ci`):
`crates/octipus-db/tests/migrate_pg.rs` starts throwaway
`pgvector/pgvector:pg18` containers (label `octipus-rust-test=1`, removed after
each test) and compares Rust-, Node- and mixed-migrated databases with
`contract/db-schema.sql`.

Clippy's `pedantic` group is enabled for the whole workspace; `unwrap` and
`expect` are denied outside tests (`clippy.toml`).
