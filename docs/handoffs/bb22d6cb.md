# 3j-3b-7 Dark voice pipeline + telephony (bb22d6cb)

Status: partial close. Two criteria are met. Criterion 1 (voice conformance) holds up to one difference that is not caused by this item: the database table `capabilities`. That difference shows up the same way when Node answers alone, so it predates this item (see "Conformance"). The speech engines, the live voice session, the installers, the phone reply and the media bridge are cut to the new item `59173bd0` (3j-3b-7b), which is inserted before the flip `c9764a53`. The coordinator must add `59173bd0` to the `dependsOn` of `c9764a53`; a stage cannot edit that field.

## What is served natively when `OCTIPUS_RUST_DARK_GROUPS` names `voice`

`native-routes.json`, `src/` and upstream are unchanged. Unset, everything stays proxied to Node.

- **All 19 `/api/voice/*` operations** (`routes/voice/mod.rs`, `api_routes()`) run through `pipeline::node_pipeline`, which applies auth, the `voice` module guard, audit rows and the public-path rule for `/api/voice/webhook/`. Each handler checks the request body by hand against the Elysia schema of `src/api/routes/voice.ts`. String lengths are counted in UTF‑16 units, numbers are checked against their ranges, literal unions and `SPEECH_SETTINGS` are checked too. An invalid body answers 422 before the admin check answers 403, which is the order Node uses.
- **Profiles** (`profiles.rs`): list, save, delete, set the active profile and serve the clip. The reference clip is normalised with ffmpeg; without ffmpeg a WAV file is kept as it is. Members get the same redacted view as in Node.
- **Speech engine rows and lane bindings** (`speech.rs`): candidate selection, pick and status per direction, the engine overview with its catalogue and `host.{ffmpeg,uv}` from PATH, `engines/use`, `engines/server`, `PATCH`/`DELETE engines/{name}`. Every write clears Node's model cache through `ModelRegistry::invalidate_node_cache`, which is now `pub`.
- **Telephony** (`telephony.rs`):
  - Twilio and Plivo v3 HMAC signatures, Telnyx Ed25519 signatures (raw or SPKI key, 300‑second window), and the Plivo nonce replay guard.
  - Parsers for all three carriers.
  - The call flow: inbound policy, allowlist, greeting followed by listen or stream, the unknown-call hang-up, status updates.
  - Twilio and Plivo XML answers, Telnyx Call Control commands.
  - The call list, one-call stream tokens, the call-assistant caller lookup, and credentials read from the vault (system vault first, then the first real admin's).
- **Sockets**: `/voice` and `/voice/media/{provider}`. Token checks close with 4001. The conversation and dictation refusals send an `error` frame and close with 4002. The media socket closes with 4001 when its token is missing or invalid. A request that is not a WebSocket upgrade still goes to Node.
- **`for_speech`** (`speech_text.rs`): a port of `src/shared/speech-text.ts`, including the inline-UI fences. I checked its output against Node's `forSpeech` on 7 inputs; all are identical.

## Deviations (marked `ponytail:` in the code)

- A request that reaches a bound engine does not get an engine result: transcribe and speak, `/voice` once an engine was picked, and a redeemed media stream. Each answers `speech::NOT_PORTED` and points to 3j-3b-7b. `engines/install` answers with a job that has already failed, carrying the same message.
- `/voices` lists the voices configured on the engine row; it does not ask the engine (`getVoices`).
- The speech turn of a phone call always says the "trouble" line, because the phone reply is not ported. That is the same line Node says when its reply throws.
- `/webhook/audio/{id}` always answers 404. This process stores no call audio.
- A session id that is not a uuid is treated as "session not found". In Node, the same id makes the database lookup throw.

## Gate record

HEAD before the commit: `f90ddf55` plus the working-tree changes listed below. All commands ran from `rust/` unless marked otherwise.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `gate-run.sh start -- cargo nextest run -p octipus-api -p octipus-models --no-fail-fast`, run `20261209T104957Z-2702930-3301` | 0 | `689 tests run: 689 passed, 5 skipped`; cleanup ok |
| `cargo nextest run -p octipus-api --lib voice` | 0 | 14 passed, including the three telephony parity tests |
| Control: `CONFORMANCE_TARGET=node CONFORMANCE_ONLY=voice-recording npm run compare` (conformance/), run `20261209T104715Z-2691432-9294` | 1 | only `$.db.capabilities.sha` (`8fd2d953…` → `594d3607…`) |
| Dark run 1: `CONFORMANCE_TARGET=rust CONFORMANCE_ONLY=voice-recording CONFORMANCE_START_CMD="OCTIPUS_RUST_DARK_GROUPS=voice,gateway …/conformance/scripts/start-rust-front.sh" npm run compare`, run `20261209T104812Z-2694637-13614` | 1 | only `$.db.capabilities.sha`, with the same value as the Node control; 75 voice requests `route_kind="native"`; all tests ✓ |
| Dark run 2: the same command, run `20261209T104848Z-2696692-14614` | 1 | identical to run 1 |

In the dark runs, 5–6 requests are counted as proxied with status 502. They are the readiness polls the front answers before Node has finished booting (`upstream request failed … Connection refused`). They are not voice requests.

## Telephony parity (criterion 2)

- `rust/crates/octipus-api/tests/voice_telephony_record.ts` runs Node's real `src/voice/telephony` code and writes `tests/voice_telephony_fixture.json`. The fixture has three parts:
  - 18 signature cases: valid, tampered, other URL, wrong token, missing header, replayed nonce, one valid signature among several, signed GET parameters, stale and edge-of-window timestamps, raw and SPKI keys, bad key, no key;
  - 30 parse cases across the three carriers;
  - 12 Twilio and Plivo call flows, with the XML Node answers at each step.
- The unit tests `webhook_signatures_match_node`, `webhook_parsing_matches_node` and `call_flow_replies_match_node` in `telephony.rs` replay every case and pass. To re-record from the repository root: `TSX_TSCONFIG_PATH=tsconfig.json node_modules/.bin/tsx --import ./scripts/md-loader.mjs rust/crates/octipus-api/tests/voice_telephony_record.ts`.

## Files

- New: `rust/crates/octipus-api/src/routes/voice/{mod,speech,speech_text,profiles,telephony}.rs`, `tests/voice_telephony_record.ts`, `tests/voice_telephony_fixture.json`.
- Changed, additive only:
  - `src/lib.rs`: a `voice` block in `dark_api_routes` and the two sockets in `router()`;
  - `src/routes/mod.rs`: `mod voice`;
  - `Cargo.toml`: `base64`, `hmac`, `sha1`, `ring` (all already in the lock file through octipus-security) and `uuid`;
  - `octipus-models/src/registry.rs`: `invalidate_node_cache` made `pub`.

## Known-issue candidates

- `conformance/baseline/47-voice-recording.json`: at HEAD, `$.db.capabilities.sha` no longer matches the baseline, even when Node answers alone (`8fd2d9533402e326` → `594d3607968c7adb`; the row count is still 42). An upstream change after `f521484c` changed the seeded capability rows. Re-recording the baseline needs an item whose `touches` declare `conformance-baseline`.

## Parked follow-ups

- `conformance/src/run.ts`: the backend's environment is fixed, so a dark compare needs a `CONFORMANCE_START_CMD` wrapper. A `CONFORMANCE_DARK_GROUPS` passthrough would remove that (855d5b64 parked the same idea).
- `rust/crates/octipus-api/tests/`: there is no Docker-Postgres integration test for the dark voice routes. The conformance compare covers all 80 recorded exchanges.
- `routes/voice/telephony.rs`: no Telnyx call-flow fixture, because Telnyx flows need a fake Call Control API. The test hook `OCTIPUS_TELNYX_API_BASE` exists; the fixture belongs to 3j-3b-7b.
- The Node capability cache (`notifyCapabilitiesChanged`) is not told about Rust engine writes. It is in-process only; the item that ports it should cover voice too.

## Testing stage — 2026-12-09

Tests committed locally as 1222371127f41bb72507c2bc9609d6d01ca7a0d6 on the assigned lane branch; nothing pushed. Production implementation, src/, native-routes.json and conformance baselines are unchanged. The later handoff-only commit does not change tested source.

### Tests added

- rust/crates/octipus-api/src/routes/voice/telephony.rs: four unit tests for single-use/call-bound/expired media tokens, invalid Plivo signatures not consuming a nonce before valid retry, exact retention cutoffs and one millisecond beyond, and verified inbound caller matching with malformed entries. Nonces/tokens are unique per test; retention uses fixed time and local rows.
- rust/crates/octipus-api/tests/voice_dark.rs: two real-router integration tests, each with its own migrated disposable PostgreSQL database and explicit teardown. Cover dark-by-default proxy behavior, anonymous refusal, authenticated admin call-list reads, schema validation before member admin denial, UTF-16 limits, inclusive sample-rate limits, array limits, null/type errors, installer invalid inputs and unchanged model-row count after refusals. Includes a 20-request observational benchmark without a timing threshold.

Existing voice tests ran first: 14 passed. Final voice suite: 18 unit tests plus 2 integration tests pass. No production bug fix was needed for these assertions. Initial integration failures were corrected test setup, not product changes.

### Acceptance assessment

1. UNMET LITERALLY: dark voice/gateway compare and Node-only control both exit 1 solely at $.db.capabilities.sha: baseline 8fd2d9533402e326, actual 594d3607968c7adb. All recorded voice exchanges pass. Matching control drift does not prove its cause or constitute a green conformance gate. Added prerequisite c3815e7e-09d9-4536-bb60-be3158bb501a after checking existing plan owners. It owns actual capability-row inspection and narrowly reconciling baseline. Do not mask mismatch.
2. MET: Node-fixture signature, webhook parsing and call-flow parity tests pass in voice unit suite and changed-crate gate. This does not claim engine/session/media behavior delegated to 59173bd0.
3. MET for item's specified changed-crate gates: fmt/clippy/deny and nextest for octipus-api + octipus-models exit 0. Broader full-workspace gate remains red, as detailed below.

Engine/live-session/install/phone-reply/media scope remains with 59173bd0. Coordinator must enforce that prerequisite before c9764a53. Proxy table unchanged: voice remains Node-owned unless explicitly dark-enabled.

## Gate record — Testing

Input HEAD: 83be1c1553bfdeed9dc0420f8f0671520927742c. Tested source plus six tests committed as 1222371127f41bb72507c2bc9609d6d01ca7a0d6; only this handoff changes afterward. Commands run from rust/ unless another cwd is stated. Detached run files are rust/target/gate-runs/<id>/{cmd,log,exit,cleanup}; exit records command status separately from cleanup.

| Command | Exit | Evidence |
|---|---:|---|
| cargo nextest run -p octipus-api --lib voice (baseline) | 0 | 14 passed, 285 skipped |
| cargo nextest run -p octipus-api --lib voice --success-output immediate | 0 | 18 passed, 285 skipped; three Node parity tests pass |
| cargo nextest run -p octipus-api --test voice_dark --no-fail-fast (first) | 100 | 0 passed, 2 failed: disabled module returned 404; relation "model_configs" does not exist |
| Same command (second) | 100 | 0 passed, 2 failed: missing default workspace delegated to dead upstream, 502 |
| Same command (corrected harness) | 0 | 2 passed |
| cargo nextest run -p octipus-api --test voice_dark --success-output immediate | 0 | 2 passed; benchmark: 20 authenticated voice call-list requests: 1.012515658s (observational) |
| cargo fmt --all (during setup edit) | 1 | Rust string quoting error in new SQL setup, corrected |
| cargo fmt --all --check (final source) | 0 | no output |
| cargo clippy --all-targets --all-features -- -D warnings (first new-test run, 20261209T110411Z-2995520-4994) | 101 | doc_markdown: PostgreSQL needed backticks in new test documentation; corrected |
| cargo clippy --all-targets --all-features -- -D warnings (corrected) | 0 | Finished dev profile |
| cargo deny check | 0 | advisories ok, bans ok, licenses ok, sources ok |
| cargo nextest run -p octipus-api -p octipus-models --no-fail-fast (20261209T111020Z-3251637-8134, short-temp wrapper below) | 0 | 695 tests run: 695 passed (30 slow), 5 skipped; cleanup ok |
| cargo nextest run --workspace --no-fail-fast (20261209T110536Z-3039340-16376, workspace TMPDIR) | 100 | 2014 tests run: 1988 passed (34 slow), 26 failed, 43 skipped; cleanup ok |
| npm test (conformance/) | 0 | 408 tests, 407 pass, 0 fail, 1 todo. Output also prints known TODO assertion from qa-audit-labels.test.ts; not a zero-todo claim |
| npm run lint (conformance/) | 0 | 96 files checked |
| npm run typecheck (conformance/) | 0 | tsc completed |
| npm run coverage (conformance/) | 0 | HTTP 679/797 (85.2%); WS c2s 26/26, s2c 24/24; MCP 88/88 |

Compare commands were launched from rust/ through gate-run with npm --prefix ../conformance run compare. Exact commands:

    scripts/gate-run.sh start -- env CONFORMANCE_TARGET=node CONFORMANCE_ONLY=voice-recording npm --prefix ../conformance run compare

Run 20261209T105920Z-2876451-338, real command exit 1, cleanup ok; sole capability hash mismatch above.

    scripts/gate-run.sh start -- env CONFORMANCE_TARGET=rust CONFORMANCE_ONLY=voice-recording "CONFORMANCE_START_CMD=OCTIPUS_RUST_DARK_GROUPS=voice,gateway /home/patrice/.octipus/worktrees/lane-bb22d6cb-50e30551/conformance/scripts/start-rust-front.sh" npm --prefix ../conformance run compare

Run 20261209T105644Z-2796317-24369, real command exit 1, cleanup ok; same sole mismatch, all exchanges pass. Native response metrics include five WS upgrades. Release binary already existed from implementation and production source did not change here.

Contract coverage is not Rust line/branch coverage; no Rust line/branch percentage collected. Existing conformance test explicitly verifies 19/19 voice HTTP operations.

### Full gate failures and recovery

Do not report full suite as passing. One of 26 failures is known lane synchronization defect; other 25 were recovered by specific environment repairs and targeted reruns, without production changes.

- Known gate blocker, medium severity: octipus-agent::pipeline_lanes failed_rollback_stops_queued_merges, pipeline_lanes.rs:651, "B never queued for the merge", 39.115 seconds. Existing owner cc93f6de-9712-4151-ae34-0a9b9d6e696b already names exact caller/error. No duplicate item, no random-green full rerun, no out-of-scope change. Reproduce using full workspace nextest under load.
- Harness/environment: workspace TMPDIR made Chromium fail with "Socket path too long" and tsx with "listen EINVAL: invalid argument". Non-git fixture directories under checkout inherited parent Git repository, changing filesystem/Git/repo results. Use short runtime directory wrapper below.
- Reference prerequisite: CLI peers reported "CLI tool bridge is not built. Run npm run build --prefix mcp-server." npm run build in mcp-server/ initially exited 2 with missing @modelcontextprotocol/sdk modules. npm ci --ignore-scripts exited 0 (97 packages, 0 vulnerabilities), then npm run build exited 0. Only ignored dependencies/build output populated; tracked reference unchanged.

Two early workspace attempts (20261209T105636Z-2793415-21825, 20261209T110411Z-2995467-27767), each cargo nextest run --workspace --no-fail-fast, and one early cargo nextest run -p octipus-api -p octipus-models --no-fail-fast (20261209T105908Z-2861182-2383) were interrupted after proving inherited tool-owned TMPDIR disappears following detach. All command exits 143, cleanup ok; no completed-suite counts claimed. Passing env argument to shell__run did not override managed scratch; put temp wrapper inside detached command.

Targeted recovery runs below use short-temp wrapper. Exact inner commands:

1. cargo nextest run -p octipus-tools -E 'test(browser::) | binary(browser_parity) | binary(cli_agent_parity) | test(indexes_a_plain_directory)' --no-fail-fast
   Run 20261209T111038Z-3269558-12509: exit 100, 26 passed, 1 failed, 578 skipped; browser/symbol checks pass; missing CLI bridge remained.
2. cargo nextest run -p octipus-tools -E 'binary(cli_agent_run_parity) | binary(cli_agent_worker_parity) | binary(repos_parity) | binary(filesystem_parity) | binary(git_parity)' --no-fail-fast
   Run 20261209T111224Z-3371792-27536: exit 100, 29 passed, 3 failed, 3 skipped; filesystem/repo/Git pass; missing CLI bridge remained.
3. cargo nextest run -p octipus-tools -E 'binary(cli_agent_parity) | binary(cli_agent_run_parity) | binary(cli_agent_worker_parity)' --no-fail-fast
   Run 20261209T111425Z-3462162-18132 after reference build: exit 0, 21 passed, 2 skipped.
4. cargo nextest run -p octipus-tools --test visual_parity --no-fail-fast
   Run 20261209T111610Z-3483811-23927: exit 0, 6 passed.
5. cargo nextest run -p octipus-tools --test websearch_parity --no-fail-fast
   Run 20261209T111706Z-3489060-707: exit 0, 10 passed.

All recovery runs cleanup ok. Together these reruns cover all 25 environmental failures; known lane-test failure remains uncorrected with existing owner.

Runtime temp wrapper (append exact inner command as arguments):

    scripts/gate-run.sh start -- env -u TMPDIR -u TMP -u TEMP python3 -c 'import os, subprocess, sys, tempfile
    with tempfile.TemporaryDirectory(prefix="voice-qa-") as task_tmp:
        code = subprocess.call(sys.argv[1:], env={**os.environ, "TMPDIR": task_tmp})
    sys.exit(code)' cargo nextest run -p octipus-api -p octipus-models --no-fail-fast

Runtime API removes scratch on normal completion; gate-run kills its process tree and removes only its own labelled Docker resources. Owned workspace scratch rust/target/qa-bb22d6cb-tmp removed after full run completed.

### Next stage

Review six tests and scoped green gates; preserve literal failed conformance/full-workspace results. Keep item partial until c3815e7e reconciles baseline, and keep 59173bd0 before joint native flip. cc93f6de owns full-workspace synchronization failure. No baseline re-record or native-routes flip in this lane. No push or GitHub actions.

Final teardown verification: all 13 detached runs report cleanup=ok. Docker query filtered to this stage's run labels returned "owned containers remaining: []"; process query returned "worktree processes remaining: []". OCTIPUS_LANE_ID was unset, so ownership was checked by octipus-gate-run labels. No arena containers touched.

## Address Review

Both review findings are fixed.

- **FFmpeg input restrictions** (`rust/crates/octipus-api/src/routes/voice/profiles.rs`): clip normalisation now passes `safe_input` before the source file, as Node's `safeInput` in `src/voice/ffmpeg.ts` does: `-protocol_whitelist file -format_whitelist <MEDIA_DEMUXERS> -i <absolute path>`. The demuxer list is copied from Node. Regression test `ffmpeg_reads_only_the_local_clip_through_media_demuxers` checks the argument order and that `hls`, `concat`, `image2`, `lavfi`, `data` and `tty` are not allowed. The local ffmpeg build already refuses a disguised HLS playlist without the whitelist, so a behavioural test could not tell the two versions apart.
- **Request body limit** (`rust/crates/octipus-api/src/routes/voice/mod.rs`): every `/api/voice/*` route carries `DefaultBodyLimit::max(NODE_BODY_LIMIT)`, which is 128 MiB, Bun's default `maxRequestBodySize`. Node does not set a limit of its own. Without it, axum's 2 MiB default answered 413 to base64 recordings and clips that Node accepts. The telephony webhook reads its raw body up to the same limit, where it previously used 16 MiB. Regression test `voice_bodies_above_axum_default_reach_the_handler` (`tests/voice_dark.rs`) sends 3 MiB to `transcribe` and `profiles/{name}`. Without the fix it failed with `left: 413`; with the fix it passes.

Gates (from `rust/`): `cargo fmt --all --check` exit 0; `cargo clippy --all-targets --all-features -- -D warnings` exit 0; `cargo deny check` exit 0; `cargo nextest run -p octipus-api --no-fail-fast` exit 0, 503 passed, 2 skipped. The voice conformance compare was not rerun: neither change affects a recorded scenario. Criterion 1 status is unchanged and still belongs to c3815e7e.

## QA rerun — 2026-12-09 (HEAD 785f454e)

- `cargo fmt --all --check` exit 0. `cargo nextest run -p octipus-api -E 'test(voice_bodies_above_axum_default_reach_the_handler) | test(ffmpeg_reads_only_the_local_clip_through_media_demuxers)'`: 2 passed. clippy, deny and the full `-p octipus-api` run are reused from the previous QA record at the same HEAD.
- Criterion 1 stays unmet. Owner c3815e7e is still pending and has not landed on `rust-port`. This lane may not re-record baselines, so retrying the item cannot close it.
- Evidence for c3815e7e:
  - `8fd2d9533402e326` is the final `capabilities` digest in every other baseline that records it (00-boot through 53-agents). Only scenario 47 now ends at a different digest.
  - With the normalizer from before `1f798e61` ("Number tied DB ids canonically", recorded after f521484c), the Node-only control `CONFORMANCE_ONLY=voice-recording npm run compare` exits 1 at `$.db.capabilities.sha` with `204bbd2f06db8b03`, not the `594d3607968c7adb` that the current normalizer gives. `src/normalize.ts` was restored afterwards.
  - So the digest depends on tied-id numbering, and something in the voice scenario changes `capabilities` row content (the count stays 42). Neither normalizer reproduces the baseline. The next step is to diff the actual rows, not the digest.

## Close — 2026-12-09 (user decision: close partial)

- User decision (2026-12-09 11:57 UTC): close partial. Criterion 1 goes to c3815e7e, and c3815e7e becomes a dependency of c9764a53 (coordinator edit).
- Gate rerun once at 9903fc44: `env CONFORMANCE_TARGET=rust CONFORMANCE_ONLY=voice-recording "CONFORMANCE_START_CMD=OCTIPUS_RUST_DARK_GROUPS=voice,gateway …/conformance/scripts/start-rust-front.sh" npm run compare` exit 1. 82 ✓, the only ✗ is `$.db.capabilities.sha`: baseline `8fd2d9533402e326`, run `204bbd2f06db8b03`. Worktree clean, current normalizer.
- Correction to the QA rerun above: `204bbd2f…` now appears with the current normalizer too. The claim that the digest depends on the normalizer change `1f798e61` does not hold. The `capabilities` digest after scenario 47 varies from run to run (`594d3607…` three times earlier today, `204bbd2f…` twice), and neither value is the baseline's. For c3815e7e: look for a timing-dependent write to `capabilities` during the voice scenario (for example engine detection or a settle race) before you re-record.

## Gate record — Testing after the recorded partial-close decision (2026-12-09)

Input HEAD: `24e09ada3849f62e1cd5ab4fdea8f753164fb7f0`. Tested tree adds only the `voice_dark.rs` test changes described below; this handoff is documentation. Work remains on local lane branch `octipus/lane-bb22d6cb-50e30551`; nothing pushed.

### Tests delivered

- Strengthened `voice_bodies_above_axum_default_reach_the_handler`: both 3 MiB JSON requests must reach the member authorization response (403 with an error string). An unrelated 500 can no longer satisfy the test. No speech engine or ffmpeg is invoked.
- Added `voice_streamed_bodies_enforce_the_exact_node_limit`: eight cases, streamed without Content-Length, using shared 64 KiB chunks. Exactly 128 MiB reaches JSON validation (422) or the disabled-provider webhook handler (200); one extra byte is rejected by JSON extraction (413) or the raw webhook reader (422). Covers transcribe, profile PUT, webhook and webhook-status routes. Disabled provider avoids vault configuration and external carrier calls. Each test owns a migrated disposable database.
- Existing happy-path reads, schema/error boundaries, Node-fixture telephony signatures/parsing/call flow, stream-token isolation and ffmpeg whitelist regression all pass in the scoped gate. Observational benchmark from focused run: 20 authenticated call-list reads in 413.278937 ms; no timing threshold.

### Commands and actual results

Commands run from `rust/` unless marked `conformance/`. Long runs use `scripts/gate-run.sh`; run directories contain `log`, `exit` and `cleanup`. All five detached runs below finished with `cleanup=ok`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo nextest run -p octipus-api --no-fail-fast` (baseline, run `20261209T115911Z-4042905-27862`) | 100 | 461 passed, 42 failed, 2 skipped. Incorrectly inherited tool-owned scratch disappeared after detach; errors include `No such file or directory` for `/tmp/octipus-owned-temp-1000/run-ChY06s/files/.tmpmC0l85`. Subsequent runs use the documented runtime-created temp wrapper below. |
| `cargo nextest run -p octipus-api --test voice_dark --no-fail-fast --success-output immediate` (run `20261209T120057Z-4113861-7093`) | 100 | 3 passed, 1 failed. Initial Twilio fixture returned 500 at the inclusive boundary; replaced with disabled provider to isolate body reading without vault setup. |
| Same focused command (run `20261209T120145Z-4120042-13187`) | 0 | `4 tests run: 4 passed, 0 skipped`. |
| `cargo fmt --all` | 0 | Formatted new test. |
| `cargo fmt --all --check` (before and after final source edits) | 0 | No output. |
| `cargo clippy --all-targets --all-features -- -D warnings` (first) | 101 | Two `items_after_statements` errors in new test; moved constants before statements. |
| Same clippy command (corrected) | 0 | `Finished dev profile`. |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok`. |
| `cargo nextest run --workspace --no-fail-fast` (run `20261209T120212Z-4125614-21362`) | 100 | `2017 tests run: 2016 passed (3 slow), 1 failed, 43 skipped`, 610.995 seconds. Existing narration-order failure below; not a green workspace gate. |
| `cargo nextest run -p octipus-api -p octipus-models --no-fail-fast` (run `20261209T120548Z-128160-7170`) | 0 | `698 tests run: 698 passed, 5 skipped`, 159.699 seconds. Includes Node telephony fixture tests and ffmpeg input restriction test. |
| `npm test` (`conformance/`) | 0 | 408 tests: 407 pass, 0 fail, 1 TODO. Prints the known TODO assertion from `qa-audit-labels.test.ts`; not a zero-TODO claim. |
| `npm run lint` (`conformance/`) | 0 | 96 files checked. |
| `npm run typecheck` (`conformance/`) | 0 | `tsc` completed. |
| `npm run coverage` (`conformance/`) | 0 | HTTP 679/797 (85.2%); WS c2s 26/26, s2c 24/24; MCP 88/88. Voice evidence test covers 19/19 HTTP operations. Contract coverage, not Rust line/branch coverage; no Rust percentage collected. |
| `git diff --check` (repository root) | 0 | No whitespace errors. |

Exact detached launcher used for the last four runs (replace `<inner command>` with the command in the table):

```sh
scripts/gate-run.sh start -- env -u TMPDIR -u TMP -u TEMP python3 -c 'import os, subprocess, sys, tempfile
with tempfile.TemporaryDirectory(prefix="voice-qa-") as task_tmp:
    code = subprocess.call(sys.argv[1:], env={**os.environ, "TMPDIR": task_tmp})
sys.exit(code)' <inner command>
```

`scripts/gate-run.sh wait <id> 25` and `45` returned 124 while running; those are polling results, not test exits. Final wait for the full gate returned its actual exit 100. Read-only Docker checks for all five run labels returned no containers. `OCTIPUS_LANE_ID` is unset; run labels identify owned resources. Process-table check excluding its own ancestors returned `{"remaining_worktree_processes": []}`.

### Existing gate blocker and coordinator handoff

- Medium severity, existing owner `700073d6-b9ed-42c1-94ad-7fc62e3b8c65`: full workspace run fails `octipus-agent::agent_persist_pg::swarm_events_and_narration_reach_the_hub` at `rust/crates/octipus-agent/tests/agent_persist_pg.rs:915`. Actual `["general arm returned.", "Octipus dispatches a general arm. to handle this."]`; expected the reverse order. Reproduce with the full workspace command and durable temp wrapper above. Plan lookup confirms the pending owner names this exact assertion; no duplicate item or out-of-scope fix. The prior lane synchronization failure did not reproduce in this run; that does not resolve its owner.
- Criteria 2 and 3 remain met. Criterion 1 stays transferred to `c3815e7e` under the recorded partial-close decision. No new differential compare was run: previous actual exit 1 and capability-digest evidence remain above; this stage changed only tests. No zero-diff claim.
- Current plan lookup still shows `bb22d6cb` running and `c9764a53.dependsOn` missing `c3815e7e`. Coordinator must apply the recorded answer: close `bb22d6cb` partially and add `c3815e7e` to `c9764a53` prerequisites. Do not ask the settled question again.
- Voice remains dark; native registry, conformance baselines, Node reference and deferred engine/session/media scope are unchanged. `59173bd0` retains that deferred runtime work.

## Address Review 2 — body limit taken from Node, not Bun (2026-12-09, base 6b21f8df)

Review finding: the 128 MiB cap came from Bun's default `maxRequestBodySize`, but the current Node reference runs on `@hono/node-server`, which sets no body limit.

- **Node's real ceiling, recorded.** `rust/crates/octipus-api/tests/voice_body_limit_record.ts` serves Octipus's own HTTP layer (`src/api/http`, `listen` on `@hono/node-server`) with the two body paths the voice routes use: the global parse into a `t.Object` body (as `/transcribe` and `PUT /profiles/:name`) and `type: 'text'` with `request.text()` (as both carrier webhooks). It writes `voice_body_limit_fixture.json` (Node v26.13.0). Both paths read the body as one string, so V8's `buffer.constants.MAX_STRING_LENGTH` (536870888) is the ceiling, inclusive: 134217729 and 536870888 bytes reach the handler (200) on both paths; 536870889 bytes answer 422 on the parsed path and 500 on the text path.
- **Rust limit** (`rust/crates/octipus-api/src/routes/voice/mod.rs`): `NODE_BODY_LIMIT` is now 536870888, used by the `DefaultBodyLimit` layer on every `/api/voice/*` route and by the webhook's raw read. Unit test `routes::voice::tests::body_limit_is_nodes_recorded_ceiling` asserts it equals the fixture's `maxStringLength`.
- **Differential test** (`rust/crates/octipus-api/tests/voice_dark.rs`): `voice_bodies_node_accepts_reach_the_handler` replaces `voice_bodies_above_axum_default_reach_the_handler` and `voice_streamed_bodies_enforce_the_exact_node_limit` (both asserted the Bun number). For every fixture case below the ceiling it sends the same size to the Rust voice routes and expects the handler's answer, not 413: `transcribe` 403 (member admin denial after validation), profile PUT 422 (Node's own clip `maxLength: 14_000_000`), both webhooks 200 for the disabled provider. With the constant set back to 128 MiB the test fails: `/api/voice/transcribe, 134217729 bytes`, `left: 413`, `right: 403`.

### Deviations

- Above the ceiling Rust answers 413 on parsed routes (Node 422) and 422 on the webhooks (Node 500). Only bodies over 512 MiB are affected. Recorded, not aligned.
- The Rust limit counts bytes; Node's ceiling counts UTF‑16 units after decoding, so a non-ASCII body slightly above 536870888 bytes still passes Node. Marked `ponytail:` at the constant. Base64 audio and carrier webhooks are ASCII.
- The Rust test does not send bodies at or above the ceiling (half a GiB per request is too much under nextest); the inclusive edge is proven on the Node side by the fixture and on the Rust side by the constant check.

### Parked follow-ups

- `routes/voice/mod.rs`: answer 422/500 instead of 413/422 above V8's string ceiling, if a client ever relies on it.

### Gates (from `rust/`)

`cargo fmt --all --check` exit 0; `cargo clippy --all-targets --all-features -- -D warnings` exit 0; `cargo deny check` exit 0 (advisories, bans, licenses, sources ok); `scripts/gate-run.sh start -- cargo nextest run -p octipus-api --no-fail-fast` (run `20261209T122403Z-354929-25858`) exit 0, 504 passed, 2 skipped, cleanup ok. Node recorder: `TSX_TSCONFIG_PATH=tsconfig.json node_modules/.bin/tsx --import ./scripts/md-loader.mjs rust/crates/octipus-api/tests/voice_body_limit_record.ts` exit 0. Full workspace not rerun; the earlier exit-100 record (owner 700073d6) stands. Criterion 1 stays with c3815e7e.

## Testing after Address Review 2 — 2026-12-09 (base 5bb69cc9)

- **Edge-case check added.** `routes::voice::tests::body_limit_is_nodes_recorded_ceiling` now also checks the recorded statuses, not only the recorded number: for both body paths (`/json`, `/text`) the fixture case at `NODE_BODY_LIMIT` must be 200 and the case at `NODE_BODY_LIMIT + 1` must not be. A constant off by one, or one that does not match a recorded case, fails the test.
- **Scoped run, first attempt** (`scripts/gate-run.sh start -- cargo nextest run -p octipus-api --no-fail-fast`, run `20261209T124147Z-736403-17933`, at 5bb69cc9 before the edit): exit 100, 504 run, 503 passed, 1 failed, 2 skipped, cleanup ok. The failure is `cron_fire_interop::n8n_workflows_match_node`: the Node peer exited during startup with `listen EADDRINUSE: address already in use 127.0.0.1:40455`, a port race between parallel test binaries. It is not related to voice.
- **Targeted rerun** (run `20261209T124358Z-824799-9076`, `-E 'test(n8n_workflows_match_node) | test(body_limit_is_nodes_recorded_ceiling) | binary(voice_dark)'`): exit 0, 5 passed, cleanup ok.
- `cargo fmt --all --check` exit 0; `cargo clippy --all-targets --all-features -- -D warnings` exit 0; `cargo deny check` exit 0.
- Cleanup: `docker ps -a --filter label=octipus-rust-test=1` and the lane label are empty; no test process references this worktree.
- Criterion 1 stays with c3815e7e (recorded user decision, partial close). Node recorder not rerun (fixture unchanged since 5bb69cc9).

### Parked follow-ups

- `tests/common/mod.rs` Node peer startup: the chosen port can be taken by another binary before Node binds (`EADDRINUSE` in `cron_fire_interop::n8n_workflows_match_node`); retry on a fresh port.

## QA validation — 2026-12-09 (base f91ed7d6)

Strengthened `voice_bodies_node_accepts_reach_the_handler` in commit `4460590e`: all four fixture-driven requests now run with both fixed-size bodies and unknown-size streams split into 64 KiB chunks. Eight requests exercise transcribe authorization (403), oversized profile-clip validation (422), and disabled carrier webhook/status handling (200), including 134217729-byte bodies. Stream chunks share the original allocation; test data stays in an isolated migrated database. Existing tests also cover happy paths, invalid schemas, Unicode boundaries, signatures, nonce/token replay, expiration and an observational call-list benchmark without a timing threshold.

### Gate record — scoped QA validation

Test source: `4460590e` (base `f91ed7d6074609571d5ddd224c7153af5ff52e73` plus the committed test change). Commands run from `rust/` unless stated otherwise.

| Command | Exit | Evidence |
| --- | --- | --- |
| `cargo fmt --all --check` | 0 | Passed before and after the test edit. Initial post-edit check exited 1 for tuple wrapping; corrected before passing recheck. |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Baseline run `20261209T124622Z-839266-4738`; final run `20261209T124812Z-845538-30442`; cleanup ok. |
| `cargo nextest run -p octipus-api -E 'binary(voice_dark) \| test(body_limit_is_nodes_recorded_ceiling)'` | 0 | Baseline `20261209T124622Z-839300-8223`: 4 passed, 502 skipped; cleanup ok. |
| `cargo deny check` | 0 | Before and after edit: advisories, bans, licenses, sources ok. |
| `cargo nextest run -p octipus-api --no-fail-fast` | 100 | First expanded run `20261209T124812Z-845576-27265`: 462 passed, 42 failed, 2 skipped; cleanup ok. Detached tests inherited the shell's deleted private TMPDIR, producing `No such file or directory` under `/tmp/octipus-owned-temp-1000/run-cjlY7P/files/`. |
| `env TMPDIR="/home/patrice/.octipus/worktrees/lane-bb22d6cb-50e30551/rust/target/qa-bb22d6cb-tmp" scripts/gate-run.sh start -- cargo nextest run -p octipus-api --no-fail-fast` | 0 | Launcher exit 0; actual command exit 0 confirmed by `scripts/gate-run.sh wait 20261209T124920Z-913187-31983 30`: **504 passed, 2 skipped**, 148.519 s; cleanup ok. Telephony parsing/signature/call-flow Node fixture tests and all voice boundary tests passed. |
| `npm run coverage` (`conformance/`) | 0 | HTTP 679/797 (85.2%); WS c2s 26/26, s2c 24/24; MCP 88/88. npm warned: `Unknown env config "store-dir". This will stop working in the next major version of npm.` |
| `git diff --check` (repository root) | 0 | No whitespace errors. |

All long commands used `scripts/gate-run.sh start -- <command>` and their real exits were collected through `wait`; wait exit 124 meant still running, not a test failure. Corrected scratch lifetime rather than changing unrelated failing tests. No Rust line/branch coverage collected; contract coverage is a separate measure. Existing voice HTTP evidence remains 19/19 operations; no conformance compare or full-workspace rerun in this scoped validation.

Cleanup verified: all five gate runs report `cleanup=ok`; `docker ps -a --filter label=octipus-rust-test=1` returned no containers; process inspection found no remaining process referencing this worktree. `OCTIPUS_LANE_ID` was unset, so cleanup used exact gate-run ownership and the Rust-test label. Removed only this stage's persistent scratch directory after the run. Gate logs remain under `rust/target/gate-runs/` as evidence.

Partial close remains unchanged: criterion 1 belongs to `c3815e7e`; coordinator must add it to `c9764a53.dependsOn`. Above-ceiling response/UTF-16 deviations and deferred runtime ownership remain as previously recorded. Voice stays dark; `native-routes.json`, baselines and `src/` unchanged. No push or GitHub actions.

## Testing: lenient decoder edge cases (2026-12-09, from 2d6d95c3)

Edge-case testing of the telephony signature helpers against real Node 26 found two parity defects, both fixed in `rust/crates/octipus-api/src/routes/voice/telephony.rs`:

- `node_base64` (Telnyx public key, `telnyx-signature-ed25519`, `client_state`) stopped at the first character outside the base64 alphabet and dropped `=` anywhere. Node's `Buffer.from(s, 'base64')` skips foreign characters and ends the input at the first `=`. Example: `QUJD.QUJD` gave `414243` in Rust, `414243414243` in Node; `QUJD=RA==` gave `41424344` in Rust, `414243` in Node. Non-zero trailing bits are now accepted like Node (`QUJDRB` → `41424344`).
- `decode_path` (Plivo v3 signature base URL) decoded the valid escapes of a path that also held a malformed one (`/a%20%zz` → `/a %zz`), and `u8::from_str_radix` accepted a sign (`%+1`). Node's `decodeURIComponent` throws on both, so the raw path is signed. Rust now returns the raw path.

New test `routes::voice::telephony::tests::lenient_decoders_match_node` holds 18 base64 and 10 path cases, expected values recorded from Node 26 (`node -e`). The old code fails the cases above by inspection of its `take_while`/`filter` logic; the old code was not rerun against the new test.

| Command (from `rust/`) | Exit | Evidence |
| --- | --- | --- |
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo nextest run -p octipus-api --lib voice::telephony` | 0 | 11 passed |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-api --no-fail-fast` | 0 | run `20261209T131112Z-1453144-29366`: 505 passed, 2 skipped; cleanup ok |

No conformance compare or full-workspace rerun (D11: implementation-scoped change, one crate). `docker ps -a --filter label=octipus.lane=` empty (`OCTIPUS_LANE_ID` unset). Partial close unchanged: criterion 1 belongs to `c3815e7e`. Voice stays dark; `native-routes.json`, baselines and `src/` unchanged. No push.

## Testing: decoder consumers and Unicode parity (2026-12-09)

Tested implementation `214308b3`; added three tests and fixed two bugs in
`rust/crates/octipus-api/src/routes/voice/telephony.rs`, committed as
`9b4dcb0e288efa6e5ffc90803b9f6b29f798cc8f`. No push or GitHub actions.

### Tests and findings

- `base64_unicode_uses_low_utf16_bytes`: seven cases cover Unicode letters,
  surrogate pairs, Unicode whose low byte is padding, empty decoding, and
  early padding. Node 26.13.0 `Buffer.from(input, "base64")` supplied expected
  bytes. Medium parity bug fixed: Rust previously filtered Unicode scalar
  values; Node decodes low bytes of UTF-16 code units. For example
  `QUJDŁRA==` must produce `4142430110`, not `41424344`.
- `telnyx_spoken_actions_use_lenient_client_state`: ten parser/decoder
  integration cases cover both spoken-event types, listen/hangup/stream,
  discarded punctuation, padding termination, missing padding and empty input.
  Expected actions recorded from Node's real `TelnyxProvider.parseWebhook`.
- `plivo_malformed_paths_cannot_produce_signatures`: five invalid paths and
  two successful Unicode/double-escaped signatures. Expected signatures
  recorded by invoking the real Node `plivoV3Signature` with public test data.
  Medium parity bug fixed: Node throws `URIError: URI malformed`; Rust
  previously generated a signature over the raw malformed path. Signature
  generation now returns `None`, so verification refuses it.
- Corrected the existing decoder table: invalid path expectations are `None`.
  This supersedes the earlier handoff's incorrect claim that Node falls back
  to signing the raw path. Direct Node invocation demonstrated the exception;
  it was not inferred from source inspection.

Both new defect regressions were run before fixes: targeted suite exited 100
with **12 passed, 2 failed**, reproducing the Unicode bytes mismatch and
malformed-path signature generation. Same command after fixes exited 0 with
**14 passed**. Inputs are fixed, test state local, no external service needed.

### Gate record

Code commit: `9b4dcb0e288efa6e5ffc90803b9f6b29f798cc8f`.
Commands from this worktree's `rust/` unless stated. Scoped gates follow the
explicit next-stage instruction: no full-workspace or conformance comparison.

| Command | Exit | Evidence |
| --- | --- | --- |
| `cargo fmt --all --check` | 0 | All invocations, including final tree. |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Final run `20261209T131817Z-1704313-8514`; cleanup ok. Initial baseline run `20261209T131433Z-1552597-13373` also exited 0. Intermediate run `20261209T131742Z-1697972-15693` exited 101: `clippy::question_mark` and `clippy::doc_markdown`; both corrected. |
| `cargo deny check` | 0 | Runs `20261209T131444Z-1560770-27408` and `20261209T131742Z-1698010-13608`: `advisories ok, bans ok, licenses ok, sources ok`; cleanup ok. |
| `cargo nextest run -p octipus-api --lib voice::telephony --no-fail-fast` | 100, then 0 | Red: 12 passed, 2 failed. Green: 14 passed, 295 filtered out. |
| `env TMPDIR=/home/patrice/.octipus/worktrees/lane-bb22d6cb-50e30551/.q TEMP=/home/patrice/.octipus/worktrees/lane-bb22d6cb-50e30551/.q cargo nextest run -p octipus-api --no-fail-fast` | 0 | Final detached run `20261209T132015Z-1780411-21119`: **508 passed, 2 skipped**, 85.388 s; real exit collected through `scripts/gate-run.sh wait 20261209T132015Z-1780411-21119 1`; cleanup ok. |
| `cargo nextest run -p octipus-api --test proxy_edges proxy_keep_alive_throughput_benchmark --success-output immediate` | 0 | 1 passed, 6 filtered out; `proxy keep-alive: 100 complete requests in 55.289387ms`. Diagnostic sample, no performance claim or timing threshold. |
| `npm run coverage` (`conformance/`) | 0 | HTTP 679/797 (85.2%); WS c2s 26/26, s2c 24/24; MCP 88/88. No Rust line/branch coverage collected. Warning: `Unknown env config "store-dir".` |
| `git diff --check` (root) | 0 | No whitespace errors. |

Long runs used `scripts/gate-run.sh start -- <command>`; status/wait distinguish
the supervisor's successful launch from the command's actual exit. Wait 124
means still running, not a test failure.

### Failed launch configuration and recovery

Existing suite ran before writing tests. Two baseline invocations of
`cargo nextest run -p octipus-api --no-fail-fast` exited 100, each **463 passed,
42 failed, 2 skipped**. Logs:
`20261209T131424Z-1539923-544`, `20261209T131602Z-1619759-9810`.
Both used command-owned temporary paths that disappeared after detached launch;
errors included `No such file or directory`. Setting TMPDIR/TEMP in the outer
shell tool's env argument did not override its private scratch handling.
First run was already finished when `scripts/gate-run.sh stop` inspected it;
its real exit remained 100, cleanup ok.

Passing TMPDIR/TEMP through `env` inside the gate command fixed lifetime.
First attempt used absolute worktree `rust/target/qa-bb22d6cb-scratch`:
`env TMPDIR=/home/patrice/.octipus/worktrees/lane-bb22d6cb-50e30551/rust/target/qa-bb22d6cb-scratch TEMP=/home/patrice/.octipus/worktrees/lane-bb22d6cb-50e30551/rust/target/qa-bb22d6cb-scratch cargo nextest run -p octipus-api --no-fail-fast`.
Run `20261209T131759Z-1698586-5309` exited 100: **507 passed, 1 failed,
2 skipped**, 87.774 s. Exact failure:
`Error: listen EINVAL: invalid argument /home/patrice/.octipus/worktrees/lane-bb22d6cb-50e30551/rust/target/qa-bb22d6cb-scratch/tsx-1000/1703631.pipe`
in `routes::skill_registry::tests::node_loader_parity`.
Shortening persistent scratch to `.q` fixed the Unix-socket path limit.
Final full crate run passed that test and every other enabled test.
No unrelated product changes made to address launch mistakes.

Cleanup: all listed gate runs report `cleanup=ok`; both
`docker ps -a --filter label=octipus.lane=lane-bb22d6cb-50e30551` and
`docker ps -a --filter label=octipus-rust-test=1` returned no containers.
Process inspection found no remaining process referencing this worktree.
Removed only stage-owned `.q` and `rust/target/qa-bb22d6cb-scratch`.
Gate logs retained under `rust/target/gate-runs/`.

### Decisions preserved / parked follow-ups

Approved partial close remains: criterion 1 belongs to `c3815e7e`; coordinator
must ensure `c3815e7e` gates `c9764a53`. Criteria 2 and scoped 3 pass.
Voice stays dark; `native-routes.json`, baselines and `src/` unchanged.
Deferred runtime remains with `59173bd0`; full-workspace narration issue
remains with `700073d6`.

- Malformed Plivo path error transport: Node signature function throws, Rust
  represents failure as `None` and verifier returns false. This stage proves
  rejection at signature boundary; it did not measure HTTP error-response
  parity for malformed webhook URLs. Check under cutover parity work before
  claiming exact status/body parity.
- Existing above-ceiling body-limit status and UTF-16 counting deviations stay
  parked as previously recorded. No new plan item or settled decision reopened.
