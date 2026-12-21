# Agent instructions for the octipus-rust port

Read `docs/plans/rust-port-plan.md` (§7 Execution model, §8 Decisions) before working on the Rust port.

## Rust verification gates

Run from `rust/`, each must exit 0:

- `cargo fmt --all --check`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo deny check`
- `cargo nextest run --workspace --no-fail-fast` (D11). It runs all test binaries in parallel: 275 s for 1,195 tests, against 974 s for `cargo test --workspace`, which runs the binaries one after another. `cargo test --workspace --no-fail-fast` stays valid as a fallback and gives the same results.

nextest runs each test in its own process, so an in-file `static SERIAL` lock no longer serializes. Test binaries that rely on one are listed in `rust/.config/nextest.toml` (test group `serial-parity`); add a new such binary there. Do not run the full workspace with `--test-threads=1`.

### Long gate runs: `rust/scripts/gate-run.sh`

A foreground shell runner that kills its command at a time limit (SIGKILL, exit 137) loses the exit status and leaves test-owned containers and Node processes behind. Run long gates detached instead, from `rust/`:

- `scripts/gate-run.sh start` prints a run id and runs `cargo nextest run --workspace --no-fail-fast` in its own session (another command: `start -- <cmd...>`).
- `scripts/gate-run.sh wait <id> 1500` returns the run's real exit code, or 124 while it still runs; call it again. 125 means the supervisor died without a result.
- `scripts/gate-run.sh stop <id>` interrupts the run, kills its processes and removes its containers, networks and volumes. On a completed run whose cleanup failed, `stop` retries the Docker removal and exits 1 while it still fails.
- Output and result are in `rust/target/gate-runs/<id>/`: `log` (stdout and stderr), `state`, `exit` (the command's own code), `cleanup` (`ok` or `failed`, kept apart from `exit`; `status` shows it), `cleanup.log`.

Cleanup touches only the run's own session and the containers its `docker` shim labelled `octipus-gate-run=<id>`, never another run's. The shim runs each `docker create`/`network create`/`volume create`/detached `run` in its own session under a shared lock on `creates.lock`; cleanup takes that lock exclusively, so `cleanup=ok` is written only after every in-flight create returned and the final inventory was empty (`GATE_CLEANUP_CREATE_WAIT`, default 120 s, else `failed` and `stop` retries). `scripts/gate-run.test.sh` checks success, failure, interruption, a killed supervisor and two concurrent runs.

### Run the full suite once per item state, not once per stage (D11)

- **Implementation:** run `cargo fmt`, `clippy` and the tests of the crates you changed (`cargo nextest run -p <crate>`). Do not run the full workspace.
- **Testing:** run the full gate set once. Record it in your handoff under `## Gate record`: the `HEAD` commit, every command, its exit code and the test counts.
- **Code Review, Address Review, QA Validation:** if `git rev-parse HEAD` equals the commit in the latest `## Gate record` and all its exits were 0, reuse that record and do not rerun the full workspace suite or the full conformance compare. Rerun only `cargo fmt --check`, `clippy` and the tests of the crates the item changed, plus any test you need to check a specific finding. If `HEAD` moved, rerun the full gate once and write a new `## Gate record`.
- The pipeline's post-merge gate still runs the full suite on the merged tree, so nothing merges unchecked.

Conformance gates run from `conformance/`: `npm test`, `npm run lint`, `npm run typecheck`, `npm run coverage`.

The Node reference is not part of the product tree: `conformance/scripts/node-reference.sh` (run by `lane-setup.sh` and the `pretest`/`pretypecheck` hooks) checks out the pinned commit with the full Node backend as a detached, gitignored git worktree at `conformance/node-reference/` (override the location with `OCTIPUS_NODE_REFERENCE`, the commit with `OCTIPUS_NODE_REFERENCE_REF`), links or installs its `node_modules` and builds its `mcp-server/dist`. Every Node start, Node source import and TypeScript peer in `conformance/` and in the Rust parity tests runs from there (Rust tests: `node_reference()` / `in_node_reference()` in `rust/crates/octipus-db/tests/common/node_reference.rs`); run the script before the Rust gates, or the parity tests that skip without Node skip.

## Dark socket switch: `OCTIPUS_RUST_DARK_GROUPS`

`octipus-api` serves the socket groups named in `OCTIPUS_RUST_DARK_GROUPS` (comma list, default empty) natively, without touching `native-routes.json`: `gateway` mounts `/gateway`, `ws` mounts `/ws/browser-bridge` (module `rust/crates/octipus-api/src/gateway/`). Unset, both stay proxied to Node. A dark group needs the native database; a non-upgrade request, or a configured artifact host, still goes to Node. Parity tests: `tests/gateway_protocol_parity.rs` (all 26 c2s shapes against zod), `tests/gateway_socket_parity.rs` (auth, budget, rate limit, subscriptions against Node's `GatewayHub`), `tests/gateway_ws.rs` (replays `conformance/baseline/25-gateway-ws.json` over real sockets). Re-record their fixtures with `RECORD_GATEWAY_PROTOCOL_FIXTURE=1` / `RECORD_GATEWAY_SOCKET_FIXTURE=1` only when the Node side changes.

## Pipeline walker: serial and lane paths

`rust/crates/octipus-agent/src/pipeline_walk.rs` has two execution paths for plan items: the serial walker and parallel lanes (`run_lanes` / `walk_lane` / `merge_lane`, module `pipeline_lanes.rs`), merged into `rust-port` at `c737ecd9`. Lanes are the Rust side of the parallel pipeline feature that is also live in Node (`src/core/agent/pipeline-lanes.ts`, upstream `8d5b391c`). Any item that changes the walker must keep both paths equal: a gate, checkpoint, approval, decision, budget or skip rule added to one path is added to the other, with a test in `tests/pipeline_lanes.rs` next to the serial or parity test. Do not port the lane feature again; read the "Parallel plan-item lanes" section of `docs/plans/rust-port-plan.md` first.

## Parallel plan-item lanes (from 30 Nov 2026)

Pipeline `1b1a42d5` runs up to 3 plan items at once, each in its own git worktree, merged one at a time with the gates rerun on the merged tree. Each item declares `touches`; the scheduler only runs items side by side when their `touches` do not overlap.

- **Stay inside your item's `touches`.** A change outside them may conflict at merge; the item is then redone serially, which wastes a whole loop.
- **Handoffs go to `docs/handoffs/<first 8 chars of item id>.md`, one file per item.** Do not append to `docs/plans/rust-port-plan.md` or any other file under `docs/plans/`: that directory runs alone, and writing there from a lane breaks the parallel run. New Octipus defects go into your handoff under a "Known-issue candidates" heading; the coordinator moves them into `docs/plans/octipus-known-issues.md`.
- **Do not re-record conformance baselines** (`conformance/baseline/`, `*baseline*.json`) in a lane item unless the item's `touches` declares `conformance-baseline`.
- **Build output stays in your worktree** (`rust/target` there). Do not point `CARGO_TARGET_DIR` at the main checkout's `rust/target`.

## Leave nothing behind (user standard, 3 Dec 2026)

Every test and every stage cleans up what it starts, also when it is cancelled or times out.

- Docker containers and networks created by tests carry the label `octipus-rust-test=1` and, when `OCTIPUS_LANE_ID` is set, also `octipus.lane=$OCTIPUS_LANE_ID`. Remove them in the test's teardown; do not rely on `Drop` alone.
- Processes a test starts (Node backends, Chromium, fake providers, `tail -F` log followers) are killed when the test ends, including on panic and timeout.
- Before a stage reports, check that it left nothing running: `docker ps -a --filter label=octipus.lane=$OCTIPUS_LANE_ID` must be empty and no process may still reference this worktree.

## Follow-up items: only when they block (user decision, 3 Dec 2026)

The plan grew faster than it closed (60 items added vs 43 settled between 1 and 3 Dec). From now on:

- **Add a plan item only if this item's own acceptance criteria cannot be met without it** (a real prerequisite or a defect that breaks a required gate). Name the criterion it blocks in the item's detail.
- **Everything else is parked, not queued:** flakes that do not fail a required gate, parity nits, hardening ideas, refactors, "nice to have" coverage. Write them in your handoff (`docs/handoffs/<id8>.md`) under a `## Parked follow-ups` heading, one line each with the file or test it concerns. The coordinator collects them after the cutover.
- **Before adding an item, check the plan for one that already covers it** and reference that id instead of creating a duplicate.
- A scope cut on your own item (partial close) goes to an already existing owner item, never to a new one, unless no owner exists and the cut blocks a later gate.

## No Node.js, ever (D14, user decision 15 Dec 2026)

The port exists for security. Nothing may stay in Node.js, and nothing may fall back to it.

- "Keep it in Node", "stay proxied", "hand over to Node per request" and "close on what is native and leave the rest in Node" are **not valid outcomes** for any item, question or partial close. Do not offer them as options.
- Every route, WS frame, tool, runner and background job must be served natively in Rust before 6b. A partial close may only move unfinished scope to a named Rust owner item; the scope must still end native.
- Per-request hand-overs (`to_node`, space-scope or bodyless-POST fallbacks, `not_ported` answers that proxy) count as unfinished scope, not as done. 6b removes the proxy and every hand-over path; after 6b no code path may reach a Node process.
- No Node.js runtime dependency in the Rust backend or its Docker image (no `node` binary, no npm package called at runtime). Node stays only as the conformance reference in `conformance/` and is not shipped.

## Phase 4 scope: no native-vs-record-only questions (D13, user decision 7 Dec 2026)

The owner answered this question for all of Phase 4 ("4f-3 3. same for all phase 4"). When a Phase 4 item (4f-4, 4f-5, 4g and any later Phase 4 item) cannot switch a route group to Rust because that group needs a pending prerequisite (the native gateway hub 3j-3 `1bcb2442`, the agent/gateway routes 3k-2 `c9764a53`, an upstream Node switch or another pending item), do not raise a decision. Instead:

- switch to Rust everything that can be switched now, with Node and Rust zero diff twice;
- record the blocked groups against Node (scenarios, baselines, two clean Node compares) and leave them proxied to Node;
- add one follow-up item "<id> native flip (parked: after <prerequisites>)" with `dependsOn` on those prerequisites, placed before the Phase 4 gate, and name it in the handoff;
- do not build temporary Node bridges that exist only until cutover, and do not port the prerequisite inside the item.

Review and QA judge the item against this narrowed scope.

QA under D13: if an item's acceptance still says a group must be "native" but the handoff shows that group recorded against Node and parked in a named follow-up item under D13, that criterion counts as met in its D13 form. Do not fail QA on the literal wording; fail only if the recording, the compares, the gates or the follow-up owner are missing.
