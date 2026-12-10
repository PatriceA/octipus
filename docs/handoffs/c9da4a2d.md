# c9da4a2d — Dark root prompt composition and tool registration for AgentService turns

## Scope

The Rust `AgentService` now composes a personal root turn the way Node's
`runRootAgent` does (dark port, no `native-routes.json` change):

- `rust/crates/octipus-agent/src/service/compose.rs` ports the `PromptBuilder`
  tiers with `freezeDrift`, `splitBasePrompt`, part categorization, the
  `withoutOffModules` filter for `<!-- module:x -->` and `<!-- cap:x -->`
  markers, the default persona block, the delegation policy, output and spoken
  directives, the workspace listing, `selectCoreToolIds`,
  `stickyCoreToolIds`, `selectLane`, the composition measurement
  (`promptComposition`, chars/4) and the native conversation prefix
  fingerprint. `ComposingFactory` implements `RootAgentFactory` with it.
- `src/service/root_tools.json` is the root's registered tool set recorded
  from Node by `tests/root-tools-peer.ts` (142 general-role tools, the
  discovery pair, the lite or full meta-tools, `capabilities`, the worker
  globals and `codemode`). The root advertises the same 15 definitions Node
  advertises on a fresh install (codemode compaction and the `requires`
  capability filter are ported); the registered count is 153 as in Node.
- `AgentService::run_turn` stores `promptContext` and `promptComposition` on
  the user row, patches the session context (`toolGroups`, `staticPrompt`),
  sets the turn's topic to the selected lane, writes the
  `native_conversation` snapshot after a successful turn, and records the
  context fill that `session.stats` publishes as `contextTokens` and
  `contextWindow`.
- `SessionStore` gains `MessageCursor` (id and createdAt from
  `create_message`) and `patch_context_if_generation`.
- `tests/agent_service_pg.rs` compares messages, sessions and agents rows with
  Node's without the `promptComposition`, `promptContext`, `context`,
  `native_conversation` and `topic` exclusions (clocks are masked; the
  fingerprint is checked as 32 hex then masked). Only `agents.duration_ms`
  stays excluded, as before.
- `tests/agent_service.rs` drops the `without_context_fill` cut: the
  Node-recorded chat and steer replays run on `ComposingFactory` and match
  Node's `session.stats` including `contextTokens` 6976 and 6937. The steer
  replay strips the two composition keys from the stored rows because Node's
  recorder (`agent-service-record-peer.ts`) strips them from its fixture; the
  test asserts that the keys are present and checks the token total.

## Deviations from Node

- Tool executors are not wired: every catalog tool answers
  `Tool "<name>" is not available on this backend yet.` until its group's
  native handler replaces the entry. Definitions, advertisement and
  measurement match Node.
- The native conversation snapshot stores the user message and the final
  assistant reply, not tool-call intermediates.
- No history sections are measured (`historyTokens` 0); the ported turns
  start with an empty history, as the recorded ones do.
- The decision-model lane path, the small-model capability cap, spaces, dev
  mode, memory recall, inline UI and learned skills are not ported. The
  persona is the default preset only.
- The context-fill map keeps the last 200 sessions (Node keeps one entry per
  live session).

## Implementation verification (retained)

`HEAD` before commit: `b430853c` (changes in the commit that adds this file).
Run from `rust/`, `OCTIPUS_LANE_ID=c9da4a2d`:

| Command | Exit | Result |
|---|---|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-agent --no-fail-fast` (run `20261208T204410Z-2139483-9839`) | 0 | 347 passed, 7 skipped, cleanup ok |

The full workspace suite was not run (implementation stage, D11).

## Known-issue candidates

Testing confirmed narration-order gate blocker 700073d6; see the Testing findings and final Gate record below.

## Parked follow-ups

- `src/service/compose.rs`: wire native tool executors per tool group as their ports land (owner: the tool-group port items).
- `src/service/mod.rs`: native conversation snapshot without tool-call intermediates.
- `src/service/compose.rs`: decision-model lane selection, small-model capability cap, spaces, dev mode, memory recall, inline UI and learned skills sections.
- `src/service/compose.rs`: persona presets other than the default.
- `tests/agent-service-record-peer.ts`: re-record the steer rows with the composition keys masked instead of stripped, so the replay compares them too.

- QA: room leave/resource assertion and socket-frame timeout observed in run `20261208T211318Z-3747586-29180`; both pass in correctly isolated run `20261208T220051Z-2110282-25856`. Item `2aed5b5b` skipped/parked, not claimed fixed.
- QA: pool-queue test failed at `migrate_pg.rs:657` with `Connect(PoolTimedOut)` in run `20261208T214002Z-1069775-29839`, but passes in the correctly isolated run. Item `6366dea9` skipped/parked.
- QA: hidden-selector 100 ms timeout and duplicate CLI approval-timeout cancellation observed in run `20261208T214002Z-1069775-29839`; both pass in the correctly isolated run. Item `cd7b586e` skipped/parked. Preserve these observations; no production fix was made.
- QA: `swarm_worktree::cancelled_create_releases_ownership_and_tree_is_recoverable` once returned `[]` instead of `["cancel1"]` in the interrupted setup run; later runs pass. Parked, not queued.
- QA: `npm ci` in `conformance/` reported one critical audit finding. Package/advisory details were not investigated or changed in this item.
- Gate storage has existing owner `35dd4387`. Durable test temp storage must be short enough for Unix sockets and outside a Git checkout; creating it in `rust/target` or the checkout changes fixture behavior.

## Earlier Testing attempt: scope and findings

That attempt ended without a QA commit while the required gates failed. The continuation below records the delivered test patch and fresh verification; earlier failures remain evidence, not current success claims.

Six deterministic regression tests were added:

- `tests/root_composition_edges.rs`: checkpoint invalidation; immutable session-policy changes and malformed caches; retired/invalid sticky group IDs; inclusive lane confidence floor and NaN fallback; capability filtering, duplicate capabilities, and catalog immutability.
- `tests/agent_service_pg.rs`: UTF-16 workspace-prefix padding at short/exact/overlong boundaries, including Unicode. The live PG fixture now uses a canonical, short checkout-local temporary directory and checked padding, independent of a long `TMPDIR`. This fixes the observed unsigned subtraction overflow (severity **Medium, test harness**) without removing any row comparisons.

Acceptance status:

1. PG messages/sessions/agents comparisons include prompt composition/context, native conversation, and topic: **met**. `a_chat_send_turn_writes_nodes_rows` passes; comparison exclusions remain unchanged by this stage. Both Node-recorded chat/steer replays pass, including the context-fill stats.
2. fmt/clippy/deny/nextest-agent all exit 0: **not met**. Formatting, clippy and deny pass, but the latest standalone agent suite fails an existing narration-order assertion.

Severity **Major (gate blocker)**: `agent_persist_pg::swarm_events_and_narration_reach_the_hub`, `tests/agent_persist_pg.rs:915`. The correctly isolated full run reproduces:

```text
left: ["general arm returned.", "Octipus dispatches a general arm. to handle this."]
right: ["Octipus dispatches a general arm. to handle this.", "general arm returned."]
```

Prerequisite `700073d6-b9ed-42c1-94ad-7fc62e3b8c65` owns the investigation/fix. Original persistence owner `bc9cb17d` is done; no pending duplicate was found. This is a gate failure, not a missing tool/service or a policy denial. The coordinator must make c9da4a2d wait for this prerequisite before retrying Testing.

## Earlier Gate record

Tested implementation HEAD: `612bb77c4d22bcec3ed73894c3cb53c0ac3b590a`, plus the staged two-file test patch. No production source, native-route registry, or conformance baseline changed.

- Staged test tree: `fde595451a94b33a885e9a3dc85c185c618e1d89`.
- Test patch: `docs/handoffs/c9da4a2d-tests.patch`.
- Durable patch blob: `282d19a0c2323338e48bcc8ef32659ad5b7560b5`, protected by local ref `refs/qa/c9da4a2d-tests-282d19a0`.
- `git apply --check --reverse docs/handoffs/c9da4a2d-tests.patch` exits 0: patch matches the current applied test changes. This is a recovery artifact, not a commit.

All Rust commands run from `rust/`, with `OCTIPUS_LANE_ID=c9da4a2d`. Long test commands use `scripts/gate-run.sh start -- ...`; exits below are the recorded child exits, not the start command's 0.

| Child command | Exit(s) | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0, 0, 0, 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0, 0, 0, 0 | Finished dev profile |
| `cargo deny check` | 0, 0, 0, 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run --workspace --no-fail-fast`, run `20261208T204747Z-2335629-11597` | 100 | 1883 passed, 18 failed, 43 skipped; command-scoped temp path deleted and Node bridge absent |
| `cargo nextest run -p octipus-agent --no-fail-fast`, run `20261208T211017Z-3553598-10820` | 0 | 352 passed, 7 skipped; before the additional PG padding regression |
| `cargo test -p octipus-agent --test agent_service benchmark_in_memory_chat_send_completion -- --nocapture` | 0 | 1 passed, 22 filtered; 100 turns, total_us=1642882, median_us=1649, p95_us=6759 |
| `cargo nextest run --workspace --no-fail-fast`, run `20261208T211318Z-3747586-29180` | 143 | Intentionally interrupted after the ineffective tool-level TMPDIR override was diagnosed; cleanup ok |
| `cargo nextest run --workspace --no-fail-fast`, run `20261208T211600Z-3908466-7795` | 143 | Intentionally interrupted to fix PG fixture padding overflow; cleanup ok |
| `cargo nextest run -p octipus-agent --test agent_service_pg --no-fail-fast`, run `20261208T211840Z-4011841-12600` | 100 | 1 passed, 1 failed: noncanonical parent measured 98 UTF-16 units |
| Same PG command, run `20261208T211946Z-4035346-23389` | 0 | 2 passed, 0 skipped after canonicalizing the checkout root |
| `cargo nextest run --workspace --no-fail-fast`, run `20261208T212040Z-4050344-8804` | 100 | 1884 passed, 23 failed, 43 skipped; nested checkout temp caused socket-length and fixture-context failures |
| `cargo nextest run -p octipus-tools --lib --no-fail-fast -E 'test(an_exited_browser_is_dead_before_the_handler_notices) \| test(polling_releases_every_remote_handle) \| test(shutdown_reaps_a_browser_that_cannot_acknowledge_close) \| test(indexes_a_plain_directory)'`, run `20261208T212920Z-371079-6990` | 0 | 4 passed, 205 skipped with a short temp path |
| `cargo nextest run -p octipus-agent --no-fail-fast`, run `20261208T213224Z-577870-7623` | 100 | 352 passed, 1 failed, 7 skipped: narration order |
| `cargo nextest run --workspace --no-fail-fast`, run `20261208T214002Z-1069775-29839` | 100 | 1900 passed, 7 failed, 43 skipped; worktree-local temp contaminated filesystem/Git fixtures |
| `cargo nextest run -p octipus-tools --test filesystem_parity --test git_parity --no-fail-fast`, run `20261208T215851Z-2054848-4532` | 0 | 14 passed, 2 skipped using runtime-created system temp; QA child exit=0 |
| `cargo nextest run --workspace --no-fail-fast`, run `20261208T220051Z-2110282-25856` | 100 | Summary [990.242s] 1907 tests run: 1906 passed (20 slow), 1 failed, 43 skipped; QA child exit=100; sole failure is narration order |

The first long monitoring call failed with `Execution timed out after 300000 ms`; the detached run continued, and its actual exit 100 was recovered from its retained exit record. Later monitoring used short status reads.

The final, isolated invocation is:

```sh
scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP python3 target/qa-c9da4a2d/run_with_temp.py cargo nextest run --workspace --no-fail-fast
```

The disposable wrapper (kept in `rust/target/qa-c9da4a2d/run_with_temp.py`) is:

```python
import os
import subprocess
import sys
import tempfile

with tempfile.TemporaryDirectory(prefix="oq-") as test_tmp:
    for name in ("TMPDIR", "TEMP", "TMP"):
        os.environ[name] = test_tmp
    result = subprocess.run(sys.argv[1:], check=False)
    print(f"QA child exit={result.returncode}", flush=True)
sys.exit(result.returncode)
```

This chooses temp storage through the language runtime, keeps it alive for the detached child, avoids enclosing Git repositories and long socket paths, and removes it when the child returns. No cancellation claim is made for this temporary wrapper; permanent supervisor integration belongs to `35dd4387`.

From `conformance/`:

| Command | Exit(s) | Evidence |
|---|---:|---|
| `npm test` | 0, 0 | 394 tests, 394 pass, 0 fail, 0 skipped in both runs |
| `npm run lint` | 0, 0 | Checked 93 files; no fixes |
| `npm run typecheck` | 1, then 0 | Initially missing `@modelcontextprotocol/sdk/client/index.js` and `client/stdio.js`; local `npm ci` fixed setup |
| `npm run coverage` | 0, 0 | HTTP 635/797 (79.7%); c2s WS 26/26; s2c WS 24/24; MCP 88/88; native-group gate passes |

Setup commands: `npm ci` in `mcp-server/` exits 0; `npm run build` there initially exits 2 (missing SDK), then exits 0 after install. `npm ci` in `conformance/` exits 0. No container runner was registered; the authorized host shell was used for these setup operations. No lockfile or dependency manifest changed.

Coverage here is contract/scenario coverage, not Rust line coverage. Rust line coverage was not measured. The benchmark is observational and uses an in-memory scripted model, not a production latency claim. No new live conformance compare or full-stack web E2E was run for this dark test-only item.

Cleanup: all 12 stage-owned detached runs record cleanup=ok. docker ps -a --filter label=octipus.lane=c9da4a2d --format "{{.ID}} {{.Names}} {{.Status}} exits 0 with empty stdout. pgrep -f -- /home/patrice/.octipus/worktrees/lane-c9da4a2d-14f8a96a exits 1 with empty stdout (no matching processes). Task scratch q/ and rust/target/qa-c9da4a2d/tmp were removed; the reusable wrapper and retained gate logs remain. No arena or other-lane containers were touched..

## Earlier resume instructions (superseded by continuation below)

Run prerequisite `700073d6` first and preserve/apply this test patch if the lane is recreated. Retrieve it with `git show refs/qa/c9da4a2d-tests-282d19a0` if needed; check whether it is already applied before applying again. The coordinator must wire the dependency rather than immediately retry this blocked Testing stage.

After the prerequisite lands, rerun the Rust gate set on the resulting HEAD with correctly isolated, short-lived test storage, record exits/counts, then commit the test files and updated handoff on the lane. Never push or perform GitHub actions. The native registry remains unchanged.

## Testing continuation — 2026-12-08

The continuation preserves the six regression tests above and the PG fixture
padding fix. No production source, Node fixture, row-comparison exclusion or
native route changed. The test deliverable is committed as explicitly required
by the Testing-stage instruction; a test commit does not turn a failed workspace
gate into a passing QA verdict.

Fresh checks from `rust/`:

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | Empty stdout/stderr |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile in 0.59s |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |

Fresh checks from `conformance/`:

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` | 0 | 394 tests, 394 pass, 0 fail, 0 skipped |
| `npm run lint` | 0 | Checked 93 files; no fixes applied |
| `npm run typecheck` | 0 | tsc completed without diagnostics |
| `npm run coverage` | 0 | HTTP 635/797 (79.7%); c2s 26/26; s2c 24/24; MCP 88/88; native-group gate passes |

Rust line/branch coverage was not measured. The earlier 100-turn in-memory
benchmark remains observational evidence from the same test patch; it was not
repeated merely to add a new measurement. No live conformance compare or
full-stack web E2E was run for this dark, scoped test item.

New **Major (workspace gate blocker)**: detached run
`20261208T222604Z-3495560-16780` fails
`octipus-db::cancellation::failed_removal_falls_back_to_reaper` at
`crates/octipus-db/tests/cancellation.rs:138` after 64.35s:

```text
removing test container octipus-rust-db-test-rmfail-4190136 failed (exit status: 1:); falling back to its reaper
octipus-rust-db-test-rmfail-4190136 left behind
```

This test injects an explicit removal failure with `false`; the failed assertion
checks that the fallback reaper removed its container. No root cause or fix is
claimed. Existing plan items were checked; new prerequisite
`30ca53b4-cfd7-4893-8c40-fb58f8417299` owns investigation and deterministic
cleanup verification. Item `35dd4387` still owns temporary-storage lifetime.
Narration-order test `swarm_events_and_narration_reach_the_hub` passes this
continuation, but earlier failures remain with `700073d6`; that defect is not
claimed fixed.

Monitoring correction: `gate-run.sh wait` accepts seconds. A monitor accidentally
started with `50000` was terminated with SIGTERM; only its waiter PID was killed.
The detached test supervisor continued. Subsequent status reads were short; no
test cancellation or lost test exit is inferred from that monitor's SIGTERM.

## Superseded Gate record (06fbd055, failed on 30ca53b4)

Implementation HEAD: `612bb77c4d22bcec3ed73894c3cb53c0ac3b590a` plus the staged
test changes in `agent_service_pg.rs` and `root_composition_edges.rs`. No test or
production source changed while these gates ran. The documentation-only edits
record results and preserve earlier failures.

From `rust/`, `OCTIPUS_LANE_ID=c9da4a2d`, using the retained temporary-directory
wrapper documented above:

```sh
scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP python3 target/qa-c9da4a2d/run_with_temp.py cargo nextest run --workspace --no-fail-fast
```

Run `20261208T222604Z-3495560-16780`: child exit **100**, cleanup **ok**.

```text
Summary [1351.337s] 1907 tests run: 1906 passed (246 slow), 1 failed, 43 skipped
FAIL octipus-db::cancellation failed_removal_falls_back_to_reaper
QA child exit=100
```

All six added regression checks pass. The live PG comparison
`a_chat_send_turn_writes_nodes_rows` passes with the composition/context,
native-conversation and topic comparisons intact. Both
`replays_the_node_recorded_chat_send_turn` and
`replays_the_node_recorded_steer_into_a_running_turn` pass, including the
context-fill `session.stats` fields. The sole full-workspace failure is the
fallback-reaper test above, outside this item's prompt-composition scope.

The fresh fmt/clippy/deny and conformance commands and exits are recorded in the
continuation tables immediately above. This is a **failed workspace Gate
record**, not authorization to merge or flip routes. Land the relevant gate
prerequisites and rerun once on the changed state; do not retry an unchanged
workspace until it happens to pass. No user decision, missing service or policy
denial prevents running the checks.

Agent-only acceptance command, from the same `rust/` directory and environment:

```sh
scripts/gate-run.sh start -- env -u TMPDIR -u TEMP -u TMP python3 target/qa-c9da4a2d/run_with_temp.py cargo nextest run -p octipus-agent --no-fail-fast
```

Run `20261208T224923Z-831304-27810`: child exit **0**, cleanup **ok**.

```text
Summary [51.045s] 353 tests run: 353 passed, 7 skipped
QA child exit=0
```

Acceptance verdict: both current item criteria are met (PG comparisons intact;
fmt/clippy/deny/agent nextest exit 0). The additional required full workspace
gate is **not met** because of prerequisite `30ca53b4`. The passing narration
test in these runs does not erase the earlier failing evidence for `700073d6`.

Cleanup verification: `docker ps -a --filter label=octipus.lane=c9da4a2d
--format "{{.ID}} {{.Names}} {{.Status}}"` exits 0 with empty stdout.
`pgrep -af -- /home/patrice/.octipus/worktrees/lane-c9da4a2d-14f8a96a`
exits 1 with empty stdout (no matching processes). Both new run supervisors
report cleanup=ok. No arena or other-lane resources were removed.

Next stage: review the committed six-test patch and the PG fixture fix. Preserve
the failed full-workspace record and prerequisite `30ca53b4`; require a green
workspace gate after its fix before merge/cutover. Keep earlier narration-order
evidence with `700073d6`. Do not change the native registry, re-record fixtures,
weaken comparisons, push branches or perform GitHub actions.

## Gate record

HEAD `cd0f29bb`: lane commits `612bb77c` and `06fbd055` with `rust-port` at
`509a1e99` merged in. That merge brings the prerequisite `30ca53b4` reaper fix
into the lane, so the gate runs on the tree the lane will land on. The merge
was clean and changed no file of this item. All commands ran from `rust/` with
`OCTIPUS_LANE_ID=c9da4a2d`.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `scripts/gate-run.sh start` (`cargo nextest run --workspace --no-fail-fast`), run `20261210T060355Z-2251940-32478` | 0 | `2089 tests run: 2089 passed (3 slow), 44 skipped`, cleanup=ok |

In that run, `octipus-db::cancellation failed_removal_falls_back_to_reaper`
passed, along with every `agent_service_pg` and `root_composition_edges` test.
The workspace gate failure that blocked the merge is gone, so the superseded
record above no longer applies. Afterwards,
`docker ps -a --filter label=octipus.lane=c9da4a2d` was empty and the worktree
was clean.
