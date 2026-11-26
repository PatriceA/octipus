# Item #43: swarm and pipeline library QA

QA starts from `21b400fd` on `rust-port` (initial working tree clean).
Scope is the public library APIs, not gateway wiring or native HTTP routes.
Read `AGENT.md` and the Rust port plan; decisions D1–D5 remain fixed.

## Added tests

`crates/octipus-agent/tests/swarm_edges.rs` adds seven deterministic tests:

- Abort a running spawn task after an explicit oneshot handshake. Its slot
  releases, decreasing spend reports cannot lower the bill, the next child
  receives the reduced pool, and a later spawn refuses at 3,999 tokens.
- Retry a provider failure on the same `Arc<SwarmNode>` and reservation.
  Cumulative spend of 4,200 settles once, rather than adding the intermediate
  1,200 report a second time.
- Tool, denied, quota, cancelled and exhausted-provider failures all settle
  spend and release slots. Only the provider failure retries, once.
- An odd parent cap rounds its reserve upward: exactly 4,000 available tokens
  admit a child; 3,999 refuse it.
- Compile a plan loop with QA: an out-of-body retry target stays in the
  loop; exhausted QA retry counts do not exhaust the independent audit edge
  or prevent successful loop completion; an absent route is not exhaustion.
- Pipeline projections count only completed items with recorded spend,
  exclude skipped items, allow equality with the pool, and distinguish the
  warning/exhaustion boundaries and an unlimited pool.
- Informational benchmark executes 1,000 spawn/settle operations and checks
  final accounting. Focused debug run: 87.215712 ms. No timing assertion.

The new tests use private nodes/maps and explicit synchronization. Existing
`swarm.rs` covers 24 concurrent siblings, cancellation of a subtree, independent
sibling cancellation, depth/role/input refusals and wall timeout. Existing
`swarm_parity.rs` checks 70 vectors against live Node and a recorded fixture.
No production change or new runtime defect found in exercised paths.

## Verification

Cargo commands use this `rust/` directory. npm commands use `conformance/`.
Rust runs on the selected host with the existing toolchain. The Python/Node
test-container runner is not a Rust runner. Workspace tests manage their own
throwaway PostgreSQL containers; no existing deployment is used.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-agent --test swarm --test swarm_parity` (baseline) | 0 | 7 + 3 passed; zero failed |
| `cargo test` (baseline) | 0 | 521 passed, zero failed, 6 ignored |
| `cargo test` (final) | 0 | 528 passed, zero failed, 6 ignored |
| `cargo fmt --all` | 0 | formatted new test source |
| `cargo test -p octipus-agent --test swarm_edges -- --nocapture` | 0 | 7 passed, zero failed; benchmark above |
| `cargo test -p octipus-agent --test swarm --test swarm_edges --test swarm_parity` | 0 | 7 + 7 + 3 passed, zero failed |
| `cargo fmt --all --check` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | clean |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `npm test` | 0 | `pass 205`, `fail 0`; nested security suite `pass 14`, `fail 0` |
| `npm run lint` | 0 | 52 files checked, no fixes |
| `npm run typecheck` | 0 | no TypeScript errors |
| `npm run coverage` | 0 | all registered native groups meet coverage gate |
| `git diff --check` | 0 | no whitespace errors |
| `git diff --exit-code 21b400fd -- src/ mcp-server/ web/ conformance/baseline/ rust/crates/octipus-api/native-routes.json` | 0 | reference, baseline and route ownership unchanged |

Full Cargo run logs and exit-code files are ignored local evidence under
`conformance/runs/qa43-{baseline,final}.{log,exit}`.
The conformance checks emit the existing npm warning:
`Unknown env config "store-dir"`. PostgreSQL migration NOTICE messages are
present in the full suite; they are not test failures.

## Coverage and remaining scope

Contract scenario coverage: HTTP 212/796 (26.6%), WebSocket client 4/26 (15.4%),
server 6/24 (25.0%), MCP 88/88 (100%). This measures scenario inventory,
not Rust line or branch coverage. Rust code coverage was not measured.
No Node/Rust backend comparison or full-stack browser E2E rerun in this
library item. The live Node peer and recorded fixture both pass unchanged.
Proxy table and native route registry remain unchanged.

Implementation-stage deviations remain: stricter atomic fan-out admission;
preemptive wall timeout without approval/awaited-child pause accounting;
dropping cancelled run futures; omitted always-empty `spawnedChildren`.
This stage does not approve those deviations as complete runtime parity.

QA checked the pipeline plan and added explicit deferred-work owners before
gateway cutover (rather than implementing them in this item):

- `329d17fc-102a-4121-a4e5-bc1163d4fbe2`: spawn policy, duplicate/cache,
  global/per-user limits and role/tool/space restrictions.
- `07450f90-304a-4503-9952-b1b26cfe25b5`: routing, backup, scorers,
  contract retries and receipts.
- `c98c595d-61df-4429-9e15-ec47a13d2aff`: lifecycle/persistence/events,
  worktrees, detach/collect/steer, orphan cleanup, live level defaults and
  worker pause accounting.
- `42bdb916-697a-49d7-8302-1c40981413f8`: pipeline manager effects,
  checkpoints, validation and status transitions.

No push, GitHub action, plugin-store change or main Octipus checkout access.
Final `docker ps -a` checks with `octipus-rust-test=1` and
`octipus-conformance=1` label filters both exit 0 with empty output: no
labelled test containers remain. No arena container was touched.
