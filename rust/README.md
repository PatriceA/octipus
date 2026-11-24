# Octipus Rust backend

Cargo workspace for the Rust port of the Node backend. The port follows
`docs/plans/rust-port-plan.md`: a Rust front owns the public port and forwards
everything it does not serve itself to the Node backend (strangler proxy),
while `conformance/` proves parity against the recorded Node baseline.

## Layout

| Path | Contents |
| --- | --- |
| `crates/octipus-core` | Configuration (same env names and `.env` rules as Node) and shared error types |
| `bin/octipus` | The `octipus` binary: `octipus serve` |

## Running

```sh
cd rust
OCTIPUS_UPSTREAM_URL=http://127.0.0.1:3001 cargo run -- serve
```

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

Clippy's `pedantic` group is enabled for the whole workspace; `unwrap` and
`expect` are denied outside tests (`clippy.toml`).
