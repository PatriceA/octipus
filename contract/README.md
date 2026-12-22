# Octipus backend contract

These artifacts record the observable behavior of the former Node/TypeScript backend. Backend contributors use them to check Rust compatibility and measure scenario coverage. The shipped backend is the [Rust Cargo workspace](../rust/Cargo.toml). Its API route inventory is [native-routes.json](../rust/crates/octipus-api/native-routes.json), and its SQL migrations live in [octipus-db/migrations](../rust/crates/octipus-db/migrations/).

Run `npm run coverage -- --strict` from `conformance/` after preparing the harness. It checks scenarios against the HTTP, WebSocket, and MCP inventories below and checks the Rust route inventory against the HTTP contract. The [conformance guide](../conformance/README.md) shows how to prepare the harness, run coverage, and compare Rust recordings with the frozen reference. The [known-issues record](../docs/plans/octipus-known-issues.md) documents accepted behavioral differences.

## Artifacts

| Artifact | What it records |
|---|---|
| [openapi.json](openapi.json) | 797 HTTP operations, request schemas where declared, and route-level authentication and module annotations. |
| [ws-messages.schema.json](ws-messages.schema.json) | 26 client-to-server and 24 server-to-client gateway message types, 51 event types, and federation schemas. |
| [mcp-tools.json](mcp-tools.json) | The full set of 88 tools advertised by the former MCP server, including tool inputs and grouping. |
| [db-schema.sql](db-schema.sql) | A schema-only PostgreSQL dump used as a migration compatibility reference. |
| [seeds.json](seeds.json) | Boot seed inputs and rows produced by the former backend, including role, skill, preset, and skill-topic defaults. |
| [settings-registry.json](settings-registry.json) | Setting definitions and constraints. The [settings-validation fixture](fixtures/settings-validation.json) records representative inputs and their validation results. |
| [persona.json](persona.json) | Built-in persona presets, role names, and companion appearance values. |
| [fixtures/](fixtures/) | Fixed test vectors for credential, token, identity, and manifest compatibility. |
| [counts.json](counts.json) | Counts recorded by the capture tool. |

OpenAPI paths use braces for parameters. A trailing wildcard is represented as `{*}`. The `x-auth` values are `session`, `public`, and `unguarded`. The `x-admin-check` and `x-capabilities` flags came from source heuristics. The `x-unvalidated` flag identifies an operation with no captured request validator. For example, coverage matches a recorded request by method and path template even when the Rust handler names the path parameter differently.

Use the differential recordings for HTTP response bodies, gateway event payloads, and database state after scenarios. The MCP tests also compare tool results against a stub backend. See the [conformance guide](../conformance/README.md).

## Capture provenance

The original capture ran in the former Node checkout using that checkout's `npm run contract:capture` and `npm run contract:check`. The capture read the live route registrations and TypeBox schemas, extracted the gateway and federation schemas, and called MCP `tools/list` over an in-memory connection. It ran the former migration and seed code against a disposable PostgreSQL container with pgvector. It also read the settings and persona registries and ran the former backend's fixture inputs through its implementation.

The frozen checkout prepared by [node-reference.sh](../conformance/scripts/node-reference.sh) contains the former capture sources and scripts. Capture commands belong to that checkout. [Phase 0 QA](QA.md) records the original verification and the limits of the capture.

**Last updated:** 2026-12-21. Checked artifact paths and conformance commands against the repository. Capture and conformance were not rerun.
