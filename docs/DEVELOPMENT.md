# Development

Use this guide to build the Rust backend, work on the clients and find the
implementation behind the public contracts.

| Path | Purpose |
| --- | --- |
| [`rust/`](../rust/README.md) | Cargo workspace and crate guide |
| [`rust/bin/octipus/`](../rust/bin/octipus) | Backend and operator CLI |
| [`rust/crates/octipus-db/migrations/`](../rust/crates/octipus-db/migrations) | SQL migrations |
| [`contract/`](../contract) | HTTP, WebSocket and MCP contracts |
| [`web/`](../web) | Web client and Tauri desktop app |
| [`src/`](../src) | Terminal clients and shared client code |

## Build and run

The workspace pins Rust 1.101.0 and includes the `wasm32-wasip2` target. The
bundled PostgreSQL build targets Linux x86_64. See [Installation](INSTALLATION.md)
for external PostgreSQL and Windows requirements. Set the [administrator
environment variables](INSTALLATION.md#headless-setup) before setup.

When a new stable Rust release is available, update `rust/rust-toolchain.toml`
and the backend CI versions together. The Docker builder reads the workspace
pin. The plugin store builds using the toolchain at its own `OCTIPUS_REF`.
Advancing that reference is a separate update that includes rebuilding and
verifying the plugin packages.

```bash
(cd rust && cargo build --release --locked --bin octipus --bin octipus-mcp)
bin/octi setup --non-interactive
bin/octi start
bin/octi status
```

The launcher uses the local release binary or the binary on PATH. Set
`OCTIPUS_BIN` to select an explicit binary. `bin/octi stop` stops the server.
Run `octipus migrate` to apply pending SQL and `octipus seed` to install
the shipped system data. Use `octipus import-pglite` for a legacy embedded
installation as described in [Installation](INSTALLATION.md).

## Work on the clients

Client CI uses Node 24.24.0. Use the root package for the terminal clients
(`npm ci`, then `bin/octi tui` or `bin/octi edit`).

```bash
npm ci
npm --prefix web ci
npm --prefix web run build
```

The Rust backend serves `web/dist`. For web development, use
`npm --prefix web run dev` with the Rust backend running. For Tauri
prerequisites and packaging, see [Desktop](DESKTOP.md).

## Change a backend component

- For an HTTP route, inspect the [native inventory](../rust/crates/octipus-api/native-routes.json)
  and its entry in [OpenAPI](../contract/openapi.json).
- For a built-in tool, follow its group in [octipus-tools](../rust/crates/octipus-tools/src).
  For an MCP tool, start with the [MCP contract](../contract/mcp-tools.json)
  and [octipus-mcp](../rust/crates/octipus-mcp/src).
- For a database change, follow the [migration guide](../rust/crates/octipus-db/migrations/README.md).

Run the checks for the component you changed. See [Testing](TESTING.md)
for prerequisites and CI coverage.

**Last updated 2026-12-21.** Checked workspace paths and commands against the tree. Builds were not run.
