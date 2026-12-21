# Full-stack web E2E independent QA — 2026-11-25

Scope: pipeline item `dca4c348-d24e-443b-a848-417df6d23ae6`, plan §6 layer 2.
Implementation under test: `848ff336`. A concurrent documentation-only commit,
`e72b5dca`, arrived during verification and was preserved. No outward Git action
was performed. Tests ran through the registered host shell; they require the
existing browser runtime and throwaway PostgreSQL services.

## Added tests and fix

`test/fullstack-qa.test.ts` adds 11 deterministic tests: HTTP and WebSocket
stub suppression while preserving asset interception; registration with JSON
and cookie tokens; duplicate-registration errors, missing tokens, invalid JSON
and rejected authentication; real local HTTP integration of the stub checker
(status and nested type drift, missing routes, write-only routes, fixture ids,
wildcards, fallthrough and default deduplication); malformed backend JSON;
transport failure; and an observational 1,000-row shape-comparison benchmark.
Each HTTP test owns a server on an ephemeral loopback port and closes it in
`finally`. No shared mutable fixture state or live credentials are used.

Medium severity bug reproduced: a stub returning `{ rows: [] }` and a backend
returning HTTP 200 with `broken JSON` were reported as `match`. The checker
converted the parse error to `null`, which its shape rules deliberately accept.
The new regression failed with `'match' !== 'drift'`; `src/stub-drift.ts` now
reports `API response is not valid JSON (status 200)` as drift. Transport errors
still propagate. The actual Node stub report is unchanged and remains committed.

## Commands and results

All commands below ran in `conformance/`, except the Rust gates in `rust/`.

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` before changes | 0 | 109 passed, 0 failed |
| `npm test` with the malformed-JSON regression, before its fix | 1 | 117 passed, 1 failed; `'match' !== 'drift'` |
| `npm test` after fix and all new tests | 0 | `tests 120`, `pass 120`, `fail 0` |
| `npx tsx --tsconfig ../tsconfig.json --test test/fullstack-qa.test.ts` | 0 | `pass 11`, `fail 0`; 1,000 comparisons in 3.54 ms (observational, no timing assertion) |
| `npm run lint` | 0 | Checked 19 files; no fixes applied |
| `npm run typecheck` | 0 | No TypeScript diagnostics |
| `npm run coverage` | 0 | Ratchet unchanged; native groups: none |
| `env BACKEND=node npm run fullstack -- --reporter=dot --workers=12` | 0 | `102 passed (19.1s)` |
| `env BACKEND=rust npm run fullstack -- --reporter=dot --workers=12` | 0 | `102 passed (18.5s)` on final code; earlier run also exited 0 |
| `env BACKEND=node npm run fullstack -- --drift` | 0 | `stub-drift.md: 14 drifted of 59` |
| `cargo fmt --check` | 0 | No diagnostics |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo test` | 0 | 112 passed, 0 failed, including 20 PostgreSQL integration tests |
| `cargo deny check` | 0 | No diagnostics |

An intermediate `npm run typecheck` exited 1 after a static import pulled the
web stubs into this package's typecheck: `../tests/web/fixtures/api-stubs.ts(95,19):
error TS2741: Property 'topic' is missing in type '{ id: string; name: string;
provider: string; isDefault: boolean; }' but required in type '{ id: string;
name: string; provider: string; isDefault: boolean; topic: string; }'.`
The test now imports the fixture by URL like the shipping runner; no web or
stub change was made. Subsequent typecheck exited 0.

The first Node E2E invocation used the background tool, whose result exposed
only a PID and no completion exit code. That invocation is not counted as
verification evidence; the foreground rerun above supplies the exit code.

Non-failing warnings observed: npm unknown `store-dir` config; Tailwind
`SOURCEMAP_BROKEN`; Node experimental localStorage warning. No check was retried
to obtain a passing test result. API stubs, web source and exclusions are unchanged.

## Coverage and limits

Full-stack selection: 102 tests. Exclusions with reasons remain in `README.md`
and `fullstack-excluded.json`: 75 whole specs plus 155 tests in 33 other specs.
This is the selected full-stack suite, not all 663 stubbed tests.
Stub report: 59 routes, 28 match, 14 drift, 17 not checkable. Refreshing the
14 drifted stubs remains outside this item.

Contract coverage remains HTTP 88/796 (11.1%), WS client/server 4/26 (15.4%)
and 6/24 (25.0%), MCP 15/88 (17.0%). No instrumented code coverage percentage
was measured. Differential comparisons were not rerun in this QA stage;
the checker change does not alter recordings or normalization.

Proxy state unchanged: all contract traffic goes through Node; top-level
health, metrics and static assets remain native. Rust-front success does not
establish a native Rust backend port.

Final `docker ps -a` checks filtered by `octipus-conformance=1` and separately
by `octipus-rust-test=1` plus `octipus-rust-db-test-` returned empty stdout,
exit 0. Every test-created container was removed; arena containers untouched.
