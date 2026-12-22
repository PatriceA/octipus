# MCP core QA — 2026-11-25

## Independent QA: initial tools/list gating — 2026-11-25

Base: `53401716`, local `rust-port`, item 21 only. Existing HTTP baseline:
`node --test mcp-server/http.test.mjs` in `conformance/`, both without and
with `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp`, exit 0, 4 passed each.
Before new tests, the full MCP black-box suites, Node reference suite and all
four Rust gates also exited 0. No existing assertion was weakened or retried.

Added tests:

- `rust/crates/octipus-mcp/src/server.rs`: start the initial read without a
  connected peer, hold it with `Notify`, assert gated tools hidden before its
  response and visible after; identical responses return no change; HTTP 503
  and invalid JSON preserve the last state; removing a capability changes it.
  Uses isolated loopback backend and explicit task shutdown, no sleeps.
- `conformance/mcp-server/http.test.mjs`: hold two sessions' initial reads;
  fail one with a fixture HTTP 503 and succeed the other. Check session state
  isolation, enabled modules, absent capabilities, refusal of disabled calls
  without backend dispatch, surviving core tool and no immediate refresh.
  Runs unchanged on Node and Rust, each with its own process/backend/ports.

Test-authoring failures (fixtures, not product defects):

| Directory | Command | Exit | Evidence / correction |
|---|---|---:|---|
| rust | `cargo test -p octipus-mcp initial_sync_starts_without_a_peer_and_preserves_state_on_failed_reads` | 101 | `0 passed; 1 failed`, `capability removal changes the list`; capability fixture must be an array of `{id,on}` entries, not an object |
| conformance | `node --test mcp-server/http.test.mjs` | 1 | `pass 4`, `fail 1`, `missing capability stays off`; same fixture correction |
| conformance | `node --test mcp-server/http.test.mjs` | 1 | `pass 4`, `fail 1`, `core tools survive a failed initial read`; expected path corrected from `/api/health` to `/api/health/detailed` |

Final verification (commands in their listed directories):

| Directory | Command | Exit | Evidence |
|---|---|---:|---|
| rust | `cargo fmt --check` | 0 | no diagnostics; `cargo fmt` exited 0 before the focused run |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | dev profile finished |
| rust | `cargo build -p octipus-mcp` | 0 | fresh debug binary for black-box tests |
| rust | `cargo test -p octipus-mcp initial_sync_starts_without_a_peer_and_preserves_state_on_failed_reads` | 0 | `1 passed; 0 failed` |
| rust | `cargo test` | 0 | 138 passed, 0 failed; includes 20 PostgreSQL integration tests and 26 MCP tests |
| rust | `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| conformance | `node --test mcp-server/http.test.mjs` | 0 | `tests 5`, `pass 5`, `fail 0` |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp node --test mcp-server/http.test.mjs` | 0 | `tests 5`, `pass 5`, `fail 0` |
| conformance | `npm run test:mcp-server` | 0 | `tests 60`, `pass 60`, `fail 0` |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | `tests 60`, `pass 60`, `fail 0` |
| mcp-server | `npm test` | 0 | builds Node reference; `tests 35`, `pass 35`, `fail 0` |
| conformance | `npm test` | 0 | `tests 153`, `pass 153`, `fail 0` |
| conformance | `npm run lint` | 0 | 32 files checked, no fixes |
| conformance | `npm run typecheck` | 0 | no TS diagnostics |
| conformance | `npm run coverage` | 0 | HTTP 88/796, WS 4/26 and 6/24, MCP 15/88; native groups none |
| root | `git diff --check` | 0 | no whitespace errors |
| root | `docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"` | 0 | empty stdout |
| root | `docker ps -a --filter name=octipus-rust-db-test- --format "{{.Names}}"` | 0 | empty stdout |

Existing 32-call health benchmark: Node 34.07 ms, Rust 36.10 ms (diagnostic
only, no timing threshold or latency-parity claim). Instrumented line/branch
coverage not collected. Contract coverage and proxy ownership unchanged:
top-level `/health` and `/metrics` native; contract traffic still proxied.
No full-backend compare or web E2E rerun in this bounded MCP item.

No product defects found in these runs. npm still warns
`Unknown env config "store-dir"`. Earlier import-order note concerns
`biome check`, not the passing `biome lint` gate; no import edits made here.
No reference source changes, plan edits, pushes or GitHub actions.
No dedicated Docker tool was exposed in tool discovery; cleanup checked with
registered host shell. PostgreSQL containers created by tests removed
themselves; no arena containers touched.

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

## Carrier follow-up QA at 509c5044 — 2026-11-25

Scope: malformed-login item `46f622d0`, branch `rust-port`. Baseline working
tree was clean. Added four stdio oracle cases: marker-shaped text, other
noncharacters, paired/escaped lone surrogates, and a low surrogate at the
start of V8's ten-unit context window. Added an HTTP/SSE login-error oracle
test covering seven inputs, rejection before backend dispatch, uncached
failed login, continued tools/list service, and recovery with a valid login.
Each test owns its loopback backend and MCP process. Rust unit test checks
marker-shaped user text alongside a genuine diagnostic surrogate and verifies
that transport rewriting is idempotent. No product behavior changed.

Commands ran under the repository root in the directories below. Rust target
selection used `MCP_SERVER_BIN=/home/patrice/Github Rep/octipus-rust/rust/target/debug/octipus-mcp`
as a structured environment value, not shell text. Existing dependencies were
sufficient; no dependency installation or alternate Node runtime was needed.

| Directory | Command | Exit | Evidence |
|---|---|---:|---|
| rust | `cargo build -p octipus-mcp` | 0 | `Finished dev profile` |
| conformance | `npm run test:mcp-server` (Node baseline) | 0 | `tests 53`, `pass 53`, `fail 0` |
| conformance | `npm run test:mcp-server` (Rust baseline) | 0 | `tests 53`, `pass 53`, `fail 0` |
| conformance | `npm run test:mcp-server` (Node expanded, both runs) | 0 | `tests 58`, `pass 58`, `fail 0` |
| conformance | `npm run test:mcp-server` (Rust first expanded run) | 1 | existing concurrent-session tools/list equality assertion failed; new login tests passed |
| conformance | `node --test mcp-server/http.test.mjs` (Rust first focused run) | 0 | `tests 3`, `pass 3`, `fail 0` |
| conformance | `npm run test:mcp-server` (Rust next run) | 0 | `tests 58`, `pass 58`, `fail 0` |
| conformance | `node --test mcp-server/http.test.mjs` (Rust attempted repeat loop; stopped at first failure) | 1 | `tests 3`, `pass 2`, `fail 1`; tools/list equality, not login |
| conformance | `npm run test:mcp-server` (Node/Rust final, after correcting context-start fixture) | 0 each | `tests 58`, `pass 58`, `fail 0` each |
| rust | `cargo fmt --check` | 0 | no diagnostics |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile` |
| rust | `cargo test` | 0 | 137 passed, 0 failed; includes 25 MCP tests and 20 PostgreSQL tests |
| rust | `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| conformance | `npm test` | 0 | `tests 153`, `pass 153`, `fail 0` |
| conformance | `npm run lint` | 0 | `Checked 32 files ... No fixes applied` |
| conformance | `npm run typecheck` | 0 | no type errors |
| conformance | `npm run coverage` | 0 | HTTP 88/796, WS 4/26 and 6/24, MCP 15/88; native groups none |
| root | `git diff --check` | 0 | empty output |
| root | `docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"` | 0 | empty output |

Major follow-up: Rust HTTP initial tool visibility is intermittent across two
concurrent sessions. Reproduce using the focused HTTP command above with the
Rust target. Failure: `AssertionError [ERR_ASSERTION]: Expected values to be
strictly deep-equal` at the existing `list1`/`list2` comparison. One list omits
`octipus_describe_image`, `octipus_generate_image`, `octipus_index_file`,
`octipus_read_knowledge`, `octipus_search_knowledge`, and
`octipus_search_notes`. An initial-module-sync race is suspected from
`server.rs`, not proven. Tracked separately as pipeline item
`12b37498-0fe7-441c-8414-26c36e9bdb4d`; no unrelated product fix made here.
Passing reruns do not erase this failure. Malformed-login wording matches
Node for all tested inputs, but consistently green whole-MCP QA remains open.

Final 32-call health benchmark: Node 36.61 ms, Rust 39.69 ms. Diagnostic only;
no latency-parity conclusion. Contract coverage unchanged; instrumented
line/branch coverage was not collected. Proxy registry unchanged: `/health`
and `/metrics` native, no native contract route group. No full backend compare
or web E2E rerun in this bounded item. npm warning remains:
`Unknown env config "store-dir"`. PostgreSQL test containers cleaned themselves;
no labeled containers remained. Earlier unnamed cargo-test failure did not
reproduce in this stage's single full cargo run; cause remains unknown.
No reference product files changed; no push or GitHub action performed.

## Initial tools/list gating across concurrent sessions — 2026-11-25

Item `12b37498-0fe7-441c-8414-26c36e9bdb4d`. Root cause: Node's
`createServer` starts the first `/api/modules` read when an HTTP session
opens (SSE GET), before `initialize`. The Rust bridge started it inside
`run()`, i.e. only after rmcp's `serve_with_ct` had finished the handshake,
so a client's first `tools/list` raced that read; one session could see the
capability-gated tools still hidden while the other already saw them. Stdio
had the same late start.

Fix: `OctipusServer::start_sync()` spawns the first read as the session is
created (HTTP `open_session`, stdio before `serve`); `run()` receives that
handle, announces `tools/list_changed` only if the read lands after the
client connected (Node's `enable()` notifies only when connected), and the
periodic refresh fires every 60 s counted from session creation, like
Node's `setInterval` in `createServer`: it is not delayed by a slow first
read or the handshake and runs beside a first read that is still pending.
(Commit 53401716 started the clock after the first read landed; corrected
after review, pinned by the unit test
`refresh_is_anchored_at_session_open_not_at_the_first_read`, which fails
with the old anchoring: first tick 45 s late.)

Intended semantics, pinned for both targets by the new test *concurrent
sessions list the same tools before and after a delayed /api/modules*: the
backend holds `/api/modules`; a session that never initializes still issues
its read; while held, both concurrent sessions list identical names without
gated tools; after release both receive `tools/list_changed` and list
identical names with the capability tools and without module tools. The
existing concurrent-session assertion is unchanged; no retries added.

| Directory | Command | Exit | Evidence |
|---|---|---:|---|
| conformance | `node --test --test-name-pattern=delayed mcp-server/http.test.mjs` (Node) | 0 | `pass 1` |
| conformance | same with `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp`, Rust fix stashed | 1 | `pass 0`, `fail 1`, `AssertionError [ERR_ASSERTION]: condition did not settle` (no read before initialize) |
| conformance | 20× `node --test mcp-server/http.test.mjs`, Rust with fix | 0 each | 20 pass / 0 fail |
| conformance | 20× same, Node | 0 each | 20 pass / 0 fail |
| conformance | 20× existing concurrent test, Rust fix stashed | 0 each | 0/20 failed on an idle host; the QA failure appeared under load, the delayed test reproduces it deterministically |
| rust | `cargo fmt --check` | 0 | after one `cargo fmt` (first check exit 1, signature wrap) |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | first run exit 101 `single_match_else` in `http.rs`; rewritten as `if let` |
| rust | `cargo test` | 0 | all suites ok; 20 PostgreSQL tests, 23 MCP tests |
| rust | `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| mcp-server | `npm test` | 0 | `tests 35`, `pass 35` |
| conformance | `npm run test:mcp-server` | 0 | `tests 59`, `pass 59` |
| conformance | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | 0 | `tests 59`, `pass 59` |
| conformance | `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | `pass 153`; no lint fixes; MCP 15/88, native groups none |
| root | `docker ps -a --filter label=octipus-rust-test=1` | 0 | empty; cargo-test PostgreSQL containers removed themselves, none created by hand |
