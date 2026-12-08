# a5ecb36b — 3j-3b-1 Dark socket layer: `/gateway` + `/ws` over the Rust Hub — 2026-12-08

Part of the joint cutover `c9764a53`. This item ports the Node socket layer
into `octipus-api` behind a dark switch. `native-routes.json` is unchanged,
`src/` is untouched, and both sockets stay proxied to Node unless the switch
names them.

## What was built

Module `rust/crates/octipus-api/src/gateway/`:

| File | Node source | Content |
|---|---|---|
| `mod.rs` | `gateway-hub.ts`, `connection-manager.ts` (types) | `Gateway` over `octipus_agent::hub::Hub`, `ConnectionContext`, `GatewayBackend` seam, `MessageHandler` / pending-snapshot / connection-closed hooks, `UserChanges`, `OCTIPUS_RUST_DARK_GROUPS` parsing. The gateway subscribes `*` on `Hub::bus()` and fans out per user. |
| `protocol.rs` | `protocol.ts` (zod 4.6.7) | All 26 client→server schemas, with zod's first-issue `INVALID_MESSAGE` text, field order, strict/strip handling, code-point lengths and JS number output. |
| `rate_limiter.rs` | `rate-limiter.ts` | Per-action windows, retry hint, 5-minute sweep. |
| `connections.rs` | `connection-manager.ts` | Pre-auth budget, 5 s auth timeout, session/API-key/artifact auth with Node's refusal texts, per-user connection budget, user-changed close 4004, artifact token expiry, audit events, send/broadcast/close helpers. |
| `routing.rs` | `gateway-hub.ts`, `resource-access.ts` | ping, subscribe/unsubscribe, resource access, `sendPendingSnapshot` with the hydration queue, `only` delivery filters (voice), `publishToResource`. |
| `backend.rs` | `websocket.ts` wiring | `PgBackend`: sessions, API tokens, settings, workspaces and artifact access from the database. |
| `bridge.rs`, `ws.rs` | `websocket.ts`, browser bridge | axum upgrade handlers for `/gateway` and `/ws/browser-bridge`, frame cap (1009), browser bridge handshake. |

`AppState` gains `dark_groups` (from `OCTIPUS_RUST_DARK_GROUPS`, comma list,
default empty), `with_dark_groups`, `with_gateway`, `gateway()` and
`browser_bridge()`. `router()` mounts `/gateway` when `gateway` is dark and
`/ws/browser-bridge` when `ws` is dark. It builds a `PgBackend` gateway only
when the native database is configured. A non-upgrade request, a missing
gateway, or a configured artifact host still go to Node. `AGENTS.md`
documents the switch.

## Acceptance evidence

1. **Dark switch.** `tests/gateway_ws.rs::without_the_dark_switch_the_sockets_stay_with_node` shows that both paths are proxied when the switch is unset (502 from the absent Node origin, no upgrade), and that a plain GET is still proxied when the switch is set. The other `gateway_ws` tests serve both routes natively with the switch set.
2. **Protocol parity.** `tests/gateway_protocol_parity.rs` runs 2,916 frames through Node's `parseClientMessage` (`tests/gateway_protocol_peer.ts`, via tsx) and through Rust. The corpus is generated from `contract/ws-messages.schema.json` `x-messages.clientToServer`: valid full and minimal messages, per-field mutations, pair-order cases and raw frames. Accept/reject results and the `INVALID_MESSAGE` text are identical, and accepted outputs are identical. `corpus_covers_all_26_types_both_ways` checks that every type is both accepted and refused; `ping` is exempt from the refusal check because no `ping` frame can be refused. The Node answers are recorded in `tests/gateway_protocol_fixture.json`, so the check outlives `src/`.
3. **Auth, timeout, rate limit, budget, subscriptions.**
   - `tests/gateway_socket_parity.rs` runs scripted ops on Node's `GatewayHub` (fake timers and sockets, `GATEWAY_MAX_CONNECTIONS_PER_USER=2`) and on the Rust `Gateway` (paused clock), and compares the normalized frames. The ops cover auth success and failure, the auth timeout, the pre-auth and per-user budgets, rate limits, subscribe/unsubscribe, resource refusal, the pending snapshot with hydration, voice `only` delivery and the user-changed close. The Node result is stored in `tests/gateway_socket_fixture.json`.
   - `tests/gateway_ws.rs::replays_the_node_recorded_gateway_streams` replays 5 of the 6 `/gateway` records in `conformance/baseline/25-gateway-ws.json` over real sockets: the handshake, `permission.pending`, `AUTH_REQUIRED`, `INVALID_MESSAGE` "Invalid JSON", and the 1000 and 1005 closes. The frame multisets and the close codes match.
   - The chat turn record is skipped because it needs the chat message handler (3j-3b-9).
   - `refuses_a_resource_with_the_node_recorded_frame` matches the FORBIDDEN frame from `40-gateway-native.json`.
4. **Gates.** See the gate record below.

The real-socket replay found one bug, which is fixed. After a client-initiated
close, the writer dropped the socket without flushing the close reply that
tungstenite had queued, so the client saw `ResetWithoutClosingHandshake`
instead of the echo. `write()` now ends with `sink.close()`.

## Deviations from Node (deliberate or deferred)

- **Artifact viewer sign-in in `PgBackend`** answers "Internal auth error". The viewer token check needs `octipus-artifacts`, and is deferred to 3j-3b-6. The gateway logic for viewers is ported and tested through the stub backend. When an artifact host is configured, the upgrade is handed to Node.
- **Missing default workspace.** Rust reports an error, while Node creates the workspace. Creating it belongs to the workspace owner item.
- **`maxFrameBytes`** comes from `GATEWAY_MAX_FRAME_BYTES` (default 262,144), not from settings.
- **Invalid JSON values.** Out-of-range numbers and lone surrogates give "Invalid JSON" in Rust, while Node's `JSON.parse` accepts them.
- **Federation connections.** Virtual peer connections (`registerVirtual`) and `rateKey` are not ported.
- **Close during auth.** A connection closed during auth is never registered in Rust. Node leaks a `byUser` entry in this case; see the known-issue candidates.
- **Pre-auth frames** are handled one after another, not concurrently.
- **Audit event ids** have the form `audit-<hex>`.
- **Browser bridge disconnect** fires on any authenticated socket close, as in Node.
- **1009 close reason.** The text "Message too big" is not checked against Bun.

Files outside the item's own module, all needed to wire it in:

- `Cargo.toml`: `axum` gets the `ws` feature; `futures-util` and `octipus-agent` are now regular dependencies; `tokio-tungstenite` and the `tokio` `test-util` feature are dev-dependencies. `Cargo.lock` is unchanged.
- `src/pipeline/auth.rs` and `src/pipeline/mod.rs`: visibility changes only (`validate_session`, `validate_api_token`, `client_ip`). These may overlap with 3j-3b-6, which also touches `pipeline/**`.

## Gate record

Run from `rust/` on base `HEAD` `be3fea9d` plus this item's working tree. The
item commit contains exactly that tree, and no gate ran after the commit.

| Command | Exit | Result |
|---|---|---|
| `cargo fmt --all --check` | 0 | — |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | — |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-api -p octipus-agent --no-fail-fast` (via `scripts/gate-run.sh`, run `20261208T112835Z-188775-20321`) | 0 | 714 run, 714 passed, 9 skipped; cleanup ok |

This is not the full workspace suite. The Testing stage runs that, as D11
requires.

## Parked follow-ups

- Wire the artifact viewer token check into `PgBackend::authorize_artifact_viewer` (`src/gateway/backend.rs`). This belongs to 3j-3b-6.
- Read `maxFrameBytes` from settings instead of the environment (`src/lib.rs` router wiring).
- Virtual peer connections and `rateKey` for federation (`src/gateway/connections.rs`).
- Create the default workspace when it is missing, as Node does (`PgBackend::resolve_workspace`).
- Replay the chat turn of `25-gateway-ws.json` once the chat handler exists (3j-3b-9; `tests/gateway_ws.rs` skips it today).

## Known-issue candidates

- Node `ConnectionManager.handleAuth`: a socket closed while `await`ing authentication is still added to `byUser` after the close. The entry leaks and counts against the per-user budget until restart.
- Node `GatewayHub.publishEvent`: the `GLOBAL_EVENT_TYPES` guard depends on the typed event union. An untyped caller (`as any`) would fan audit/global events out to user sockets. Rust skips them explicitly.

## Testing stage — 2026-12-08

Base HEAD: `cc7af9addc1c2a188d44b2dcf0b25eec694f538f` on the assigned
`octipus/lane-a5ecb36b-88b6224f` branch. Changes are tests and this handoff only;
no production behavior, Node reference, native-route registry or baseline changes.

### Added tests and plan

- `rust/crates/octipus-api/src/gateway/rate_limiter.rs`: two unit tests pin
  every action quota (including unknown/empty action fallback), refusal retry
  hints, exact expiry, connection removal isolation, sweep boundary and
  idempotent clear. Each case creates its own limiter and uses integer clocks.
- `rust/crates/octipus-api/tests/gateway_ws.rs`: three real-socket tests check
  dark-group isolation, exactly 2,048-byte multibyte text/binary frames versus
  2,049-byte rejection with 1009, malformed JSON recovery followed by successful
  auth/ping, and shutdown frame/1001 close with empty connection bookkeeping.
  Each front binds its own ephemeral port and uses its own stub backend.
- Fixed-workload performance sample: 16 sequential gateway ping round trips;
  timing is diagnostic, without a timing pass threshold. Observed 1.126274 ms
  in the explicitly captured run below.

Happy paths, invalid input, exact limits, immediately-before/at expiry and
cleanup are covered. Existing Node peers and recorded fixtures remain the
parity oracle; the chat-turn replay stays with 3j-3b-9. Full-stack web E2E and
the final native flip are outside this dark socket item.

### Setup failures and recovery (retained evidence)

`shell__run` injects a per-command temporary directory that is removed when
the launch command exits. A detached gate inherits that dead path. Passing
`TMPDIR` through the tool's `env` object did not replace the injected path.
The successful launch pattern must unset `TMPDIR`, `TEMP` and `TMP` inside
the command, allowing each test's temporary-directory API to use the OS
default. A long persistent path inside `rust/target` instead exceeded Unix
socket limits in Chromium and tsx; a plain-directory indexing test also
failed there and passed under OS temporary storage.

Interrupted attempts are not passing gate records:

| Run id | Command | Command exit | Cleanup |
|---|---|---:|---|
| `20261208T113231Z-306886-11610` | `cargo nextest run --workspace --no-fail-fast` | 143 (stopped after scratch-path and missing MCP bridge failures) | ok |
| `20261208T113643Z-512112-19339` | `cargo nextest run -p octipus-api -p octipus-agent --no-fail-fast` | 143 (stopped; also observed `failed_rollback_stops_queued_merges`: `B never queued for the merge` during overlapping runs) | ok |
| `20261208T113912Z-690093-30761` | `cargo nextest run --workspace --no-fail-fast` | 143 (tool env override still inherited deleted scratch) | ok |
| `20261208T114017Z-757635-17132` | `cargo nextest run --workspace --no-fail-fast` | 143 (long scratch path; Chromium `Socket path too long`, tsx `listen EINVAL`, plain-directory indexing assertion) | ok |
| `20261208T114704Z-1131052-31924` | `cargo nextest run --workspace --no-fail-fast` with inherited temp variables unset | 137 (supervisor lost after external SIGTERM; explicit stop recovered cleanup) | ok |

Initial `npm run typecheck` from `conformance/` exited 1:
`error TS2307: Cannot find module '@modelcontextprotocol/sdk/client/index.js' or its corresponding type declarations.`
The matching `client/stdio.js` import failed too. `npm ci --ignore-scripts`
in `conformance/` exited 0; typecheck and the test suite then passed.
Initial `npm run build --prefix mcp-server` from the root exited 2 with missing
SDK server/client modules and resulting implicit-any diagnostics.
`npm ci --ignore-scripts` in `mcp-server/` and the same build command each
exited 0 afterwards. Only ignored, worktree-local dependencies/build outputs
were created. No registered `run_test_container` tool exists in this stage;
the authorized host shell supplied dependency installation/build verification.

### Verification commands

All Rust commands use this worktree's `rust/`; npm commands use
`conformance/` unless stated otherwise.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | Silent success; repeated after test additions |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Final run `20261208T113921Z-699839-1816`, `Finished dev profile`; cleanup ok. Earlier runs `20261208T113252Z-316487-8743` and `20261208T113607Z-470219-14701` also exited 0 |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` (both runs) |
| `cargo nextest run -p octipus-api --test gateway_ws --no-fail-fast` | 0 | Run `20261208T113537Z-436143-19435`: `9 tests run: 9 passed, 0 skipped`; cleanup ok |
| `cargo test -p octipus-api --test gateway_ws invalid_frames_do_not_poison_ping_and_shutdown_releases_connections -- --exact --nocapture` | 0 | `1 passed; 0 failed`; `gateway ping benchmark: 16 round trips in 1.126274ms` |
| `env -u TMPDIR -u TEMP -u TMP cargo nextest run -p octipus-tools -E 'test(indexes_a_plain_directory) \| test(shutdown_reaps_a_browser_that_cannot_acknowledge_close) \| (binary(cli_agent_parity) & test(rust_matches_node))'` | 0 | `3 tests run: 3 passed, 602 skipped`; confirms setup recovery |
| `npm test` | 0 | Both runs: `tests 394`, `pass 394`, `fail 0`, `skipped 0` |
| `npm run lint` | 0 | `Checked 93 files ... No fixes applied.` |
| `npm run typecheck` (after local dependency install) | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` | 0 | HTTP 635/797 (79.7%); WS 26/26 c2s + 24/24 s2c; MCP 88/88; native-group coverage gate passed |
| `git diff --check` (root) | 0 | Silent success |
| `git diff cc7af9ad -- src mcp-server web rust/crates/octipus-api/native-routes.json` (root) | 0 | Empty diff |

Coverage above is contract-operation coverage, not Rust line/branch coverage;
no Rust coverage instrumentation was run. No new implementation defect found
in the gateway checks. Existing deviations above remain unchanged.

## Gate record — Testing

Final full run: `20261208T115515Z-17806-9586`, launched from `rust/` with
`env -u TMPDIR -u TEMP -u TMP scripts/gate-run.sh start`.
Base HEAD is `cc7af9addc1c2a188d44b2dcf0b25eec694f538f` plus exactly the two
test-source changes identified below. No code changed during this run.
The verification table above records fmt, clippy, deny and conformance exits.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo nextest run --workspace --no-fail-fast` (through the launch above) | 0 | `Summary [634.777s] 1820 tests run: 1820 passed (2 slow), 43 skipped` |
| `scripts/gate-run.sh wait 20261208T115515Z-17806-9586 45` | 0 | `state=success exit=0 cleanup=ok` |

The full workspace run includes all 719 tests of `octipus-api` and
`octipus-agent`, including all five additions, both live Node parity peers,
recorded protocol/socket fixtures and the baseline WebSocket replays.
The previously observed `failed_rollback_stops_queued_merges` failure passed
in the non-overlapping full run; no unrelated lane test was modified.

Final resource verification: Docker queries for all five interrupted run ids
and the successful full run returned no containers (all exit 0). A process
scan checking cwd and command references to this worktree returned `[]`
(exit 0). `OCTIPUS_LANE_ID` was unset; the gate runner's ownership labels
were used. No arena container was touched. No process or service is handed
to the next stage.

Tested source blobs (all other Rust files equal the base HEAD):
`rate_limiter.rs` = `756f037e3b38a6a71d336e1446d40bf42b93c884`,
`gateway_ws.rs` = `7f3b8c38c3e704e96567f7e4350e62794e36b67f`.

### Additional parked follow-up

- `conformance/package-lock.json`: `npm ci --ignore-scripts` reported
  `1 critical severity vulnerability`. No audit details were requested and
  no dependency versions were changed in this item.

## Address Review — 2026-12-08

Both blocking findings from the Code Review at `42c81ac0` are fixed.

1. **Browser-bridge account-change registration race** (`ws.rs`, `run_bridge`). The handler checked `changed_since` and only then tracked the socket, so an account change marked after the check but swept before `track` left an authenticated bridge socket open. `BrowserBridge::track_unless_changed` (`bridge.rs`) now tracks first and re-checks afterwards, untracking and closing with 4004 when the user changed. This is the order `connections.rs` already uses for `/gateway`. Regression: `gateway::ws::tests::a_bridge_socket_is_never_left_untracked_across_an_account_change` covers a change before admission (refused, nothing left to sweep) and after admission (the sweep closes it). The exact interleaving between check and track cannot be injected without a test seam, so the test pins the invariant rather than the race itself.
2. **Detached writer after the cleanup timeout** (`ws.rs`, `run_gateway` and `run_bridge`). `timeout(1 s, writer)` dropped the `JoinHandle` on expiry, which detaches the task; a peer that stopped reading kept the writer and its socket alive. Both handlers now call `finish_writer`, which aborts the writer after the 1 s grace and awaits the abort. Regression: `gateway::ws::tests::a_stalled_writer_is_aborted_after_the_grace` (paused clock) asserts that the stalled task and what it holds are dropped.

The review's failed changed-crate gate (`rust/target/gate-runs/20261208T120834Z-696399-12644/`, exit 100, `failed_rollback_stops_queued_merges`) is kept as failed evidence. The test did not fail in the run below.

### Gate record — Address Review

All commands ran from `rust/`, on the working tree on top of `42c81ac0` (this commit).

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | — |
| `cargo clippy -p octipus-api --all-targets --all-features -- -D warnings` | 0 | — |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-api -E 'test(/gateway\|ws::tests\|bridge/)'` | 0 | 14 passed, 420 skipped |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-api -p octipus-agent --no-fail-fast` (run `20261208T121616Z-1061009-13053`) | 0 | 721 passed, 9 skipped; cleanup=ok |

After the run, no process referenced the worktree. The full workspace suite was not rerun because only `octipus-api` changed; the post-merge gate covers it.
