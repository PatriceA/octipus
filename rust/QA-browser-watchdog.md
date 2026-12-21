# Browser watchdog QA — item 66

Scope: independently verify `1fd9d7ba` on `rust-port`. Production changes remain
limited to the already committed browser-exit polling and Chromium launch flags.
This QA adds tests in `crates/octipus-tools/tests/browser_parity.rs`.

## Added coverage

- `owned_rewalks_seen_parents_and_rejects_stale_identities`: a shell starts in
  its own process group with an empty environment. A pipe handshake makes it
  fork only after its identity has been observed. The next ownership walk must
  discover its child, return no unrelated processes, and reject the same PID
  with a different start time. A 20-second outer watchdog bounds the handshake.
  Test-owned helpers are killed and reaped even when an assertion fails.
- `watchdog_cleans_success_and_failure_without_killing_unrelated_processes`:
  checks successful exit and panic through `completion_probe`. Both runs leave
  an environment-less helper in their process group; supervision must remove
  it, preserve the exit status, leave no owned process alive, and leave a
  separate unrelated helper running. `completion_probe` is a no-op unless
  explicitly enabled by its supervising test.
- Existing tests retain the Node/Rust differential browser comparison, recorded
  fixture comparison, forced Chromium exit with explicit signal-9 diagnostic,
  relaunch and reaping, and a five-second deadline around a stalled Tokio
  runtime with late detached descendants.

## Mutation evidence

Temporarily removed the `.chain(...)` that seeds `owned()` with previously seen
live parents. Ran:

```sh
cargo test -p octipus-tools --test browser_parity owned_rewalks_seen_parents_and_rejects_stale_identities -- --exact --nocapture
```

Exit 101: `late child missed`; `0 passed; 1 failed`. Restored the implementation
immediately. The same test then exited 0: `1 passed; 0 failed`. Its explicit
process-group guard also cleans the child the deliberately broken walk misses.
Raw mutation output and exit code: `target/qa66-independent/mutation.{log,exit}`.

## Focused checks

Commands run from `rust/`:

| Command | Exit | Evidence |
| --- | --- | --- |
| `cargo test -p octipus-tools --test browser_parity owned_rewalks_seen_parents_and_rejects_stale_identities -- --exact --nocapture` | 0 | 1 passed |
| `cargo test -p octipus-tools --test browser_parity owned_rewalks_seen_parents_and_rejects_stale_identities -- --exact` | 0 | 1 passed |
| `cargo test -p octipus-tools --test browser_parity watchdog_cleans_success_and_failure_without_killing_unrelated_processes -- --exact --nocapture` | 0 | 1 passed |
| `cargo test -p octipus-tools --test browser_parity watchdog -- --test-threads=1 --nocapture` | 0 | 2 passed; stalled-runtime deadline and both completion paths |

The last focused run measured supervision plus cleanup at 159.830 ms for success
and 147.552 ms for panic. These are observations, not performance guarantees or
machine-dependent thresholds. The existing stalled-run assertion requires
completion within 15 seconds with a five-second execution deadline.

The first clippy run on the new tests exited 101 with
`adding items after statements is confusing` (`clippy::items_after_statements`).
Moved the cleanup guard type and its implementation to module scope; subsequent
`cargo clippy --all-targets --all-features -- -D warnings` exited 0. No production
fix was needed.

## Conformance harness checks

Commands run from `conformance/`; logs and exact exit files are under
`rust/target/qa66-independent/conformance-*`.

| Command | Exit | Evidence |
| --- | --- | --- |
| `npm run test` | 0 | 205 passed; 0 failed/skipped |
| `npm run lint` | 0 | Checked 53 files; no fixes |
| `npm run typecheck` | 0 | TypeScript completed |
| `npm run coverage` | 0 | Coverage ratchet and native-group gate passed |

Contract coverage: HTTP 212/796 (26.6%), WS client-to-server 4/26 (15.4%),
WS server-to-client 6/24 (25.0%), MCP 88/88 (100%). This measures scenario
inventory, not Rust statement or branch coverage. Instrumented Rust coverage
was not run. These harness checks do not constitute a full application
conformance comparison or full-stack web E2E run.

All npm checks emitted the existing environment warning:
`Unknown env config "store-dir". This will stop working in the next major version of npm.`
No npm configuration was changed for this item.

## Workspace gates

Commands run from `rust/`. Raw logs and exit files are in
`target/qa66-independent/`.

| Command | Exit | Evidence |
| --- | --- | --- |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` (baseline) | 0 | 858 passed; 0 failed; 20 ignored |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` (final) | 0 | 861 passed; 0 failed; 20 ignored |
| `cargo fmt --check` | 0 | No format differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | No remaining warnings |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |

The baseline command started before the QA edits and executed the original
six-test workspace browser binary, including the forced-exit and stalled-run
regressions. The standalone focused checks use a different feature-unified
test binary. The second unfiltered workspace run rebuilt the workspace target
with the QA additions and completed all 76 targets (including doc-test targets).

That workspace browser target emitted `9 passed; 0 failed; 0 ignored` in
25.39 seconds, including both live Node and recorded-fixture comparisons,
forced Chromium exit/relaunch/reaping, the deterministic ownership regression,
success/panic cleanup with foreign-process preservation, and the stalled-runtime
deadline with detached-descendant cleanup. Child output is captured, so child
test summaries do not inflate workspace totals.

## Cleanup and scope

No dedicated Docker listing tool was discovered, so the approved host shell ran
`docker ps -a --filter label=octipus-rust-test=1 --format '{{.ID}} {{.Names}}'`
(exit 0). After both workspace runs, the inventory contained exactly the same
13 pre-existing test-container IDs observed during the baseline; no stage-owned
test container remained. Those pre-existing containers were not removed. No
arena container was changed.

No push or GitHub action was performed. `src/`, `mcp-server/`, `web/`, the
native-route registry and `conformance/coverage.json` have no diff. Only this
QA document, the browser test file and the plan handoff are committed by this
stage. The user's main Octipus checkout and both plugin-store checkouts were
not touched.

## Limits

The two Chromium launch switches remain a combined mitigation. This stage does
not isolate which switch prevents SIGTRAP, and does not repeat the prior stage's
30-iteration stress loop. Successful finite test runs do not prove a crash can
never recur. D1–D5, Node reference directories and proxy ownership are unchanged.
