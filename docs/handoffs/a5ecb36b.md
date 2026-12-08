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
