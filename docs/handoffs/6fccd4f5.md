# 6fccd4f5 — 3g-1c-3 Wave 3a: visual tool group (analyze_page, compare_pages)

## Completed scope

- `octipus_tools::visual::Visual` (`rust/crates/octipus-tools/src/visual.rs`)
  ports `src/tools/visual/index.ts`, the `analyze`/`compare` parts of
  `src/visual/analyzer.ts` and the parts of `src/visual/screenshot.ts` the
  tool uses. Both handlers keep Node's names, descriptions, schemas and the
  `analyze` permission (Allow).
- Capture uses the `browser` group's shared Chromium (`Browser::scratch_page`,
  as `websearch` does): one page in a context of its own with Node's
  1920×1080 viewport at scale 1 (`Emulation.setDeviceMetricsOverride`),
  `fullPage` as the browser group's full-page clip. Under an egress policy the
  context goes through its own egress proxy; a proxy refusal is an error
  (`judge_navigation`, the same texts as `assertNotRefusedByProxy` and
  `explainProxyFailure`). Without a policy there is no served-from check, as
  in `ScreenshotCapture.navigate`.
- Every URL is judged before anything is opened: the egress judge by name
  (`precheckEgressUrl`/`enforceEgressForUrl`, the message names tool
  `visual`), then `validateExternalUrl` (`URL blocked: <reason>`, thrown).
- Without a Chromium (Node: Playwright's `Executable doesn't exist`) the
  connected extension captures through `BrowserBridge` (`navigate`, a
  1200 ms settle, `screenshot`; width and height 0, the extension's URL).
  Under a policy with `requireEnforcement` this fallback is refused with
  Node's text. Not connected: Node's "Visual capture unavailable" text.
- The model is `resolve_see` (`resolveMedia('see')` without an agent row).
  The call is `getLiteLLMClient().complete({ model, messages, temperature:
  0.3 })` with the image inlined as text (`[Image: data:image/png;base64,…]`),
  as Node's analyzer sends it; it is host-supplied (`VisualHost::complete`)
  because the LiteLLM client's router path is not native. Answer parsing
  follows the analyzer: `content || '{}'`, the fenced `json` block or the
  first-`{`-to-last-`}` span, `JSON.parse`; the analyze fallback also covers
  a `null` answer (Node's `result.issues?.length` throws there); the result
  is spread into the answer as JS object spread does.
- New shared pieces: `EgressJudge::require_enforcement` (default `false`;
  `PolicyJudge` answers `policy.require_enforcement`),
  `Browser::chromium_missing`, `browser::capture` made `pub(crate)`.

## Parity

`tests/visual_parity.rs` runs 72 ops through Node's `VisualTool`
(`tests/visual-peer.test.ts` under vitest: real `VisualAnalyzer`,
`ScreenshotCapture` on Playwright, egress proxy, browser bridge and
`resolveMedia`) and through `Visual`, each against a fresh
`tests/browser-fixture.py` and the same Chromium. The fake vision provider is
the completion both sides ask (records model, messages, temperature; answers
scripted replies or throws). Compared: results, errors, completion requests,
the extension's commands, and the fixture request log. Covered:

- analyze with fenced JSON, prefixed JSON, `fullPage` + `context`, non-JSON,
  `null`, an array, empty content, an empty fenced block, keys overriding
  `url`/`width`, a provider error;
- compare with JSON, `null` and garbage;
- a page whose `fetch('/slow')` answers 1.5 s after `load` and turns it red:
  analyze and compare capture it red on both sides (network idle waits for
  the request);
- missing required arguments; no `see` model (none, CLI default), a
  protection refusal, the default model with vision;
- SSRF refusals before navigation: localhost, `file:`, an invalid URL, a
  private literal, a private name, a hex literal, compare with a private
  `urlB` (the fixture log stays empty: nothing was opened); DNS rebinding is
  captured on both sides (no served-from check in `ScreenshotCapture`);
- egress policy: named-host refusals (analyze, compare), a redirect refused
  by the proxy, a denied sub-resource (page captured, `denied.test` never
  reached), an allowed redirect, default-deny;
- no Chromium: not connected, extension analyze and compare, a private URL
  still refused first, `requireEnforcement` refusal of the extension, the
  extension under a policy without it, disconnect.

Normalized on both sides, and only these: the fixture port, image data URLs
to type, pixel size and most frequent colour (two launches encode
different bytes; the decoded pixels decide), errors to
their first line (Playwright appends a call log), Chromium's favicon requests.
Zero diff. `tests/fixtures/visual.json` (Node's side,
`RECORD_VISUAL_FIXTURE=1`) replays without Node. Both tests assert that no
`octipus-chromium-` child is left.

## Deviations (open)

- `browserType` is ignored: Rust always captures with Chromium. Node launches
  Firefox or WebKit when asked and installed (and falls back to the
  extension when that browser is not installed). Not compared.
- `checkAvailability` (the `see` resolution plus a backend probe) is not
  ported; the registry item decides availability.
- `getLiteLLMClient().complete` is host-supplied (router, per-model
  overrides, reasoning headroom are not native here).
- Extension images decode leniently like `Buffer.from(…, 'base64')` for
  valid input; a string result spreads by `char`, not UTF-16 unit.
- Not registered with a native executor or route; proxy table and
  native-route registry unchanged.

## Verification

Logs (git-ignored): `conformance/runs/i6fcc/`. Rust in `rust/`, npm in
`conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `RECORD_VISUAL_FIXTURE=1 cargo nextest run -p octipus-tools --test visual_parity rust_matches_node` (first) | 100 | 9 diffs, all harness: default row without `id`, Playwright call log, missing `assertPublicAddress` mock in the peer; fixed |
| same (second) | 0 | 1 passed, zero diff; fixture written |
| `cargo nextest run -p octipus-tools --lib visual` | 0 | 3 passed |
| `cargo fmt --all --check` | 0 | after one `cargo fmt` |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | first run 101 (`format_push_string` in the test), allowed in the test |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | typecheck first exited 1 (no `conformance/node_modules`); `npm ci --ignore-scripts` exit 0, then 0. 14 + 309 passed; HTTP 220/797, WS 26/26 + 24/24, MCP 88/88; native groups unchanged |
| `cargo nextest run -p octipus-tools --no-fail-fast` | 100 | 487 run: 485 passed, 2 failed, 25 skipped; both failures `CLI tool bridge is not built. Run npm run build --prefix mcp-server.` (lane had no `mcp-server/dist`; same gap as handoffs df0630b3, 0997c405). All `visual_parity` and `browser_parity` tests passed |
| `npm ci && npm run build` (`mcp-server/`) | 0 | untracked build output only |
| `cargo nextest run -p octipus-tools --test cli_agent_parity --test cli_agent_worker_parity --no-fail-fast` | 0 | 9 passed, 2 skipped |

Per D11 the full
workspace suite belongs to the Testing stage. No containers created; no push
or GitHub action.

## Known-issue candidates

Implementation reported none. Testing found a visual test-isolation defect
(fixed here) and two out-of-scope workspace gate defects, tracked as pipeline
items `a073ff11` and `7ce54713`; evidence is below.

## Testing stage — 2026-12-03

Added two differential integration tests in `visual_parity.rs`:

- `preflight_refusals_never_navigate_or_call_the_provider`: both compare URL
  orders with a private destination; absent, null and empty arguments;
  `requireEnforcement` with the extension connected and disconnected.
  Independently asserts no provider call, extension command or fixture request
  on every refusal, in addition to exact live-Node equality.
- `extension_provider_boundaries_match_node`: absent content, boolean, zero,
  array object-spread and a provider failure after capture. Checks exact
  results, completion/extension call counts and an empty fixture log.
  Observational five-call/ten-capture benchmark: Node 13.402 s, Rust 12.111 s
  in the passing focused run; includes the mandatory capture waits and Node
  peer startup, so it is not a production latency claim.

Added `answer_parsing_respects_fence_precedence_and_json_boundaries` under
`visual.rs` tests: a malformed matched fence cannot fall back to surrounding
JSON; first-fence precedence, CRLF, whitespace-only input, trailing commas
and primitive JSON results.

Found and fixed a test isolation defect (P2): the process-wide Chromium-child
cleanup assertion counted another concurrent test's active browser as a leak.
Reproduce with the expanded `cargo test -p octipus-tools --test visual_parity
-- --nocapture`: it exited 101, with both new tests failing only at
`leftover().is_empty()` after their parity/side-effect checks passed.
All four tests now hold `SERIAL`; nextest includes `visual_parity` in its
`serial-parity` group as required by `AGENTS.md`. The same command then exited
0: 4 passed, 0 failed. No production behavior changed.

### Focused checks

All Rust commands run in `rust/`; npm commands in `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test visual_parity -- --nocapture` (baseline) | 0 | 2 passed, 0 failed; live Node and recorded fixture |
| same (expanded, before serialization) | 101 | 2 passed, 2 failed; cleanup assertion counted concurrent browser |
| same (after serialization) | 0 | 4 passed, 0 failed; zero live-Node differences |
| `cargo test -p octipus-tools --lib visual -- --nocapture` | 0 | 4 passed, 0 failed, 177 filtered out |
| `npm test` | 0 | 14 + 309 passed; 0 failed |
| `npm run lint` | 0 | 70 files checked, no fixes |
| `npm run typecheck` | 0 | no diagnostics |
| `npm run coverage` | 0 | HTTP 220/797 (27.6%); WS 26/26 + 24/24; MCP 88/88; native-group ratchet passes |

No instrumented Rust line/branch coverage was collected. The 68-op recorded
fixture is unchanged; the new live tests add 23 ops (including session/env/log
controls). Proxy table, native-route registry and reference `src/`,
`mcp-server/`, `web/` are unchanged. Existing deviations above remain; this
item does not register visual with the native executor.

### Out-of-scope gate failures

- P2, pipeline `a073ff11-09b6-4a4c-a12a-e2499b9ae86e`:
  `octipus-api::tasks_parity::{rust_matches_the_recorded_fixture,rust_matches_node}`.
  The former fails at `tasks_parity.rs:666` on op 5 (`list_tasks`, `view: next`);
  the latter at line 654 (`Node no longer gives the recorded answers`).
  Recorded Daily standup reason: `was due 2467 days ago`; live Rust and live
  Node: `was due 2468 days ago`. No task fixture was re-recorded or changed.
- P2, pipeline `7ce54713-c04c-4481-9774-55cb6a6fa94e`:
  `octipus-tools::artifacts_tool_parity::rust_matches_node` fails at line 826,
  `the carried bundles differ`. Both arrays contain
  `a1000000-0000-4000-8000-000000000001/<new 20>` and
  `a1000000-0000-4000-8000-000000000001/f1000000-0000-4000-8000-000000000001`,
  in opposite orders. Ordering semantics need investigation in that item;
  this stage does not weaken the assertion.

Both defects were added to the pipeline after checking existing items. They
are outside this visual item's scope; the four-green-Rust-gates acceptance
criterion cannot be claimed while the workspace gate fails.

## Gate record (superseded: failing, 797f8c02 working tree)

HEAD before the testing commit: `797f8c02b7c2c0f195b3797b03b80e514df95086`.
Commands tested the working tree including this stage's test additions. The
first workspace run compiled the new integration tests; the final run also
includes serialization and the new parser unit test. No production Rust code
changed between those runs. This is a failing gate record, not permission to
reuse a green gate or merge the item.

Rust commands run in `rust/`; conformance commands run in `conformance/`.
All exits were read from actual command results or the runner's saved exit
files. Logs and exit files are git-ignored under `conformance/runs/i6fcc/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | both checks, including final state |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | both checks, including final state |
| `cargo deny check` | 0 | both checks; advisories, bans, licenses, sources ok |
| `cargo nextest run --workspace --no-fail-fast` (initial state) | 100 | 1441 run: 1438 passed, 3 failed, 41 skipped; 460.866 s |
| `cargo nextest run --workspace --no-fail-fast` (final state) | 100 | 1442 run: 1439 passed, 3 failed, 41 skipped; 544.886 s |
| `npm test` | 0 | 14 + 309 passed, 0 failed |
| `npm run lint` | 0 | 70 files checked |
| `npm run typecheck` | 0 | no diagnostics |
| `npm run coverage` | 0 | HTTP 220/797; WS 26/26 + 24/24; MCP 88/88 |

The same three workspace failures occurred in both runs: the two
`tasks_parity` tests and the `artifacts_tool_parity` live test listed above.
The artifact paths were reversed in both runs (with the left/right order
swapped on the second run). All four visual integration tests and all four
visual unit tests passed in the final workspace run. Focused `cargo test`
also passed with its default test threading after the serialization fix.

Acceptance:

- **Met:** analyze/compare live-Node parity against fake pages and completion
  provider; recorded fixture replay.
- **Met:** egress/SSRF refusals match Node before navigation, including the
  explicit zero-side-effect assertions for either compare URL order.
- **Met:** extension `requireEnforcement` refusal matches Node, connected or
  disconnected.
- **Not met:** four Rust gates plus conformance gates all exit 0. Seven gates
  exit 0; the workspace test gate exits 100 on the unrelated defects above.

Container check after this lane's DB tests completed returned no Octipus
containers created on 2026-12-03. A later check showed new test containers
whose live owning PIDs resolve to `lane-8d0068fe-96ec62cf` binaries; those
belong to another lane and were left alone. No container was created directly
by this stage, and none of this lane's test containers remained. No arena
container was modified. No push or GitHub action occurred.

Next stage: review the visual tests and serialization fix. Resolve pipeline
items `a073ff11` and `7ce54713` in their own scopes, then rerun the full gate;
do not report this item as having four green Rust gates. Keep the existing
visual deviations and executor-registration follow-up unchanged.

## Address Review stage — 2026-12-03

Both review findings fixed.

- **Capture missed late content** (`src/visual.rs`, `shoot`): the flat
  500 ms sleep after `load` is replaced by Playwright's `networkidle`: the
  page's `requestWillBeSent`, `loadingFinished` and `loadingFailed` streams
  are subscribed before navigating, and capture waits until no request has
  been in flight for 500 ms, within the 30 s navigation timeout
  (`page.goto: Timeout 30000ms exceeded.` after it). The count is a
  per-request balance, not a set: the buffered streams drain in any order,
  so an end can be seen before its start (a set left such requests in flight
  forever in the first attempt); redirects reuse the request id and are not
  counted again. The `networkidle` deviation is removed.
- **Dimension-only image normalization** (`tests/visual_parity.rs`): images
  normalize to type, size and the decoded PNG's most frequent colour
  (`image` dev-dependency, already present). New fixture page `/late`
  (white, `fetch('/slow')` answered after 1.5 s turns it red) with an
  analyze and a compare op; `assert_same` also requires both sides to
  contain the red 1920x1080 capture, so a re-recorded fixture cannot hide an
  early capture.
- Fixture `tests/fixtures/visual.json` re-recorded from Node
  (`RECORD_VISUAL_FIXTURE=1`). The diff only adds the four new entries
  and the colour to existing image annotations; no answer was removed or
  loosened.
- Mutation check: with the wait forced back to "500 ms without events"
  (`if idle || true`), `rust_matches_the_recorded_fixture` fails with
  "the late page was captured before its request finished"; restored after.
- The first run of the content guard sat in `assert_same`, which the two
  focused tests also use without a `/late` op; it now runs only in the two
  full-op tests (`assert_late_captured`).

### Focused checks (Address Review)

Run in `rust/` on the final tree. Logs under `conformance/runs/i6fcc/`
(git-ignored).

| Command | Exit | Evidence |
|---|---:|---|
| `RECORD_VISUAL_FIXTURE=1 cargo test -p octipus-tools --test visual_parity` | 101 | fixture re-recorded from Node; failures were the first (set-based) wait |
| `cargo test -p octipus-tools --test visual_parity rust_matches_the_recorded_fixture` | 0 | after the balance fix |
| same, wait forced to `if idle \|\| true` (mutation, reverted) | 101 | "the late page was captured before its request finished" |
| `cargo fmt --all --check` | 0 | final tree |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | final tree |
| `cargo deny check` | 0 | |
| `cargo nextest run -p octipus-tools --no-fail-fast` | 100 | 490 run: 488 passed, 2 failed (the guard placement above, fixed after), 25 skipped |
| `cargo nextest run -p octipus-tools --test visual_parity --no-fail-fast` | 0 | 4 passed: live Node 72.7 s, fixture replay 35.8 s |

## Retry stage — task parity date fix — 2026-12-03

The retry asked to clear the `tasks_parity` failures that blocked the
four-gates criterion. Root cause: the seeded Daily standup is due
`2020-03-01 09:00 UTC`, so `list_tasks` (`view: next`) reports `was due N
days ago` with N growing by one each UTC day. The fixture recorded 2467;
live Node and live Rust both gave 2468 a day later. Rust and Node agreed;
only the recording was stale.

Fix (commit `b9aeaaea`, test code only): `mask` in `tests/tasks_parity.rs`
replaces exactly `was due <today − 2020-03-01> days ago` with
`was due <since standup> days ago`; any other count stays raw and still
fails. The single fixture line was changed to the masked form;
`rust_matches_node` asserts the recorded fixture equals Node's live masked
answers, so the change is Node-verified. This resolves pipeline item
`a073ff11`. No production code changed.

`artifacts_tool_parity::rust_matches_node` (item `7ce54713`) passed in this
run; its order flip was not reproduced, so that item stays open as an
intermittent defect.

## Gate record

HEAD: `b9aeaaeaff26dffe827b3a5ef343c2dc9f9beeb6`. Rust commands in `rust/`,
conformance commands in `conformance/`; logs git-ignored under
`conformance/runs/i6fcc/gate-*.log`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | |
| `cargo nextest run --workspace --no-fail-fast` | 0 | 1442 run: 1442 passed, 41 skipped; 567.0 s |
| `npm test` | 0 | 14 + 309 passed, 0 failed |
| `npm run lint` | 0 | |
| `npm run typecheck` | 0 | |
| `npm run coverage` | 0 | MCP 88/88; native groups unchanged |

A first workspace run on the same HEAD was stopped by the stage's 10-minute
background limit at 590.9 s (1441 passed; the last test got SIGTERM). It
does not count as a result. The rerun above completed.

In the passing run: `tasks_parity` 17/17, and `visual_parity` 4/4 (live
Node 72.7 s, fixture replay 36.0 s).

Acceptance (visual item):

- **Met:** analyze_page/compare_pages zero diff against Node (fake page
  server, fake vision provider), live and recorded.
- **Met:** egress/SSRF refusals before navigation match Node.
- **Met:** extension `requireEnforcement` refusal matches Node.
- **Met:** four Rust gates and four conformance gates exit 0 on this HEAD.

After the runs, no containers created by this stage remained (`docker ps -a`
showed none younger than an hour). Older `octipus-rust-db-test-*` containers
from other runs and the arena containers were left alone. No push and no
GitHub action.

## Visual QA regression extension — 2026-12-03

QA started from clean lane HEAD `e463cdd0`. The existing live/recorded visual
suite passed before edits: `cargo nextest run -p octipus-tools --test
visual_parity --no-fail-fast`, exit 0, 4 passed, 0 skipped (136.282 s).
An earlier background invocation of that same command discarded output to
`/dev/null`; no result or pass claim is inferred from that invocation.

Added `network_idle_redirects_and_failed_fetches_match_node` in
`rust/crates/octipus-tools/tests/visual_parity.rs`. It compares Node and Rust
for a navigation redirect to the delayed page, a delayed fetch through a
redirect, and `compare_pages` after a delayed cross-origin fetch fails CORS.
Each operation independently requires a red captured image, one completion
call, matching results/prompts/request logs, and no remaining Chromium child.
This prevents an earlier red capture from hiding a later premature white one.
`browser-fixture.py` accepts a fetch URL on `/late` and turns red on either
resolution or rejection. Original `/late` success behaviour stays unchanged.
Servers, browser contexts, provider replies and temporary directories remain
isolated per run; there is no wall-clock performance threshold.

Focused command from `rust/`:
`cargo nextest run -p octipus-tools --test visual_parity
network_idle_redirects_and_failed_fetches_match_node --no-fail-fast
--success-output immediate`, exit 0: 1 passed, 4 filtered/skipped, 22.636 s.
Diagnostic benchmark (3 calls, 4 captures): Node 13.24097965 s, Rust
9.355370944 s. These are one-run measurements, not latency guarantees.
`cargo fmt --all` and `git diff --check` each exited 0.

### Known-issue candidates

Full workspace verification reproduced the existing capacity-wait failure:
`octipus-agent::pipeline_lanes::capacity_waits_spend_nothing_and_keep_a_slot_free`
panicked at `crates/octipus-agent/tests/pipeline_lanes.rs:1392:5`:
`assertion left == right failed: one slot stays free`, left 1, right 2
(38.371 s). Added exact evidence to existing follow-up
`a4fef346-33d2-4d30-b59f-a0e4c2013c8c`; no duplicate item or agent-crate edit.
Cause of this particular assertion failure is not established by this QA run.
This prevents claiming all four Rust gates are green.

## Gate record — Visual QA extension (not green)

Invocation HEAD: `e463cdd02141c25292d86f954cba182ec8a8b94d`, plus the two
visual test/fixture changes described above (committed with this record).
No production files changed. The earlier parent-commit green record is
historical; this failing record must not be reused as a green gate.
Rust commands ran in `rust/`; npm commands in `conformance/`.
Retained logs/exit files: `conformance/runs/i6fcc/qa2-*.{log,exit}`
(git-ignored). All codes below were read from actual command results or
the corresponding exit files.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | also passed before edits |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run --workspace --no-fail-fast` | 100 | 1443 run: 1442 passed, 1 failed, 41 skipped; 722.908 s |
| `npm test` | 0 | 14 + 309 passed, both summaries report 0 failures |
| `npm run lint` | 0 | |
| `npm run typecheck` | 0 | |
| `npm run coverage` | 0 | HTTP 220/797 (27.6%); WS client 26/26, server 24/24; MCP 88/88 |

Full-run visual results: 4 unit tests passed (answer parsing, boundary/fence
precedence, extension decoding, object spread); 5 integration tests passed
(extension/provider boundaries, new network-idle regression, preflight
refusals, live Node parity, recorded-fixture parity). Live parity took
73.623 s; fixture replay 33.989 s; the new regression 19.926 s.
Rust line/branch coverage was not measured. Contract coverage above is
scenario coverage, not source instrumentation.

Acceptance:

- **Met:** analyze/compare zero differences against live Node and recorded
  fixture, including delayed navigation/redirect/failure captures.
- **Met:** egress/SSRF refusals precede capture/provider calls.
- **Met:** extension `requireEnforcement` refusal matches Node.
- **Not met:** four Rust gates green; full workspace exits 100 on the
  capacity-slot assertion. Four conformance gates exit 0.

Proxy table, native-route registry, production implementation and existing
deviations remain unchanged. No baseline re-recording, push, GitHub action,
or main-checkout edit. All 22 test containers observed with live owning
processes in this lane were absent at cleanup check; unrelated containers
were left alone. Fix the capacity regression in its existing item, then
require a fresh successful workspace gate before accepting this item.

## Gate record — Address Review 3 (green)

HEAD: `fe8229e2bcde965b1917821a2a7e1720628d2570`. The third code review found
no actionable findings, so this stage changed no code; it records the fresh
gate on this HEAD. The workspace nextest run is the review stage's run on the
same HEAD (retained `conformance/runs/i6fcc/review3-nextest.{log,exit}`, exit
file `0`). The other seven commands were rerun in this stage (conformance
logs `conformance/runs/i6fcc/addr3-*.log`, git-ignored).

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run --workspace --no-fail-fast` | 0 | 1443 run: 1443 passed (16 slow), 41 skipped; 732.2 s (review stage) |
| `npm test` | 0 | 14 + 309 passed, 0 failed |
| `npm run lint` | 0 | |
| `npm run typecheck` | 0 | |
| `npm run coverage` | 0 | WS 26/26 + 24/24; MCP 88/88; native groups unchanged |

Acceptance (visual item): all four criteria met on this HEAD, including four
green Rust gates and four green conformance gates. The capacity-slot test
passed in this run; that does not close its earlier intermittent failure,
which stays in item a4fef346. Visual deviations, proxy table and
native-route registry are unchanged.

## Final QA blocker: artifact bundle order (fixed)

Final QA on `6641a995` saw `cargo nextest run -p octipus-tools --no-fail-fast`
exit 100: `artifacts_tool_parity::boundaries_match_node_without_rerecording`
failed once and passed on targeted retry. Root cause is the intermittent
defect of item `7ce54713`: `bundles()` sorted the carried bundle paths before
`mask()` replaced fresh version ids with `<new N>`. A fresh random UUID sorts
before or after the seeded `f1000000-…` by chance, so the Rust and Node
snapshots (each with its own random id) disagreed in roughly half the runs.
It hit every test comparing `snapshot()` output (`rust_matches_node`,
`rust_matches_the_recorded_fixture`, `boundaries_match_node_without_rerecording`).

Fix (test code only): `snapshot()` in `tests/artifacts_tool_parity.rs` sorts
the bundle list again after masking. The recorded fixture was already in the
post-mask order (`<new 20>` before `f1000000-…`), so it is unchanged. No
production code changed. This resolves item `7ce54713`.

Evidence (logs under `conformance/runs/i6fcc/`, git-ignored):

| Command (in `rust/`) | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `fix-clippy.log` |
| `cargo nextest run -p octipus-tools --test artifacts_tool_parity --no-fail-fast`, 6 runs | 0 ×6 | `fix-artifacts-{1..6}.log` |
| `cargo nextest run -p octipus-tools --no-fail-fast` | 0 | 491 run: 491 passed, 25 skipped; 431.7 s (`fix-tools-nextest.log`) |

The workspace suite was not rerun in this stage: only an `octipus-tools`
test file changed, and the post-merge gate runs the full suite.

## QA validation after artifact snapshot fix (2026-12-03)

Validated HEAD `32be35d2b7692d64d835c13cab4a40ae7db5fa9b` in the assigned lane.
Working tree was clean before validation. Followed the latest handoff's
crate-only recheck; this is not a new full-workspace gate record.

| Command (cwd: `rust/`) | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `qa4-clippy.log`, `qa4-clippy.exit` |
| `cargo nextest run -p octipus-tools --no-fail-fast` | 0 | `qa4-tools.log`, `qa4-tools.exit`: 491 passed, 0 failed, 25 skipped; 531.296 s |

Evidence files live under `conformance/runs/i6fcc/` (git-ignored).
All nine visual tests passed: four unit tests in `src/visual.rs` and five
integration tests in `tests/visual_parity.rs`. Live Node and recorded-fixture
comparisons passed with zero differences. Preflight refusals assert no page,
provider or extension side effects; extension enforcement and provider
boundaries, malformed inputs, delayed fetches, redirects, failed fetches,
screenshot colour, cleanup and informational performance timing remain
covered. No additional test gap identified within this revalidation scope;
no test source or production code changed.

Historical coverage only (read from `addr3-coverage.log`, not rerun here):
HTTP 220/797 (27.6%), client WS 26/26, server WS 24/24, MCP 88/88.
These are contract-operation counts, not Rust line/branch coverage.
Workspace nextest, deny and conformance gates were not rerun in this stage;
the post-merge gate remains required. Do not treat the older green workspace
record as a fresh run on 32be35d2.

Visual item has no new blocking findings in the checks run. Artifact
bundle-order item `7ce54713` remains resolved by 32be35d2; its parity tests
passed in this crate run. Capacity-slot intermittent issue `a4fef346` remains
open and outside scope. Visual deviations, proxy table and native-route
registry unchanged. No push or GitHub action.

## Gate record — Code Review 5 (not green)

HEAD: `e83e63f9209ac841d14412e7340ceec20b7a1faf`, run by the read-only review
stage (`conformance/runs/i6fcc/review5-nextest.{log,exit}`, exit file `100`).
The review found no actionable visual or artifact findings; this address
stage changed no code and only records that run.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | review stage |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | review stage |
| `cargo deny check` | 0 | review stage |
| `cargo nextest run --workspace --no-fail-fast` | 100 | 1443 run: 1442 passed, 1 failed, 41 skipped; 1265.4 s |
| `npm test` / `lint` / `typecheck` / `coverage` | 0 | review stage |

Only failure: `octipus-agent::pipeline_lanes
capacity_waits_spend_nothing_and_keep_a_slot_free` (observed peak 1,
expected 2, `tests/pipeline_lanes.rs:1392`). It is outside this item and
stays in item a4fef346. All nine visual tests and the artifact parity tests
passed. The four-green-Rust-gates criterion is therefore not met on this
HEAD; do not reuse the Address Review 3 green record for it.

## Capacity-slot test fix and gate record — QA 5 (green)

The workspace gate stayed red on the capacity-slot test
(`octipus-agent::pipeline_lanes capacity_waits_spend_nothing_and_keep_a_slot_free`,
peak 1 instead of 2) even though `493a8f02` had already moved its `busyMs`
window. Root cause: after the outside-load window ends, each refused lane
retries on its own `CAPACITY_BACKOFF` (500 ms) phase, but the item work only
lasted 150 ms. Two lanes held a slot at the same time only when their retry
phases fell within 150 ms of each other; under nextest load the lanes start
further apart and the peak stayed at 1. The test now uses
`implement_ms: 1500`, three backoff periods, so a second lane always retries
while the first still holds its slot. Test-only change; the walker and the
assertions are unchanged. This touches item a4fef346's test, so that item
should check for a merge overlap.

HEAD before the commit: `7e846ced` plus the one-line test change (the gate ran
on the working tree, which this commit records).

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| 4 parallel runs `cargo nextest run -p octipus-agent --test pipeline_lanes capacity_waits` | 0 ×4 | `conformance/runs/i6fcc/qa5-cap-{1..4}.log` |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `qa5-clippy.log` |
| `cargo deny check` | 0 | `qa5-deny.log` |
| `cargo nextest run --workspace --no-fail-fast` | 0 | 1443 run: 1443 passed, 41 skipped; 718.0 s (`qa5-nextest.{log,exit}`) |
| `npm test` / `lint` / `typecheck` / `coverage` | 0 | `qa5-{test,lint,typecheck,coverage}.log` |

All nine visual tests passed in the workspace run. Visual deviations, proxy
table and native-route registry unchanged. No push or GitHub action.

## QA 6 — scoped revalidation of 1ae1b4be

Tested HEAD: `1ae1b4be738957c2b5301be82b9dfe7624bc4eda`; working tree clean before verification.
Per D11 and the explicit next-stage instructions, retained the full green
QA 5 gate for this exact implementation state. No production or test source
changed, and no new test gap was identified within this item's acceptance
criteria. Existing committed tests cover happy paths, invalid/missing/empty
inputs, provider failures and malformed answers, both compare URL orders,
SSRF/egress denial before side effects, extension enforcement, delayed
fetches, redirects, failed fetches, image content and browser cleanup.
Existing informational benchmarks remain observational, without timing
thresholds that could make correctness tests flaky.

Fresh commands (cwd `rust/`):

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | Tool returned empty stdout/stderr and exit 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `conformance/runs/i6fcc/qa6-clippy.{log,exit}` |
| `cargo nextest run -p octipus-agent -p octipus-tools --no-fail-fast` | 0 | `conformance/runs/i6fcc/qa6-crates.{log,exit}`: 663 passed, 32 skipped, 474.173 s |

All nine visual tests passed: four unit tests and five integration/parity
tests, including live Node and recorded-fixture comparison (zero diff).
The capacity-slot regression also passed. This single passing run is
revalidation, not proof that arbitrary scheduler delays cannot recur.

Reused QA 5 commands (not rerun here): `cargo deny check` exit 0;
`cargo nextest run --workspace --no-fail-fast` exit 0 (1443 passed,
41 skipped; verified retained log and exit file); conformance `npm test`
exit 0 (309 passed, 0 failed), `npm run lint` exit 0,
`npm run typecheck` exit 0 and `npm run coverage` exit 0.
The retained coverage log reports HTTP 220/797 (27.6%), client WS 26/26,
server WS 24/24 and MCP 88/88. These are contract-operation counts,
not Rust line/branch coverage. Retained npm warning: unknown env config
`store-dir`; no gate failed because of it.

No new blocking visual findings. Existing browserType, availability,
host-supplied completion, decoding/string-spread and executor-registration
deviations remain as recorded above; proxy table and native-route registry
unchanged. No pushes or GitHub actions. Coordinator should reconcile
capacity-slot item `a4fef346` with `1ae1b4be`. This stage commits evidence
only; no new tests required.

## Gate record — Code Review 7 / Address Review 7 (green)

HEAD: `014328fbff1239c45f1b57241936d28fd7086537` (code identical to
`1ae1b4be`; `014328fb` changed only this handoff). Code Review 7 found no
actionable visual findings; no source changed in Address Review 7.

| Command (cwd `rust/` unless noted) | Exit | Evidence |
|---|---:|---|
| `cargo nextest run --workspace --no-fail-fast` (Code Review 7) | 0 | 1443 run: 1443 passed, 41 skipped; 758.482 s (`conformance/runs/i6fcc/review7-nextest.{log,exit}`) |
| `cargo fmt --all --check` (Address Review 7) | 0 | `addr7-fmt.log` |
| `cargo clippy --all-targets --all-features -- -D warnings` (Address Review 7) | 0 | `addr7-clippy.log` |
| `cargo deny check` (Address Review 7) | 0 | `addr7-deny.log` |
| conformance `npm test` / `lint` / `typecheck` / `coverage` (Code Review 7, cwd `conformance/`) | 0 | reported by Code Review 7; no source change since QA 5 logs `qa5-*.log` |

All nine visual tests passed with zero Node differences, and the capacity-slot
test passed in the workspace run. Four Rust gates and the conformance gates are
green on this HEAD. Visual deviations, proxy table and native-route registry
unchanged. Capacity-slot item `a4fef346` should be reconciled with `1ae1b4be`
by the coordinator. No push or GitHub action.

## Implementation re-check after rust-port merge — 2026-12-03

HEAD `433aefb0` merges `rust-port` (`dee631a2`) into the lane. The merge
changed `octipus-api` and `octipus-tools/tests/artifacts_tool_parity.rs`
only; visual source, tests and fixture are unchanged. No source edits in this
stage. Focused checks (cwd `rust/`), per D11 not the full workspace:

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-tools --test visual_parity --test artifacts_tool_parity --lib --no-fail-fast` | 0 | 197 run: 197 passed, 2 skipped, 156.954 s; all 4 visual unit + 5 visual parity tests passed (live Node 73.650 s, fixture 35.983 s); cleanup=ok |

No lane containers left (`docker ps -a --filter label=octipus.lane=…` empty),
no process referencing the worktree. The full workspace gate belongs to the
Testing stage on this HEAD. No push or GitHub action.

## Gate record — Testing after implementation re-check (2026-12-03)

HEAD: `804e05a81bd518472be1cf2f675392dc7b4de11c` (test commit on the
assigned lane, parent `dc0775d3027d896793498aad4ddf9b841f5a8686`). The
verified working tree was committed without further code changes. The next
commit changes only this handoff. No product, reference, fixture, native-route
registry or proxy-table changes; no pushes or GitHub actions.

Added `compare_refusal_precedence_matches_node_without_side_effects` in
`rust/crates/octipus-tools/tests/visual_parity.rs`: five comparisons with a
connected extension, missing Chromium and `requireEnforcement=true`. Checks
denied first/second URLs, SSRF-versus-policy ordering and public/public
enforcement refusal. Both peers must agree, and independent assertions require
zero provider calls, extension commands and fixture page requests. Uses private
temporary data and the existing fake page/vision environment. Includes an
observational five-preflight benchmark without a wall-clock pass threshold.
Existing four visual unit tests and five integration tests retain happy-path,
invalid-input, malformed-provider, capture, network-idle and cleanup coverage.

### Final verification

Commands run from `rust/` unless stated. Detached commands use
`scripts/gate-run.sh start -- <command>` and retained results under
`rust/target/gate-runs/<id>/` (`log`, `exit`, `cleanup`). Start returning 0
alone is not the test result; the exits below were read after completion.

| Exact command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` (before and after test addition) | 0 / 0 | Both runs returned empty stdout/stderr |
| `cargo clippy --all-targets --all-features -- -D warnings` (before and after test addition) | 0 / 0 | Initial run `20261203T125920Z-157023-14009`; final run `Finished dev profile ... in 0.89s` |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo nextest run --workspace --no-fail-fast` | 0 | Run `20261203T131134Z-420148-2236`: `1484 tests run: 1484 passed (8 slow), 41 skipped`, 618.934 s; cleanup `ok` |
| `cargo nextest run -p octipus-tools --test visual_parity --no-fail-fast` | 0 | Run `20261203T130811Z-373362-26692`: 6 passed, 0 failed, 0 skipped; cleanup `ok` |
| `npm --prefix ../conformance test` (from `rust/`, equivalent to conformance `npm test`) | 0 | Run `20261203T125928Z-159778-7616`: `tests 317`, `pass 317`, `fail 0`; cleanup `ok` |
| `npm run lint` (from `conformance/`) | 0 | `Checked 71 files in 54ms. No fixes applied.` |
| `npm run typecheck` (from `conformance/`) | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` (from `conformance/`) | 0 | HTTP 220/797 (27.6%), client WS 26/26, server WS 24/24, MCP 88/88; native-group ratchet passed |

Final full run launched with `env -u TMPDIR -u TEMP -u TMP scripts/gate-run.sh
start`, so language runtimes choose temporary storage independent of the
starter's short-lived directory. `scripts/gate-run.sh wait
20261203T131134Z-420148-2236 1` returned exit 0 and
`state=success exit=0 cleanup=ok`. All six visual integration tests passed
within this full run as well as the focused run; live Node and recorded-fixture
comparisons have zero differences. All three behavioral acceptance criteria and
the Rust/conformance gate criterion are met.

Coverage numbers measure contract operations, not Rust line/branch coverage.
Rust line coverage was not measured. npm emitted its existing warning:
`Unknown env config "store-dir".` No conformance gate failed.

### Failed and interrupted attempts (retained, not treated as passing)

| Command | Run id | Actual exit / counts | Cause and recovery |
|---|---|---|---|
| `cargo nextest run --workspace --no-fail-fast` | `20261203T125908Z-156267-20274` | 100; 1477 passed, 6 failed, 41 skipped | Six CLI process tests failed creating temporary directories: `kind: NotFound` / `No such file or directory` under the invoking tool's expired TMPDIR. Final full run passes all six. |
| `cargo nextest run -p octipus-tools --test visual_parity compare_refusal_precedence_matches_node_without_side_effects --no-fail-fast` | `20261203T130333Z-297018-30431`, `20261203T130447Z-337191-2170` | 100 each; 0 passed, 1 failed, 5 filtered | Same expired TMPDIR; tool env argument did not override the tool-managed path. Explicit child `env TMPDIR=...` recovered it. |
| Same single-regression command | `20261203T130503Z-348738-29792` | 0; 1 passed, 5 filtered | Explicit persistent child TMPDIR; cleanup `ok`. |
| `cargo nextest run -p octipus-tools --test visual_parity --no-fail-fast` | `20261203T130641Z-362421-31723` | 100; 3 passed, 3 failed | Long persistent scratch path caused Chromium `Socket path too long`; capture tests consequently failed or reported `the late page was captured before its request finished`. Shorter scratch recovered all six. |
| `cargo nextest run --workspace --no-fail-fast` | `20261203T131052Z-393357-17058` | 143, deliberately interrupted | Stopped repository-local scratch attempt after existing pipeline notes warned of Git fixture contamination. `scripts/gate-run.sh stop ...` returned 0, `cleanup=ok`; replaced by runtime-default-temp final run. |

Every listed run's retained cleanup result is `ok`. Removed both scratch
directories created by this stage (`.t47`, `rust/target/visual-qa-tmp`). Final
`docker ps -a --filter label=octipus.lane=6fccd4f5-c740e225` returned no rows,
exit 0; process inspection found no remaining test process referencing this
worktree. No arena container touched.

### Known-issue candidates / next-stage notes

No new product defect found. Detached temporary-directory lifetime is already
tracked (including item `35dd4387-e959-445a-a5d9-eaa6898d5c4e`); no duplicate
item added. Existing browserType, checkAvailability, host-supplied completion,
decoding/string-spread and executor-registration deviations remain open as
recorded earlier. Capacity-slot reconciliation remains coordinator work.

Review the new refusal regression and reuse this full gate record for this
verified code state under D11; run focused checks as required. If source changes,
rerun affected tests and follow D11 for full-gate invalidation. Do not push or
perform GitHub actions.
