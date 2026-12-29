# Octipus Rust backend

This Cargo workspace implements the Octipus backend, operator CLI and
standalone MCP server. The [port handoff](../docs/plans/rust-port-plan.md)
records the cutover from Node. See [Testing](../docs/TESTING.md) for the checks.

## Layout

| Path | Contents |
| --- | --- |
| `crates/octipus-core` | Bootstrap configuration, shared errors and failure classification |
| `crates/octipus-db` | PostgreSQL pool, repositories, SQL migrations, seeds, queue and pub/sub |
| `crates/octipus-api` | HTTP routes, WebSocket gateway, middleware, worker startup and static web serving |
| `crates/octipus-mcp` | Standalone `octipus-mcp` server with stdio and HTTP+SSE transports |
| `crates/octipus-models` | Provider clients, streaming and usage accounting |
| `crates/octipus-agent` | Agent execution, delegation, scheduling and pipeline walks |
| `crates/octipus-rag` | Knowledge scopes and vector, full-text and hybrid retrieval |
| `crates/octipus-tools` | Built-in tools and the tool execution boundary |
| `crates/octipus-memory` | Persistent agent memory and Companion evidence |
| `crates/octipus-security` | Authentication, authorization and vault operations |
| `crates/octipus-collab` | Live collaboration |
| `crates/octipus-plugins` | Plugin loading and runtime |
| `crates/octipus-plugin-sdk` | Rust SDK for plugin authors |
| `crates/octipus-web-live` | Browser tests of the web app on a running Octipus, started by `scripts/web-live.sh` |
| `crates/octipus-artifacts` | Artifact rendering and hosting |
| `crates/octipus-cli` | Setup, process management, diagnostics, backup and maintenance commands |
| `bin/octipus` | The `octipus` binary, including `serve`, `migrate`, `seed`, `setup` and `import-pglite` |

The [native route inventory](crates/octipus-api/native-routes.json) and
[OpenAPI](../contract/openapi.json) describe HTTP. See also the
[MCP tools](../contract/mcp-tools.json) and [WebSocket schema](../contract/ws-messages.schema.json).

## Running

Build both binaries with the pinned Rust 1.101.0 toolchain. From the
repository root:

```sh
(cd rust && cargo build --release --locked --bin octipus --bin octipus-mcp)
```

See [Installation](../docs/INSTALLATION.md) for administrator setup.
Run `octipus migrate` before serving against an existing database.
The migration runner uses the compatibility journal
`drizzle.__drizzle_migrations`, so an upgraded installation retains its
applied migration history. Pending migrations run in a transaction under
a PostgreSQL advisory lock. See the [migration guide](crates/octipus-db/migrations/README.md)
and [runner](crates/octipus-db/src/migrate.rs).

`octipus seed` inserts missing shipped records, refreshes untouched
shipped content and preserves user edits. A failed step is logged and the
command reports failure after attempting the remaining steps.
The [container entrypoint](docker/entrypoint.sh) runs migrations and seeds
before serving.

Bootstrap configuration uses process variables over the selected environment
file (`ENV_FILE`, otherwise `./.env`). A malformed file stops startup.
See [Configuration](../docs/CONFIGURATION.md) for precedence.

| Variable | Meaning |
| --- | --- |
| `WEB_DIST_DIR` | Built web directory. When unset, use `web/dist` if present. |
| `OCTIPUS_CRON_OWNER` | Leave unset for normal scheduling, set to `rust` to require a database or `off` to delegate scheduling to another process on the same database. |
| `EMBEDDED_DB_PORT` | Embedded PostgreSQL loopback port. Unset or `0` chooses a free port. |

### Embedded mode (`STORAGE_MODE=embedded`, decision D1)

In embedded mode, the Rust binary runs a bundled
PostgreSQL 18.7 with pgvector 0.8.7 (`bin/octipus/src/embedded.rs`, through
`postgresql_embedded`). `serve`, `migrate` and `seed` start it on
`127.0.0.1` and stop it when they exit; nothing is downloaded at runtime. Under
`DATA_DIR` it keeps the extracted binaries (`postgresql-<v>-pgvector-<v>/`),
the cluster (`postgres/`, initialised with the bundled ICU's `en-US` collation
with punctuation ignored at the first level, so text sorts like the
`en_US.UTF-8` reference databases, and PGlite's character classes `C.UTF-8`), `postgres.credentials` (0600, generated passwords) and,
while running, `postgres.json` (0600: port, URLs, binary directory). The
backend connects as `octipus`, a non-superuser without `BYPASSRLS` that owns
the `octipus` database, so row-level security applies. A backend killed with SIGKILL leaves
the server running; the next start stops it first. `octipus.lock` keeps two
processes from using one `DATA_DIR`.

The bundle is built into the binary by `bin/octipus/build.rs`: the
`theseus-rs` PostgreSQL archive for the target plus pgvector from the PGDG
Debian package (the build the `pgvector/pgvector` images run; a local compile
differs in the last float32 bits of distances), both pinned by SHA-256, cached
in `~/.cache/octipus/pg-bundle` (`OCTIPUS_PG_BUNDLE_CACHE`). The first build on
a machine therefore needs the network, `curl` and `tar` with xz support. Only `x86_64-unknown-linux-gnu`
is pinned; other targets, and `OCTIPUS_PG_BUNDLE=off`, build without the bundle
and embedded mode then refuses to start.

**Upgrading a Node embedded install.** A PGlite directory is a Postgres 18
cluster compiled for wasm32: its 8-byte types (`int8`, `float8`,
`timestamptz`, ...) are passed by reference, so `serve` refuses a `DATA_DIR`
holding one. Set `DATA_DIR` to the existing embedded data directory in your deployment
configuration, stop the old backend and run:

```sh
octipus import-pglite
```

It needs nothing of the old Node install. It renames `DATA_DIR` to
`DATA_DIR.pglite-backup-<unix time>` (kept untouched) and works on a scratch
copy: it marks the copy's `pg_control` as 64-bit, corrects `pg_type`,
`pg_attribute` and the constants of stored expressions in single-user mode,
serves the copy with the bundled `postgres` on a private Unix socket and dumps
it with the bundled `pg_dump`. It then restores the dump into a fresh embedded
cluster as `octipus` and checks every table's row count and content digest
against the source. Any failure moves the original back.

PGlite directories from Octipus v0.1 and v0.2 are Postgres 17 clusters. The
import serves them with a server-only Postgres 17 bundle, which adds 29 MB to
the binary and is therefore only built with
`cargo build --release --features legacy-pglite-import`. A default build
refuses such a directory with that hint and leaves it untouched.

### Serving

`octipus serve` listens on the configured `API_HOST:API_PORT`. It serves
the [native HTTP routes](crates/octipus-api/native-routes.json), the WebSocket
gateway and the built web app on the same port. Application routes need a
database. `GET /health` is a liveness check. `GET /metrics` requires a
configured metrics token.

The HTTP [request pipeline](crates/octipus-api/src/pipeline) handles
authentication, workspace and space resolution, module guards, limits and
response shaping. Set `LOG_LEVEL` and `LOG_FORMAT` to adjust the logging
output. SIGINT and SIGTERM trigger graceful shutdown.

### Disk use of `target/`

Cargo never deletes stale artifacts, so a long-lived checkout's `target/`
keeps growing (87 GB was measured). `scripts/target-trim.sh` removes the debug
profile (`target/debug`, the test and dev build) when `target/` exceeds 40 GB
(`TARGET_TRIM_GB` overrides it) and prints the space it freed. The next test
build then starts from scratch.

## Quality gates

Follow the [testing guide](../docs/TESTING.md). CI runs Cargo formatting,
Clippy and `cargo deny` in its Rust lint job and nextest across four shards.
Clippy enables the pedantic group for the workspace and denies `unwrap`
and `expect` outside tests.

**Last updated 2026-12-21.** Checked the Rust workspace, commands and storage code. Builds were not run.
