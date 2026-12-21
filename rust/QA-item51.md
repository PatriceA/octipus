# Item 51 independent QA — 2026-11-26

Scope: local `rust-port`, implementation commit `b13d8426`. This QA covers
the personal, unattended, environment-free filesystem executor shipped by
that commit. It does not claim completion of the broader executor scope in
plan item `32fc2637` (3e-2b). No production Rust or Node code was changed.

## Added tests

- `crates/octipus-tools/tests/executor_parity.rs`:
  `permission_condition_edges_match_node` compares eight policy cases with
  Node's real middleware: a whole-day/all-days window, an empty hour window,
  an empty day list, null/zero/negative/string rate configuration and an
  unsupported condition. It checks the permission reason, allowed/blocked
  answers, audit rows and absence of new recovery actions.
- The same file's `rate_limit_boundary_and_revalidation_match_node` permits
  one write and refuses the next. It compares answers, file trees and DB
  rows with Node; the shared counter must be exactly two, proving that the
  mutation's permission recheck did not consume another token. The TTL must
  be positive and bounded by the configured window. Only the live countdown
  is excluded from exact answer equality; its format and range are checked.
- `crates/octipus-api/tests/pipeline_pg.rs`:
  `filesystem_execute_native_errors_and_proxy_boundaries` exercises the full
  HTTP pipeline against an isolated database and temporary workspace. It
  covers authentication, a native write, invalid argument types, a missing
  required parameter, ASK refusal without changing the file, audit/recovery
  counts, and fallback for both idempotency headers, escaped paths, another
  tool group, a non-JSON body and configured execution environments. The
  upstream is deliberately unavailable, so fallback has an observable
  `RouteKind::Proxied`/502 outcome.
- `crates/octipus-tools/tests/executor_edges.rs`:
  `spill_uses_utf16_threshold_and_private_workspace_files` checks the exact
  50,000-UTF-16-unit boundary with emoji, saved bytes, sanitized call id,
  owner-only file/directory permissions and refusal to follow an output
  directory symlink outside the workspace.
- `crates/octipus-tools/tests/executor-peer.ts` now initializes and closes
  the real PostgreSQL storage provider. Rate policies need it; initializing
  only the database had left that branch untestable in the peer harness.

Tests own disposable databases and directories. Time-window cases do not
depend on the current hour/day. No baseline fixture was re-recorded.

## Baseline and focused verification

Commands below ran from `rust/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools` (before edits) | 0 | 30 passed, 0 failed |
| `cargo test` (before edits) | 0 | Durable activity event 542446: `code: 0`, `kind: exit`, duration 385922 ms |
| `cargo test -p octipus-tools --test executor_parity` (final focused run) | 0 | 5 passed, 0 failed |
| `cargo test -p octipus-api --test pipeline_pg filesystem_execute_native_errors_and_proxy_boundaries` (final focused run) | 0 | 1 passed, 0 failed, 25 filtered out |
| `cargo test -p octipus-tools --test executor_edges -- --nocapture` | 0 | 11 passed, 0 failed; 1000 workspace reads: 50.840102 ms |

The read benchmark is observational and has no machine-dependent pass
threshold. It measures workspace reads, not middleware or HTTP latency.
No Rust line/branch coverage was measured.

The initial full-suite codemode wrapper returned
`Error: Execution timed out after 300000 ms`; its shell call completed
afterwards. `get_agent_activity` recovered the actual exit 0. The final
gate rerun stores logs and exit codes independently of that wrapper.

Two intermediate test invocations exited 101 and were corrected:

1. Executor parity: 3 passed, 2 failed. The Node peer returned
   `Storage provider not initialized — call initializeStorage() first` for
   rate limits. The test also incorrectly expected a generic approval-channel
   reason rather than the preserved permission-condition reason. Fixed the
   harness and assertion; the final focused run passed all five tests.
2. HTTP integration: 0 passed, 1 failed. Invalid `args` produced 422 while the
   test expected 400. Corrected the schema-validation expectation; the final
   focused run passed.

An exploratory `rg` invocation exited 2 because a glob was passed without a
shell and `src/storage/index.ts` was the wrong path. Searching `src/db`
located `src/db/storage/index.ts`; no dependency or service was missing.

## Final gates

Logs and individual exit files: `conformance/runs/i51-qa/` (git-ignored).

| Command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `cargo fmt --all --check` | `rust/` | 0 | No formatting differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | `Finished dev profile` |
| `cargo test` | `rust/` | 0 | 616 passed, 0 failed, 9 ignored (sum of actual test result rows) |
| `cargo deny check` | `rust/` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `npm test` | `conformance/` | 0 | Nested runner: `pass 14`, `fail 0`; main runner: `pass 205`, `fail 0` |
| `npm run lint` | `conformance/` | 0 | `Checked 53 files in 35ms. No fixes applied.` |
| `npm run typecheck` | `conformance/` | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` | `conformance/` | 0 | HTTP 212/796; WS 4/26 + 6/24; MCP 88/88; native-group gate passes |

Short stdout excerpts from the final workspace run:

```text
test result: ok. 26 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 43.10s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 36.40s
```

The first row is the full HTTP pipeline suite, including the new native-route
regression. The second is executor parity, including both new policy tests.
Coverage above measures contract operations, not Rust line/branch coverage.
The npm commands emit the existing warning
`Unknown env config "store-dir". This will stop working in the next major version of npm.`
Their exit codes remain zero.

| Comparison command | Cwd | Exit | Evidence |
|---|---|---:|---|
| `CONFORMANCE_TARGET=rust npm run compare` (run 1) | `conformance/` | 1 | `✓ 08-tools.json`; `22 recording(s) differ from the baseline` |
| `CONFORMANCE_TARGET=rust npm run compare` (run 2) | `conformance/` | 1 | `✓ 08-tools.json`; same 22 differing recordings |
| `CONFORMANCE_TARGET=node npm run compare` | `conformance/` | 1 | `✓ 08-tools.json`; same 22 differing recordings |
| `../node_modules/.bin/tsx --tsconfig ../tsconfig.json runs/i51-qa-direct.ts` | `conformance/` | 0 | All 40 current Node/Rust recordings equal; `{ differing: 0 }` |

The direct comparison helper reuses the existing comparator without adding
or broadening normalization. Its complete disposable source is:

```ts
import { compareDirs } from '../src/compare.ts';

const differing = compareDirs('runs/node', 'runs/rust');
console.log({ differing });
process.exitCode = differing ? 1 : 0;
```

An earlier inline `tsx --eval` invocation entered a REPL rather than running
the expression. Its own processes were terminated; the command returned 143
with empty stdout/stderr. The file-based command above then completed in
342 ms. This probe failure is not a missing runtime or a conformance result.

The tools exchanges and DB snapshot equal the committed baseline in both
Rust runs. `backend-rust.log` has zero `"toolId":"filesystem"` occurrences;
the Node reference log has two. The new HTTP regression independently checks
the native route and the fallback boundaries with `RouteKind`.

The complete comparisons are **not green**: both targets differ from the
stale baseline. Current Node and Rust recordings are mutually equal, including
the existing scenario failures outside the tools group. Baseline maintenance
remains `0a133e1c`; no baseline was changed here.

## Cleanup and repository state

`docker ps -a --filter label=octipus-rust-test=1 --format {{.Names}}` and
the equivalent `octipus-conformance=1` query both exit 0. Only the six
previously reported `octipus-rust-db-test-1131902-{0..5}` containers remain;
the conformance query returns none. No container created by this QA remains.
The old containers and all arena containers were left untouched.

No push or GitHub action was performed. `src/`, `mcp-server/`, `web/`,
contract fixtures and the native route registry are unchanged.

## Scope and remaining acceptance limits

The proxy table is unchanged: only the filesystem execute endpoint is native,
for the currently supported caller scope. Other tool ids stay proxied. Requests
with either nonempty idempotency header, escaped paths, non-JSON bodies,
configured execution environments or no settings snapshot stay with Node.

The implementation handoff's broader exclusions remain in `32fc2637`:
attended approval waiting, environment/run grants, extension hooks beyond the
run log, untrusted/MCP envelopes, transcript rows, file-change events and
agent-loop spilling. These tests do not turn the reduced implementation into
completion of those requirements. Existing cross-process recovery-lock and
spill-preview deviations remain documented in the port plan.

The known baseline drift since upstream #595 is tracked in `0a133e1c`.
This QA does not re-record the baseline or fix unrelated route groups.
Full-stack web E2E and live-provider evals were not run in this item.
