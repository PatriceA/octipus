# MCP core QA — 2026-11-25

Scope: pipeline item 2d-1, implementation `750c2ce6`, local `rust-port`.
This stage does not port the remaining handlers or the agent bridge CLI.

## Regression and tests

Medium severity: a backend login reply with `expiresAt` equal to
`2099-01-01T00:00:00é0000` panicked in the Rust expiry parser. Invalid timezone
offsets (`+24:00`, `+00:60`) and signed time fields also needed rejection.
The parser now checks ASCII digits, timezone bounds and safe byte positions.

`rust/crates/octipus-mcp/src/auth.rs` adds two tests: malformed-expiry rejection
without panic, and cached authentication immediately before and exactly at the
server-derived refresh boundary. The latter supplies time directly to the cache
check, preserving the production clock read under the cache lock; no sleep or
shared clock state is used. It verifies the 30-second early refresh and a second
login at equality through a loopback HTTP backend.

`conformance/mcp-server/backend-client.test.mjs` adds nine malformed-login cases
under one parent test and a 32-call health benchmark. Invalid login replies
must return tool errors, never dispatch backend tools, and leave tools/list
usable. Each case owns its server, client and port. The benchmark checks every
response, exact dispatch count and one cached login; timing is diagnostic only.

## Commands and evidence

Commands below ran in the indicated directory under the repository root.
No test dependencies were installed and no separate test container runtime was
needed for Node. Existing Rust workspace integration tests created and cleaned
their disposable PostgreSQL containers.

| Directory | Command | Exit | Evidence |
|---|---|---:|---|
| mcp-server | `npm test` | 0 | `tests 35`, `pass 35`, `fail 0`; builds reference first |
| conformance | `npm run test:mcp-server` (baseline) | 0 | `tests 21`, `pass 21`, `fail 0` |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` (baseline) | 0 | `tests 21`, `pass 21`, `fail 0` |
| rust | `cargo test -p octipus-mcp` (baseline) | 0 | `19 passed; 0 failed` |
| rust | `cargo test -p octipus-mcp malformed_expiry_is_rejected_without_panicking` (before fix) | 101 | `0 passed; 1 failed`; `end byte index 1 is not a char boundary; it is inside 'é' (bytes 0..2 of string)` |
| rust | `cargo test -p octipus-mcp` (after fix) | 0 | `21 passed; 0 failed` |
| rust | `cargo build -p octipus-mcp` | 0 | `Finished dev profile` |
| conformance | `npm run test:mcp-server` (first expanded run) | 1 | `pass 30`, `fail 2` (child assertion plus parent); Node malformed-JSON wording differs |
| conformance | `npm run test:mcp-server` (final) | 0 | `tests 32`, `pass 32`, `fail 0` |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` (final) | 0 | `tests 32`, `pass 32`, `fail 0` |
| rust | `cargo fmt --check` | 0 | no diagnostics |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` (first) | 101 | `strict comparison of f32 or f64` in new test; replaced with epsilon comparison |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` (final) | 0 | `Finished dev profile` |
| rust | `cargo test` | 0 | 133 tests passed, zero failed across workspace; includes 20 PostgreSQL tests and 21 MCP tests |
| rust | `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| conformance | `npm test` | 0 | `tests 153`, `pass 153`, `fail 0` |
| conformance | `npm run lint` | 0 | `Checked 32 files ... No fixes applied` |
| conformance | `npm run typecheck` | 0 | no diagnostics |
| conformance | `npm run coverage` | 0 | HTTP 88/796; WS client→server 4/26, server→client 6/24; MCP 15/88; native groups: none |
| root | `docker ps -a --filter label=octipus-rust-test=1 --filter name=octipus-rust-db-test- --format "{{.ID}} {{.Names}}"` | 0 | empty stdout; no test containers remain |

The benchmark's final runs measured 32 sequential calls at 36.32 ms (Node)
and 34.15 ms (Rust). Single diagnostic samples under suite load are not a
performance parity proof.

Coverage is contract-operation inventory coverage, not instrumented line or
branch coverage; no instrumented Rust coverage was run. The full and compact
tools/list contract tests pass on both targets. The original suite's internal
skills and inline-ui cases remain for item 2d-2; this stage does not claim those
unported handlers passed against Rust. No differential backend compare,
full-stack E2E, live-model eval or root reference suite was rerun for this item.

## Resolved deviation: malformed login JSON wording

Malformed login JSON used to be rejected by both servers with different text
(Node: `Failed to get health: Unexpected token 'o', "not-json" is not valid JSON`;
Rust: `Failed to get health: Login response is not valid JSON`). Pipeline item
`46f622d0-6979-41cb-81a2-f5c968dc1899` resolved it: `octipus-mcp` now reports
V8's `JSON.parse` message (`rust/crates/octipus-mcp/src/v8_json.rs`, unit test
against 51 messages captured from Node v26.13.0). The shared test asserts exact
text for three malformed bodies on both targets.

Existing plan deviations remain open. Proxy table and coverage counts are
unchanged. No push, GitHub action or changes to `src/`, `mcp-server/`, `web/`
were made.
