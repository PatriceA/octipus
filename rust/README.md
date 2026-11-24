# Octipus Rust backend

Cargo workspace for the Rust port of the Node backend. The port follows
`docs/plans/rust-port-plan.md`: a Rust front owns the public port and forwards
everything it does not serve itself to the Node backend (strangler proxy),
while `conformance/` proves parity against the recorded Node baseline.

## Layout

| Path | Contents |
| --- | --- |
| `crates/octipus-core` | Configuration (same env names and `.env` rules as Node) and shared error types |
| `crates/octipus-db` | Postgres pool and the migration runner over `src/db/migrations` |
| `bin/octipus` | The `octipus` binary: `octipus serve`, `octipus migrate` |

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

The migration guard also treats sessions with redacted activity (different
login roles without activity visibility) or disabled `track_activities` as
unsafe. Pending work waits and then fails without applying anything; close
those sessions or restore activity visibility before retrying. An already
current database still permits a no-op migration without waiting.

Configuration is read from the environment and from `.env` exactly like
`src/config/bootstrap-loader.ts` and `src/config/load-env-file.ts` do
(`ENV_FILE`, else `./.env`; variables already set win; skipped when
`NODE_ENV=test`). One difference: a malformed `.env` stops the Rust binary,
where Node only prints a warning. `STORAGE_MODE=embedded` is rejected until
decision D1 is implemented.

Variables that exist only on the Rust side:

| Variable | Required | Meaning |
| --- | --- | --- |
| `OCTIPUS_UPSTREAM_URL` | yes | `http://` origin of the Node backend (no path) |
| `WEB_DIST_DIR` | no | Directory of the built web app (`web/dist`) |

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
`pgvector/pgvector:pg16` containers (label `octipus-rust-test=1`, removed after
each test) and compares Rust-, Node- and mixed-migrated databases with
`contract/db-schema.sql`.

Clippy's `pedantic` group is enabled for the whole workspace; `unwrap` and
`expect` are denied outside tests (`clippy.toml`).
