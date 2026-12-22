# 3j-3b-6c Dark hosted artifact pages — partial close

Item `e1e63bfa-a088c7ff`. Lane `lane-e1e63bfa-a088c7ff`, base `a76f76cd`.

## What landed

- **Hosted pages, dark** (`rust/crates/octipus-api/src/routes/artifact_pages.rs`). `OCTIPUS_RUST_DARK_GROUPS` group `a` mounts `/a/{slug}`, `/embed`, `/export/{exportId}`, `/data/{sourceName}`; group `__artifacts__` mounts the same four under `/__artifacts__/a`. All requests run behind the Node pipeline (module gate, auth, artifact-host rule). Ported from `src/api/routes/artifact-pages.ts`:
  - `authorizeForRequest`: viewable by slug for a signed-in user (personal workspaces, then non-guest space memberships), share-link token, then public by slug.
  - Outer page with its CSP and `cross-origin-opener-policy`; the session entry page (`entry-page.ts`) for an anonymous navigation without `?t=` or `X-Octipus-Artifact-Entry: 1`.
  - Embed: version template or built-in template, data bus of source snapshots, template render, viewer token (5 min, `slid` from a share link), bundle inlined under its SHA-256, SDK script and gateway meta, header CSP with `sandbox allow-scripts`.
  - Export: authorization and `Export not found`.
  - Data read with the viewer token (`artifactIdClaimedBy` + `authorizeArtifactViewerToken`), using the process-wide `VIEWER_REVOCATIONS`. Revocations made by the dark REST group now apply to Rust-served pages.
  - Per-IP token buckets (`a:`, `embed:`, `export:` 30/1 s; `data:` 60/2 s) and `recordArtifactView` (`last_viewed_at`, at most hourly per artifact, not awaited).
- `octipus-artifacts/src/page.rs`: page documents and stylesheets (`ARTIFACT_BASE_CSS`, `ARTIFACT_OUTER_CSS` with the theme tokens), entry page, `RateLimiter`, `resolve_bus_path`. A unit test compares the outer page and entry page to the Node recording in `conformance/baseline/54-artifacts-recording.json`.
- `octipus-artifacts/src/source.rs`: `parseRss` and `applyJsonPath`.
- **Native rss/http refresh** (`routes/artifacts.rs` `refresh_source`): `fetch_guarded` with the SSRF guard (5 redirects), http method/headers/body/`jsonpath`, credential-template refusal for headers, JSON or text by content type, then the snapshot insert, `last_status = 'ok'`, the `artifact.data_updated` gateway event, and pruning to 50 snapshots.
- **Gateway viewer sign-in** (`gateway/backend.rs` `authorize_artifact_viewer`): previously an internal error, it now verifies `artifact_token` against the same key and revocations.

## Hand-over to Node (parity by delegation, owner `528f474a`)

These requests go to Node through `hand_over` until their engines are ported:

- an embed of an artifact with `artifact_widgets` or `artifact_transforms` rows, and an export of an artifact with `artifact_exports` rows (the toolbox);
- `POST /api/artifacts` and `PUT /api/artifacts/{id}` whose `htmlTemplate` carries JS (the esbuild bundler);
- `POST /api/artifacts/{id}/refresh` when the artifact has a `tool`, `mcp` or `toolbox` source, or when an egress policy is active (tool registry, MCP bridge, collectors, policy judge);
- `POST /api/artifacts/{id}/agent-refresh/run` (the research worker).

These are Node-equal, because Node answers them, but they are not native. Plan item `528f474a` (3j-3b-6d) owns porting them and blocks the cutover `2e2e9836`.

## Deviations (ponytail markers)

- `artifact:viewed` / `artifact:data_refreshed` lifecycle-bus events are not emitted: Node's bus has no listeners.
- Rust-served page views do not feed Node's in-process `getLastViewMs`. Node's `artifact:refresh` task wake-gate (the task runs in Node) therefore treats artifacts viewed only through Rust as idle and skips their scheduled refresh. Owner `528f474a`.
- An http source's error `http <status>: <statusText>` uses the canonical reason phrase instead of the server's.
- `applyJsonPath` array indices are decimal only (`Number("1e0")` is not matched).
- The view-throttle map clears itself once it reaches 10,000 entries; Node evicts the oldest entry instead.
- An export or a widget added between the hand-over check and the handler is answered natively: `Export tool not registered` (500), or an embed rendered without its widgets.

## Gate record

Code commit `3d97e37c`. Run from `rust/` unless noted; TMPDIR `/home/patrice/octi-qa-e1e63bfa`. This is the implementation stage, so per D11 only the changed crates' tests ran.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy -p octipus-api -p octipus-artifacts --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-api -p octipus-artifacts --no-fail-fast` (gate run `20261210T185338Z-3976235-2278`) | 0 | 641 tests run: 641 passed, 3 skipped |
| `cargo nextest run -p octipus-api --test artifacts_dark` | 0 | 6 passed, including `dark_pages_serve_embeds_and_viewer_reads` |
| `cargo build --release --bin octipus` (gate run `20261210T182608Z-3862032-17020`) | 0 | release profile |
| Rust compare, `OCTIPUS_RUST_DARK_GROUPS=artifacts,gateway,a,__artifacts__` (gate run `20261210T183056Z-3903771-29312`) | 1 | `✓ 54-artifacts-recording.json`; 26 ✓, 29 ✗ |
| Same compare, second run (gate run `20261210T185642Z-4096528-25060`) | 1 | `✓ 54-artifacts-recording.json`; 26 ✓, 29 ✗ |

The two compare runs exit 1 because of recordings 18–46, which are served by Node in this configuration. The first difference is in 18-chat: `promptComposition.sections[7].chars` is 1035 in the baseline and 1005 in the run. Recordings 19–46 follow with id-numbering cascades. The pages (`/a`, `/__artifacts__`) appear only in recording 54, and 47–54 all pass. The previous stage recorded the same scenario family as host drift in a worktree (e261bee9). I did not rerun Node against itself in this worktree, so this attribution is not proven here.

The compare log does not record which requests the front answered itself. That the page routes are native is shown by `artifacts_dark::dark_pages_serve_embeds_and_viewer_reads`: its Node upstream is unreachable, so any proxied page request returns 502, yet the pages return 200. The same test also shows the hand-overs answering 502.

`native-routes.json`, `src/`, `mcp-server/src/` and the baselines are unchanged. After the runs, `docker ps -a --filter label=octipus-rust-test=1` and the lane label filter were empty.

## Known-issue candidates

- Node `artifact:refresh` wake-gate depends on process-local view timestamps (`src/core/artifacts/scheduler.ts` `lastViewedAt`). It is wrong whenever another process serves the pages.

## Parked follow-ups

- `routes/artifact_pages.rs` `to_node`: the toolbox check looks at every artifact with the slug, in any workspace. This is conservative and can send a page to Node unnecessarily.

## Testing stage — 10 December 2026

Added seven tests, without changing route ownership or the Node reference:

- `rust/crates/octipus-api/src/routes/artifacts.rs`: JSON content type and BOM handling, dotted paths preserving false/zero/null, missing paths, text responses, invalid JSON, empty responses, HTTP error precedence, and an isolated 1,000-decode benchmark. Extracted the existing response decoder into `decode_http_source`; guarded transport and decoding behavior are unchanged.
- `rust/crates/octipus-api/tests/artifacts_dark.rs`: share-link embeds under both page prefixes, empty snapshot reads, cross-artifact token refusal, duplicate/missing tokens, live viewer revocation, and isolation of an unrelated artifact. HTTP failures preserve the previous snapshot and persist status; paused sources leave status and last-run time unchanged. A real HTTP/RSS fixture on the existing owned `PublicNet` test bridge exercises guarded fetches, JSON paths, snapshot reads, old-error clearing and asynchronous pruning to 50 snapshots. The listener shuts down on sender drop (also on panic), and is explicitly joined on success; the existing container reaper and gate-run supervisor cover abnormal exits.
- `rust/crates/octipus-artifacts/src/page.rs`: exact refill boundaries, exhausted buckets, route/IP isolation and capacity capping after idle time. Uses an injected clock, no sleeps.

### Launch corrections and earlier results

These are retained failures, not green gates:

- Initial full Rust baseline, run `20261210T192106Z-4167018-23236`, `env TMPDIR=/home/patrice/.octipus/worktrees/lane-e1e63bfa-a088c7ff/rust/target/qa-e1e63bfa/tmp OCTIPUS_LANE_ID=lane-e1e63bfa-a088c7ff cargo nextest run --workspace --no-fail-fast`: exit **100**, cleanup **ok**, 2,149 run, 2,127 passed, 22 failed, 44 skipped. Chromium reported `Socket path too long`; putting fixture repositories under ignored `target/` also invalidated scanner/filesystem fixtures. The owned scratch tree was removed after its runs stopped. Final runs use a short directory outside hidden/ignored trees.
- Filtered test run `20261210T192814Z-260521-8179`, `cargo nextest run -p octipus-api -p octipus-artifacts --no-fail-fast -E "test(http_source) | test(buckets_refill) | binary(artifacts_dark)" --success-output immediate` with the initial TMPDIR: exit **0**, cleanup **ok**, 11 passed, 638 skipped. This predates the last two integration tests. Benchmark: 1,000 HTTP source decodes in 11.403067 ms (observational, no timing threshold).
- `cargo nextest run -p octipus-api --test artifacts_dark --success-output immediate`, short TMPDIR and lane id as below: run `20261210T193015Z-298393-12227` exited **100** (7 passed, 1 failed, cleanup ok). The new test selected the `artifact_source_status` enum as `String` without a cast: `ColumnDecode ... Rust type ... String ... is not compatible with SQL type artifact_source_status`. Fixed the test queries with `last_status::text`. Run `20261210T193144Z-317297-3828` then exited **0**, cleanup **ok**, 8 passed.
- Full Rust run `20261210T193216Z-329541-2244` was deliberately stopped to add the real fetch happy-path test: exit **143**, cleanup **ok**. It is not a full-suite result.
- First Node control, run `20261210T192624Z-170494-28538`, `env TMPDIR=/home/patrice/.octipus/worktrees/lane-e1e63bfa-a088c7ff/rust/target/qa-e1e63bfa/tmp CONFORMANCE_TARGET=node npm --prefix ../conformance run compare`: exit **1**, cleanup **ok**, 30 recordings differ. Prompt section 7 was 1,111 chars vs baseline 1,035; recording 54 differed only in `db.mail_accounts`. This launch does not establish a Rust defect.
- Node control `20261210T193341Z-392657-21991` used `TMPDIR=/home/patrice/octi-qa-e1e63bfa` and was stopped deliberately: exit **143**, cleanup **ok**. Plan records `e491b9ae` and `e58e64d9` document the conformance prerequisite: a **45-character TMPDIR outside hidden directories**. Corrected conformance root: `/home/patrice/octi-qa-e1e63bfa-aaaaaaaaaaaaaa`. Do not re-record baselines or mask prompt metadata to compensate for a different root length.

Prerequisites: `npm ci` in `conformance/`, `npm ci --ignore-scripts` and `npm run build` in `mcp-server/`, each exit **0**. Conformance installation reported `1 critical severity vulnerability`; no dependency changes were made. Release builds `cargo build --release --bin octipus` exited **0**, cleanup **ok**, in runs `20261210T192624Z-170380-14447` and `20261210T192913Z-289403-17693` (the latter includes the decoder extraction).

Plan inspection confirms `c9764a53` now depends on this item. Coordinator must still ensure `528f474a` precedes `2e2e9836`; the latter currently lists no `dependsOn`. Engine delegation and the scheduler view wake-gate remain owned by `528f474a`.

### Node control with the correct temporary-root contract

Run `20261210T193656Z-565042-20411`, from `rust/`:

`env TMPDIR=/home/patrice/octi-qa-e1e63bfa-aaaaaaaaaaaaaa CONFORMANCE_TARGET=node npm --prefix ../conformance run compare`

Exit **1**, cleanup **ok**: **54 recordings match, 1 differs**. In particular, recordings **18–45 and 54 match**. Thus the previous stage's 18-chat prompt-length mismatch and following cascades can be eliminated by matching the documented temporary-root length; no baseline or normalization change is needed for those differences.

The only control difference is recording **46-documents-native**, `http[105]`, `GET /api/scan-folders`: its two response rows are reversed (10 field differences). Reading both recordings and comparing the baseline response with the reversed control response returned `equalAfterReversingControl: true`. No other recording-46 difference was reported. This is observed Node-versus-baseline order variation, not evidence of a Rust artifact-page defect. Baselines remain unchanged.

Plan item **`35f1444c-83f5-474a-944a-b9483f6dce30`**, inserted before `c9764a53`, owns this required whole-run gate instability. The existing document native-flip item `43e5a774` does not specifically own Node-reference ordering. No fix was made outside this item's artifact scope.

Rust compare attempt `20261210T194259Z-815420-20389` was stopped: exit **143**, cleanup **ok**. It put `OCTIPUS_RUST_DARK_GROUPS` in the harness environment, but `run.ts` starts backends with a restricted environment. The actual dark-group compare must inject the switch through `CONFORMANCE_START_CMD`, as in the final gate record. Do not count this interrupted attempt as dark-route verification.

## Gate record — Testing before live differential extension

Tested code commit: **`ab4a632267d968541b83d221f47d75f7d628d3be`**. The full run tested these changes before their commit. This historical record predates the additional live Node-reference assertions; the final gate record is below. All Rust commands run from `rust/`; npm commands below run from `conformance/` unless stated otherwise. The table records command exit codes, not the exit of `gate-run.sh start`.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile` after the final test addition |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `env TMPDIR=/home/patrice/octi-qa-e1e63bfa OCTIPUS_LANE_ID=lane-e1e63bfa-a088c7ff cargo nextest run --workspace --no-fail-fast` | 0 | Run `20261210T193941Z-623320-20637`: **2,156 run, 2,156 passed (2 slow), 44 skipped**, 641.716 s, cleanup **ok** |
| `env TMPDIR=/home/patrice/octi-qa-e1e63bfa OCTIPUS_LANE_ID=lane-e1e63bfa-a088c7ff cargo nextest run -p octipus-api --test artifacts_dark --success-output immediate` | 0 | Run `20261210T193900Z-609970-10246`: **9 passed**, 0 skipped, cleanup **ok**; 100 isolated artifact reads in 1.990927999 s (observational) |
| `npm test` | 0 | **429 tests: 428 passed, 0 failed, 1 TODO**. The TODO prints its known assertion failure at `qa-audit-labels.test.ts:130`; it is not a passing assertion |
| `npm run lint` | 0 | 101 files checked, no fixes |
| `npm run typecheck` | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` | 0 | HTTP **712/797 (89.3%)**; WS **26/26 + 24/24**; MCP **88/88**; native registry gate passes |
| Correct-root Node control, command above | 1 | Run `20261210T193656Z-565042-20411`: 54/55 recordings match, including **54-artifacts-recording**; only scanner-list order in recording 46 differs; cleanup **ok** |

Coverage above is contract-operation inventory, not instrumented Rust line/branch coverage. No instrumented code-coverage percentage or Node/Rust latency comparison is claimed. Full-stack web E2E and live-model evals were not rerun in this item.

### Gateway prerequisite exposed by the real dark compare

Recording `conformance/runs/rust/27-expert-routing-flow.json` contains four failed tests with `waitFor timeout after 120000ms`. Each corresponding `/gateway` stream successfully authenticates, then receives the actual frame:

```json
{"code":"NO_HANDLER","message":"No handler for message type: chat.send","type":"error"}
```

This is the already documented bootstrap prerequisite in `docs/handoffs/d402553c.md`: `chat.send`/`chat.steer`/`chat.interject` remain `NO_HANDLER` until `AppState::gateway_handler()?.set_chat(..)` installs the shared `AgentService`. That document assigns installation to **`c9764a53`**, so no duplicate item or out-of-scope bootstrap fix was added here. The original implementation handoff's blanket attribution of recordings 18–46 to prompt drift is therefore insufficient: matching TMPDIR fixes the prompt drift, while a genuinely native gateway still exposes this separate known prerequisite. Whole-run parity must not be reported green before it is resolved.

### Completed dark-group comparison

Run `20261210T194419Z-874373-4102`, from `rust/`:

`env TMPDIR=/home/patrice/octi-qa-e1e63bfa-aaaaaaaaaaaaaa CONFORMANCE_TARGET=rust "CONFORMANCE_START_CMD=OCTIPUS_RUST_DARK_GROUPS=artifacts,gateway,a,__artifacts__ conformance/scripts/start-rust-front.sh" npm --prefix ../conformance run compare`

Exit **1**, cleanup **ok**: **32/55 recordings match, 23 differ (24–46)**. **`54-artifacts-recording.json` matches with zero differences**; its retained recording has **334 HTTP records, 337 tests passed, zero failed, no crash, no unmatched provider request**, and no WebSocket streams. Recordings 00–23 and 47–54 match. Do not equate this scoped artifact result with a passing whole-run gate.

The first whole-run differences are gateway event counters in recording 24: `activeSubscriptions` 4 vs 1, `replayBufferSessions` 2 vs 0, `totalPublished` 26 vs 0. Recordings 27–28 also expose the `NO_HANDLER` prerequisite above. Remaining differences are retained in the log; they were not individually diagnosed or hidden by normalization. Joint gateway ownership/cutover remains with `c9764a53`, and scanner comparison instability has owner `35f1444c`.

### Live success-path differential extension

Extended `http_and_rss_refresh_store_payloads_and_prune_history` to boot the real Node reference on the same isolated fixture DB and HTTP/RSS server. Both backends return success, equal refreshed counts and equal complete source payloads (JSON-path false value and RSS CDATA/summary); fresh snapshot IDs are not compared. The Node process is explicitly dropped before the listener is stopped and joined.

`cargo clippy --all-targets --all-features -- -D warnings` initially exited **101** for `clippy::used_underscore_binding` when the test began using `_url`. Renamed it `url`; the same clippy command then exited **0**. `cargo fmt --all --check` and `cargo deny check` exit **0** after this extension.

Run `20261210T200510Z-948994-15129`, `env TMPDIR=/home/patrice/octi-qa-e1e63bfa OCTIPUS_LANE_ID=lane-e1e63bfa-a088c7ff cargo nextest run -p octipus-api --test artifacts_dark http_and_rss_refresh_store_payloads_and_prune_history --success-output immediate`: exit **0**, **1 passed, 8 skipped**, cleanup **ok**. The final full-workspace gate below includes this extension and supersedes the earlier test state.

## Gate record — Final Testing state

Code/test commit: **`5213401af06b927c62f5e32a6516d0277961818d`**, following `ab4a6322`. The full gate ran against exactly this code/test tree before committing the test extension. Its production code is identical to `ab4a6322`; the additional commit changes only the successful HTTP/RSS integration test. The final documentation commit changes only this handoff.

From `rust/`:

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Final extension compiles with warnings denied |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `env TMPDIR=/home/patrice/octi-qa-e1e63bfa OCTIPUS_LANE_ID=lane-e1e63bfa-a088c7ff cargo nextest run --workspace --no-fail-fast` | 0 | Run **`20261210T200558Z-953696-17190`**: **2,156 tests run, 2,156 passed (2 slow), 44 skipped**, **636.927 s**, cleanup **ok** |

The live Node/Rust source comparison also passed within this full run (`http_and_rss_refresh_store_payloads_and_prune_history`, 18.661 s). All **9** `artifacts_dark` tests passed. Conformance unit/lint/typecheck/coverage records above remain applicable: these final edits changed Rust test code only.

Acceptance for the implemented slice:

- **Met:** requested dark configuration gives zero diff for artifact recording 54 (337 assertions, 334 HTTP records); successful native HTTP/RSS fetches now have a live Node differential test.
- **Met:** unchanged `native-routes.json`; format, full-workspace clippy, deny and nextest all exit 0.
- **Partial scope remains:** bundler/toolbox/tool/MCP collectors, agent refresh runner and artifact task handlers stay delegated to Node, owned by **`528f474a`**. Agent-refresh parity through delegation does not establish a native Rust runner. The Node-process view wake-gate mismatch is still part of that owner.
- **Whole-run parity remains unmet:** correct-root Node control exits 1 on scanner order (owner **`35f1444c`**); the real dark Rust compare exits 1 on recordings 24–46, including the documented native gateway bootstrap prerequisite (owner **`c9764a53`**). No baseline was re-recorded and no difference was masked.

### Cleanup and frozen paths

Final checks exited **0** with empty output for `docker ps -a --filter label=octipus.lane=lane-e1e63bfa-a088c7ff`, and container/network/volume queries for each final full-test and dark-compare `octipus-gate-run` label. A current-user process audit checked `/proc` working directories and command paths for this worktree, excluding the inspection command's ancestors; result **`[]`**, exit **0**. Its temporary helper was removed. Owned scratch roots (both short and 45-character conformance root, plus the failed initial `target/` scratch tree) were removed after their runs ended. Retained evidence stays under `rust/target/gate-runs/` and `conformance/runs/`.

`git diff --exit-code fad03b42519db0aad3cadf7095dbc836cd9d3ec1 -- rust/crates/octipus-api/native-routes.json src mcp-server/src web conformance/baseline` exited **0**, empty output. No push, issue, pull request or merge was performed.

For future detached runs, recreate the scratch parent before starting. Use `/home/patrice/octi-qa-e1e63bfa` for Rust tests; conformance requires the **45-character** `/home/patrice/octi-qa-e1e63bfa-aaaaaaaaaaaaaa`, and dark switches must be placed inside `CONFORMANCE_START_CMD`. Both directories are intentionally absent after cleanup.

## Address Review — viewer revocation across hand-over, null refresh payloads

Code commit **`21b6ae0d`** fixes both findings of the read-only review at `2b3f2943`.

- **Viewer revocation after a handed-over update** (`rust/crates/octipus-api/src/pipeline/mod.rs`, `routes/artifacts.rs` `before_handed_update`/`after_handed_update`). A `PUT /api/artifacts/{id}` whose template carries a script is answered by Node, and Node's `revokeArtifactViewers` moves only Node's in-process cutoffs. With the `artifacts` group dark, the pipeline now reads the artifact's visibility and deletion state before the hand-over and, when Node answers 2xx and that state changed (or could not be read), applies Rust's `revoke_viewers` (cutoff + gateway viewer close). Title/template-only updates keep tokens, as in Node. Remaining gap, parked: artifact writes made inside Node by agent tools or MCP (not through the Rust front) still move only Node's cutoffs; they vanish when the agent runtime is native (owner `c9764a53` / cutover).
- **Null refresh payload** (`routes/artifacts.rs` `record_snapshot`, `refresh`). A `jsonpath` that misses or a JSON `null` body now fails like Node's NOT NULL `payload_json` insert: 500, no snapshot, source status unchanged. The refresh loop now runs every source before answering with the first failure, matching `Promise.all`.

Regressions in `rust/crates/octipus-api/tests/artifacts_dark.rs`, both against the live Node reference on the same database: `null_http_payload_fails_like_node` (missing path and null body; equal status and body, no writes on either side) and `handed_over_visibility_change_revokes_rust_viewers` (a Rust-issued anonymous viewer token gets 401 after a script-bearing visibility change answered by Node; a title-only script update keeps it). With the fixes reverted, run `20261210T205342Z-1943750-555` exited **100**: both fail (`left: 200, right: 401`; `left: (Some("ok"), 1), right: (Some("pending"), 0)`).

### Gate record — Address Review

`HEAD` code commit `21b6ae0d`. From `rust/`:

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile` |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `env TMPDIR=… OCTIPUS_LANE_ID=lane-e1e63bfa-a088c7ff cargo nextest run -p octipus-api --test artifacts_dark --no-fail-fast` | 0 | Run `20261210T205248Z-1929050-13789`: **11 passed**, cleanup ok |
| `env TMPDIR=… OCTIPUS_LANE_ID=lane-e1e63bfa-a088c7ff cargo nextest run -p octipus-api -p octipus-artifacts --no-fail-fast` | 0 | Run `20261210T205444Z-1949089-18903`: **650 passed, 3 skipped**, cleanup ok |
| Dark compare (command of the final Testing record, `OCTIPUS_RUST_DARK_GROUPS=artifacts,gateway,a,__artifacts__` in `CONFORMANCE_START_CMD`) | 1 | Run `20261210T205846Z-2088804-4860`, cleanup ok: **32/55 match; `54-artifacts-recording` zero diff**; 24–46 differ as before (gateway `NO_HANDLER`/counters, owner `c9764a53`) |

The full workspace suite was not rerun in this stage: the change touches only `octipus-api`, whose full test set ran above. A first compare with `CONFORMANCE_ONLY=artifacts-recording` (run `20261210T205807Z-2085709-30189`, exit 1) is invalid evidence: `CONFORMANCE_ONLY` also limits recording, so the scenario ran without the users earlier scenarios create (`POST /api/modules/enable: 401`). Use the full compare.

## QA Validation — successful agent refresh run (criterion 2)

The earlier evidence for "agent refresh runs produce Node-equal results" covered only refusals (`refresh_unavailable`, shared-space refusal, `BAD_GATEWAY` on an unreachable Node). `handed_over_agent_refresh_run_lands_like_node` in `rust/crates/octipus-api/tests/artifacts_dark.rs` now proves a successful run end to end. The test starts an in-process OpenAI-compatible fake provider (JSON and SSE) and a live Node backend bootstrapped against it (`BOOTSTRAP_PROVIDER=custom-openai`, model row given conformance's `customProvider` metadata). Two personal artifacts get the same instruction through the native `PUT /agent-refresh`. One run goes through the dark Rust front (`artifacts,a,__artifacts__`, which hands `POST /agent-refresh/run` to Node), the other straight at Node.

The test checks the following:

- Both answers are `202 {"status":"started"}`.
- Both owner views, read through the native Rust `GET /agent-refresh` once the run finished, are equal with clocks dropped. Each shows `lastOutcome: "success"`.
- The landed current versions are equal: `html_template`, `css`, `change_summary`, and one version each.
- The dark Rust page `/a/refresh-rust/embed` serves the page Node's research worker landed.

Node's log shows the `research` worker narrowed to exactly `websearch__search` and `websearch__fetch_page` and spawned on `fake-model`. The runner itself stays Node's, by delegation (owner `528f474a`). This test is the parity evidence for that hand-over, not a native runner.

### Gate record — QA Validation

Only `rust/crates/octipus-api/tests/artifacts_dark.rs` changed since code commit `21b6ae0d`, so the Address Review dark compare (run `20261210T205846Z-2088804-4860`: `54-artifacts-recording` zero diff, whole run exit 1 on recordings 24–46, owner `c9764a53`) still applies to the product code. From `rust/`:

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile` |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `TMPDIR=/home/patrice/octi-qa-e1e63bfa cargo nextest run -p octipus-api --test artifacts_dark` | 0 | **12 passed, 0 skipped** |

## QA recheck — mixed-source failure isolation (10 December 2026)

Baseline HEAD: `2dc8c76460076c2d0fc922730a1a6adc7c6965fd`. Extended
`null_http_payload_fails_like_node` in `rust/crates/octipus-api/tests/artifacts_dark.rs`
with a valid HTTP sibling alongside each failing source (missing JSON path and
JSON null body). Both runtimes answer the same 500; the failing source keeps its
status and has no snapshots, while the valid sibling stores the exact JSON
payload and appends one snapshot per invocation. Node's Promise.all can answer
before the sibling write finishes, so the test uses bounded state polling.
Each case uses its own artifact and sources in a disposable database.

No production change or new product defect. The first mixed-source assertion
read Node's state too early; polling fixes the test's timing assumption without
changing backend behavior. Existing tests also exercise successful HTTP/RSS
refresh, pruning at 50 snapshots, successful delegated agent refresh, page and
viewer-token isolation/revocation, permissions, invalid inputs, and rate limits.

### Gate record — QA recheck

All commands below run from `rust/`. Detached runs use `scripts/gate-run.sh
start -- <command>` and retained results, not the supervisor launch exit.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo nextest run -p octipus-api --test artifacts_dark --no-fail-fast --success-output immediate` with TMPDIR supplied through shell tool env | 100 | Run `20261210T215306Z-2267428-23909`: 8 passed, 4 failed, cleanup ok; tool replaced TMPDIR with per-command scratch removed before detached Node fixtures used it (`No such file or directory`, `tests/common/mod.rs:129`) |
| `env TMPDIR=/home/patrice/octi-qa-e1e63bfa OCTIPUS_LANE_ID=lane-e1e63bfa-a088c7ff cargo nextest run -p octipus-api --test artifacts_dark --no-fail-fast --success-output immediate` | 0 | Corrected baseline run `20261210T215343Z-2281745-13090`: 12 passed, 0 skipped, cleanup ok |
| Same command after initial test edit | 101 | Run `20261210T215446Z-2296770-20810`: compilation failed because sqlx has no Value decoder enabled; test now compares JSONB equality in SQL, cleanup ok |
| `cargo fmt --all --check` after initial edit | 1 | New JSON expression needed wrapping; corrected |
| `cargo clippy --all-targets --all-features -- -D warnings` after initial edit | 101 | Same sqlx Value decoder compile error; corrected |
| Same nextest command after compile correction | 100 | Run `20261210T215524Z-2298544-5912`: 11 passed, 1 failed, cleanup ok; Node sibling snapshot was still pending when checked; added bounded polling |
| Same nextest command, final test state | 0 | Run `20261210T215620Z-2315433-20616`: **12 passed, 0 failed, 0 skipped**, 20.249 s, cleanup ok |
| `cargo fmt --all --check`, final state | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings`, final state | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok; dependencies unchanged by later test corrections |

Final benchmark excerpt: `100 isolated artifact reads: 2.588224595s`.
This remains observational, with no flaky timing threshold or Node performance
comparison claim.

Per the preceding stage's explicit reuse instruction, no full-workspace or
conformance rerun: only Rust test code changed. Retained production-code parity
evidence is Address Review run `20261210T205846Z-2088804-4860`: recording 54 zero
diff, whole compare exit 1 on recordings 24–46. Historical conformance gates:
`npm test` exit 0 (428 passed, 1 TODO), `npm run lint` exit 0, `npm run typecheck`
exit 0, `npm run coverage` exit 0 (HTTP 712/797, 89.3%; WS 26/26 + 24/24;
MCP 88/88). These are reused records, not new runs. No instrumented Rust
line/branch coverage was collected. Full-stack web E2E and evals were not rerun.

Frozen-path comparison against `fad03b42519db0aad3cadf7095dbc836cd9d3ec1`
for `rust/crates/octipus-api/native-routes.json`, `src`, `mcp-server/src`,
`web`, and `conformance/baseline` exited 0, empty output. No push or GitHub
action. Remaining ownership is unchanged: whole-run gateway parity `c9764a53`,
scanner ordering `35f1444c`, native artifact engines and scheduler wake-gate
`528f474a`. Agent tools/MCP writes inside Node still affect only Node viewer
cutoffs until the runtime becomes native.

Final cleanup: lane-labelled container query exited 0 with empty output;
current process audit returned `[]` (exit 0), checking worktree cwd and command
references while excluding inspector ancestors. All five detached runs report
cleanup ok. Empty owned scratch parent was removed with `rmdir` (exit 0).
