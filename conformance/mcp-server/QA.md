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

## Partial resolution: malformed login JSON wording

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

## Independent malformed-login QA — 2026-11-25

Verdict: **FAIL** for item `46f622d0-6979-41cb-81a2-f5c968dc1899`.
ASCII examples match, but exact JSON error wording still differs for valid
UTF-8 response bodies containing astral characters. No deviation was accepted.

Added `backend-client.test.mjs` corpus: empty/whitespace bodies, special inputs,
bad exponents/escapes/control characters, CRLF and UTF-16 positions, context
lengths 20/21, unexpected emoji and emoji split at the context boundary. The
oracle calls the running Node's `JSON.parse`; each malformed reply must reject,
avoid backend dispatch and preserve tools/list. A later valid login must succeed.
The first version overconstrained the first login count, because startup
capability discovery can also log in. Requiring a fresh attempt instead fixes
that test race without weakening rejection or dispatch checks.

Added Rust unit test
`accepts_valid_unicode_numbers_and_deep_nesting_without_a_diagnostic`: valid
Unicode/escaped surrogate pairs, numeric grammar, overflow accepted by V8 and
100,000 levels of balanced nesting. This checks the scanner without claiming
serde_json accepts the same range/depth.

Reproduce both remaining failures: mock `/api/auth/login-mobile` with status
200 and body `😀`, or nine `A` characters followed by `😀` and twelve `A`
characters, then call `octipus_health` using credential authentication.
Node's diagnostic contains the lone UTF-16 high surrogate `\ud83d`; Rust's
`String::from_utf16_lossy` replaces it with `�`. The second body splits a
well-formed surrogate pair at the ten-code-unit context boundary. Both are
medium-severity contract defects, blocking this item's exact-parity criterion;
rejection, no-dispatch, liveness and recovery checks pass. Failing regressions
remain enabled, not skipped or marked TODO. Product fix belongs to coding.

Commands run from `rust/`, unless marked `conformance/` or root:

| Directory | Command | Exit | Evidence |
|---|---|---:|---|
| rust | `cargo test` (baseline) | 0 | MCP `22 passed; 0 failed` |
| conformance | `npm run test:mcp-server` (baseline) | 0 | `tests 36`, `pass 36`, `fail 0` |
| rust | `cargo build -p octipus-mcp` | 0 | `Finished dev profile` |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` (baseline) | 0 | `tests 36`, `pass 36`, `fail 0` |
| conformance | `npm run test:mcp-server` (first expanded run) | 0 | `tests 49`, `pass 49`, `fail 0` |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` (first expanded run) | 1 | login count assertion and two Unicode differences |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp node --test --test-name-pattern="login JSON errors" mcp-server/backend-client.test.mjs` | 1 | `pass 9`, `fail 4` including parent; count assertion corrected afterwards |
| rust | `cargo fmt --check` (before and after test lint fix) | 0 | no diagnostics |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` (first) | 101 | `unnecessary hashes around raw string literal`; test literal corrected |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` (final) | 0 | `Finished dev profile` |
| rust | `cargo test` (final) | 0 | workspace 135 passed; MCP 23 passed; 0 failed |
| rust | `cargo deny check` | 0 | no diagnostics |
| conformance | `npm test` | 0 | `tests 153`, `pass 153`, `fail 0` |
| conformance | `npm run lint` | 0 | `Checked 32 files ... No fixes applied` |
| conformance | `npm run typecheck` | 0 | no diagnostics |
| conformance | `npm run coverage` | 0 | HTTP 88/796; WS 4/26 and 6/24; MCP 15/88; native groups none |
| conformance | `npm run test:mcp-server` (final) | 0 | `tests 49`, `pass 49`, `fail 0` |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` (final) | 1 | `tests 49`, `pass 46`, `fail 3`: two failing children plus parent |
| root | `docker ps -a --filter label=octipus-rust-test=1 --filter name=octipus-rust-db-test- --format "{{.Names}}"` | 0 | empty stdout |

Existing 32-call benchmark: Node 36.73 ms, Rust 55.37 ms on final runs.
Diagnostic samples only; no performance parity conclusion. Contract coverage
unchanged; no instrumented line/branch coverage collected. Proxy table unchanged.
No backend compare or full-stack E2E rerun for this bounded item. npm emitted
`Unknown env config "store-dir"` warning. Workspace PostgreSQL test containers
cleaned themselves; filtered listing above empty. No reference product changes,
pushes or GitHub actions.

## Lone-surrogate fix — 2026-11-25

Both Unicode regressions pass after the coding fix: Node and Rust
`test:mcp-server` each report tests 49, pass 49, fail 0 (exit 0).

## Private-use carrier collision fix — 2026-11-25

The `e3a91c66` carrier (U+10F800 + offset) rewrote real U+10F800 characters to
`\ud800`. Lone surrogates are now carried as U+FDD0 + per-process nonce + hex
unit, so real code points pass through. Added private-use/noncharacter oracle
cases, a stdio tool-output test and private-use text in the HTTP+SSE session
payloads. Old binary: 4 failures; fixed binary: Node and Rust each tests 53,
pass 53, fail 0 (exit 0).
