# Item #66: independent codemode QA

Scope: commit `10244a13`, local branch `rust-port`, decision D2. Only the
codemode host/VM boundary is under test. Worker and WebSocket integration
remain separate work items.

The sections below preserve the original QA run, which was blocked on the
unfiltered workspace gate. The browser-exit fix and its independent rerun are
recorded separately at the end of this report.

## Added tests

Six tests in `crates/octipus-tools/tests/codemode_boundaries.rs` cover:

- Routed discovery with embedding rankings, hiding routes whose dispatcher is
  absent, and dispatch through the real handler name with wrapped arguments.
- Rejecting missing required fields, null, arrays and string arguments before
  the host is called.
- Failed-script store rollback while retaining completed tool side effects.
- Fresh VM globals and prototypes between calls on the same handler.
- Cancellation of an infinite CPU loop using a pre-cancelled token, without
  depending on timer scheduling. A ten-second outer watchdog catches hangs.
- Twenty independent VM starts, checking each result and reporting elapsed
  time without a machine-dependent timing assertion.

Fixtures have private state, no network, no credentials, and no shared database.
Existing tests cover exact UTF-8 source limits, output/store/heap limits,
timeouts and recovery, tool aliases and collisions, fatal host failures,
untrusted envelopes and explicit media selection.

## Verified commands

Commands run in `rust/` unless stated otherwise. Results in this table are
historical observations from the original codemode QA stage, not claims about
the later browser-exit verification run.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test codemode_boundaries` (before edits) | 0 | 13 passed, 0 failed |
| `cargo fmt` | 0 | formatting applied to new tests |
| `cargo test -p octipus-tools --test codemode_boundaries -- --nocapture` | 0 | 19 passed, 0 failed; 20 VM starts in 479.136567 ms |
| `cargo fmt --check` | 0 | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | clean |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` (baseline) | 101 | completed targets: 846 passed, 20 ignored; browser target terminated after stalling |
| `env PATH=/nonexistent ./target/debug/deps/codemode_boundaries-4413abc8839d4495 --test-threads=1` | 0 | 19 passed, 0 failed |
| `/home/patrice/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/cargo rustc --offline -p octipus-tools --lib -- -C debuginfo=1` | 0 | recompiled octipus-tools with PATH restricted to the Rust toolchain bin and RUSTC set to its absolute path |
| `conformance/`: `npm test` | 0 | 205 harness tests plus 14 nested security tests; zero failures |
| `conformance/`: `npm run lint` | 0 | 53 files checked |
| `conformance/`: `npm run typecheck` | 0 | clean |
| `conformance/`: `npm run coverage` | 0 | coverage ratchet passed |

The restricted-PATH compilation reused compiled dependencies; it is not a
clean-room rebuild of every dependency. The direct test-binary run had no
Node/npm on PATH and exercised all codemode tests. The prelude is compiled
into the Rust library by `include_str!("prelude.js")`; JavaScript source is
intentional under D2. Node remains necessary for the conformance test tooling
and the still-proxied backend, not for this codemode library.

The Node fixture contains 43 cases (18 successful, 25 expected errors). Its
comparison test passed, including message heads, nested-call counts, status,
and recorded output lengths. The fixture was not regenerated. No new live
Node differential recording or full-stack browser run was performed for this
library-only item.

## Coverage and limitations

Contract coverage remains HTTP 212/796 (26.6%), client WS 4/26 (15.4%), server
WS 6/24 (25.0%), MCP 88/88 (100%). These are scenario inventory counts, not
instrumented Rust line/branch coverage. No line/branch percentage was measured.

No product failure was reproduced by the added tests. Existing deviations stay
explicit: catchable OOM differs in QuickJS-ng; JSON-options parse details differ;
tool arguments have a 128-level nesting limit; lone surrogates become U+FFFD;
engine stack frames are excluded from the fixture message comparison.

All four npm commands warned:

> npm warn Unknown env config "store-dir". This will stop working in the next major version of npm. See `npm help npmrc` for supported config options.

Their actual exit codes were zero. No backend or reference-source changes,
route promotion, push, GitHub action or plugin-runtime change was made.

## Workspace blocker

The unfiltered baseline command was
`cargo test --workspace --no-fail-fast -- --test-threads=1`, with output saved
to `qa-codemode-baseline.log`. It was launched before the added tests and used
the original 13-test codemode binary; the separate targeted runs above compiled
and ran all 19 tests after the edits.

`browser_parity::rust_matches_node` stopped progressing. Process inspection
observed test PID 3218270 waiting in `futex_wait_queue`, its Python fixture
3219372 waiting in `pipe_read`, and Chrome child 3219997 defunct. The browser
test had been running for more than two minutes. This is evidence of a stalled
serial run, not a diagnosis of why Chrome exited or where the wait originated.

To bound the stalled run and let `--no-fail-fast` execute the remaining
targets, this stage ran `kill -TERM 3218270 3219372` (exit 0). Cargo reported:

```text
error: test failed, to rerun pass `-p octipus-tools --test browser_parity`
process didn't exit successfully: `/home/patrice/Github Rep/octipus-rust/rust/target/debug/deps/browser_parity-162f317083597db7 --test-threads=1` (signal: 15, SIGTERM: termination signal)
```

Severity: high, required-gate blocker; no browser root cause is claimed.
Follow-up `32c89c8c-e01b-45e6-bf78-65ce75b7b26a`, **Bound serial browser parity
hangs after Chromium exits**, was inserted before this item. Existing #150
tracks concurrent process-leak assertions; this observation was from a serial
run and occurred before any cleanup assertion returned. Browser fixes are
outside item #66 and were not attempted here.

After that prerequisite, rerun the full workspace suite against the added
tests and all Rust gates, then commit the test/report/handoff changes locally.
Do not treat the targeted codemode success as a passing unfiltered gate.

Final baseline result: exit 101, with `error: 1 target failed:` naming only
`-p octipus-tools --test browser_parity`. Completed targets reported 846 passed,
zero assertion failures and 20 ignored tests; the aborted browser binary has
no completed result summary and is not included in those counts.

Cleanup verification:
`docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}} {{.CreatedAt}} {{.Status}}"`
exited 0. All 12 remaining labelled containers predated this stage: six from
2026-11-28 07:29:01 CET (`octipus-rust-db-test-cron-3843810-*`), six from
2026-11-27 22:35:40 CET (`octipus-rust-db-test-2403948-*`). They were not
removed. `ps -p 2403948,3843810 -o pid,ppid,etime,stat,comm` returned an empty
process table and exit 1. The existing ownership-safe cleanup item
`3437be9a-96f8-498b-a13b-baf0d78c80bb` now carries these observations.
No container from this stage remains in that inventory; no arena container
was touched.

Acceptance: boundary parity met; Node-free codemode library compilation/runtime
checks met within the cache limitation above; four-green-Rust-gates criterion
not met. No commit was made. Preserve these working-tree tests and this report
for the prerequisite fix and a full, fresh rerun.

## Independent browser-exit verification — 2026-11-28

Starting point: `785de3d2` on `rust-port`, with the six uncommitted codemode
tests and original report preserved. The initial background baseline launcher
returned only its PID, without stdout or an exit code; that run is excluded
from verified results. A subsequent serial runner records each command's real
exit code and output under `rust/target/qa-66/`.

Hardened `browser_parity::early_browser_exit_fails_bounded_and_reaps_the_child`:
the Chromium selected for SIGKILL must be a direct child of this test binary,
and the error must include `headless browser exited (signal 9)`. Existing
assertions still require bounded calls, successful relaunch, bounded shutdown
and child reaping. This does not change the separate cross-process leftover
assertion issue tracked by pipeline item #150.

Verified commands in this rerun, with cwd `rust/`:

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test browser_parity -- --test-threads=1 --nocapture` | 0 | `4 passed; 0 failed; 0 ignored`; live Node and recorded-fixture comparisons included |
| `cargo test -p octipus-tools --test codemode_boundaries -- --test-threads=1 --nocapture` | 0 | `19 passed; 0 failed; 0 ignored`; 20 isolated VM starts in 256.55426 ms, observational |
| `cargo fmt --check` | 0 | clean after the browser test change |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | clean after the browser test change |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` | 0 | 856 passed, 0 failed, 20 ignored across 76 target summaries; 2112.884812 s |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |

Preliminary runs of the same fmt, clippy and deny commands also exited 0 before
the browser test change. The final table above records the gates after that
change. In the full workspace run, browser parity passed 4/4 in 19.59 s and
codemode passed 19/19 in 3.50 s. No target was filtered out of the workspace
command. The 20 ignored tests remain explicitly reported, not counted as passes.

Conformance commands rerun with cwd `conformance/`: `npm test`, `npm run lint`,
`npm run typecheck`, `npm run coverage`, each exit 0. Evidence: 205 harness
tests and 14 nested security tests passed, lint checked 53 files, typecheck
clean, coverage ratchet passed. Coverage remains HTTP 212/796, client WS 4/26,
server WS 6/24, MCP 88/88. All four npm commands emitted the same historical
unknown `store-dir` warning quoted above.

These are contract scenario counts; no Rust line/branch coverage was measured.
No fixture was re-recorded. No full-stack web E2E was run for this item.

Cleanup verification command, cwd repository root:
`docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}} {{.CreatedAt}} {{.Status}}"`
exited 0. All containers created by this stage's suites were removed. The only
12 remaining labelled containers are the same older `cron-3843810-*` and
`2403948-*` containers recorded above; none was touched. No arena container
was touched.

Acceptance criteria are met for the browser-exit prerequisite. The historical
blocked status above is superseded by this captured four-green-gate rerun.
The six pending codemode tests and hardened browser regression are delivered
together with this report and the plan handoff. The original cause
of Chromium's exit remains unknown; no new product failure was reproduced.
Proxy table, native-route registry and Node reference directories are unchanged.
No push, GitHub action, plugin work or changes to decisions D1–D5 occurred.
