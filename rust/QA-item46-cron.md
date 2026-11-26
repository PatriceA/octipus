# Item 46 cron-claim QA — 2026-11-26

Scope: schedule-hook claim library at `542c85f1`, branch `rust-port`.
No production behavior, route ownership, Node reference files or upstream repositories changed.

## Added tests

All four live in `crates/octipus-api/tests/cron_interop.rs`:

- `one_shot_handles_every_json_truthiness_class`: false/null/zero/empty-string and true/nonzero/string/array/object combinations, absent fields and malformed top-level values.
- `due_boundary_and_millisecond_claim_are_exact`: a fixed timestamp; exact equality, one microsecond before/after, null schedule, disabled and non-schedule hooks; Node-style millisecond snapshots can claim a microsecond row; stale recurring claims cannot write twice.
- `stale_edits_invalid_configs_and_database_errors_preserve_hooks`: reschedule/disable/clear/delete after read; missing/null/non-string/invalid cron configs stay unchanged; another valid hook still claims; invalid timestamp SQL rolls back; closed pools return errors.
- `benchmark_contended_claims_from_identical_snapshots`: four independently connected clients synchronize after reading identical 32-hook snapshots. All 128 CAS attempts yield exactly 32 unique winners. Timing is observational, without a speed threshold.

Existing real-Node workers-off and workers-on controls also pass.
Each database test owns a throwaway Docker Postgres container; process/container cleanup uses existing guards. No live database is used.

## Commands and actual outcomes

Commands below ran in `rust/`, except rows explicitly marked `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test` (baseline before edits) | 0 | Existing suite completed successfully |
| `cargo fmt --all` (during test authoring, four runs) | 0 each | Formatting applied |
| `cargo test -p octipus-api --test cron_interop -- --nocapture` (first authoring run) | 101 | Compile error E0277: dynamic SQL strings require SqlSafeStr; replaced formatted SQL with literal statements |
| Same focused command (second run) | 101 | 5 passed, 1 failed: incorrect expectation that explicit updated_at survives database trigger |
| `cargo test -p octipus-api --test cron_interop due_boundary_and_millisecond_claim_are_exact -- --nocapture` (diagnostic) | 101 | 0 passed, 1 failed; stored updated_at came from database clock |
| `cargo test -p octipus-api --test cron_interop -- --nocapture` (corrected tests) | 0 | `test result: ok. 6 passed; 0 failed; 0 ignored` |
| `cargo test -p octipus-api --test cron_interop due_boundary_and_millisecond_claim_are_exact -- --nocapture` (deliberate mutation) | 101 expected | 0 passed, 1 failed at duplicate recurring-claim assertion |
| `cargo fmt --all --check` | 0 | Clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test` (final, restored implementation) | 0 | Sum of runner summaries: 536 passed, 0 failed, 6 ignored; cron binary: 6 passed (all six cron tests passed) |
| `npm test` (`conformance/`) | 0 | `tests 205`, `pass 205`, `fail 0` |
| `npm run lint` (`conformance/`) | 0 | Checked 53 files; no fixes applied |
| `npm run typecheck` (`conformance/`) | 0 | TypeScript check completed |
| `npm run coverage` (`conformance/`) | 0 | Contract ratchet and native-group gate pass |

Mutation: replaced the next_run_at comparison with `AND $5::bigint IS NOT NULL`, retaining bind arity. The same recurring snapshot then claimed twice, so the new assertion failed. A Python finally block restored `cron.rs` byte-for-byte; the restored implementation passed all final gates.

The boundary diagnostic was a test-authoring error, not a production bug. The existing `update_hooks_updated_at` trigger invokes `update_updated_at_column()`, which sets `NEW.updated_at = NOW()` (contract/db-schema.sql). The corrected test checks exact next_run_at, enabled state and complete state preservation after a lost CAS.

## Benchmark and coverage

Focused benchmark output:
`cron claim benchmark: 4 clients, 32 slots, 128 CAS attempts, 32 winners; slowest client 503.246113ms`.
This excludes database startup/migrations and includes contended database round trips. No Node speed comparison or instrumented Rust code coverage was measured.

Contract coverage is unchanged: HTTP 212/796 (26.6%), client-to-server WS 4/26 (15.4%), server-to-client WS 6/24 (25.0%), MCP 88/88 (100.0%). No backend differential comparison or full-stack web E2E was rerun in this bounded QA item.

npm emitted: `npm warn Unknown env config "store-dir". This will stop working in the next major version of npm. See npm help npmrc for supported config options.`
All four conformance commands still exited 0.

## Ownership and remaining limits

Cron topic owner remains Node. The Rust binary starts no cron loop, and hook firing is unported. Existing follow-ups 3d-2 (`33cdbc20`) and 3d-3 (`f1337bcd`) retain firing/ownership and task-event wakeups. Node must run with `OCTIPUS_BACKGROUND_WORKERS=off` beside a Rust claim consumer. Invalid cron configs continue rather than aborting the rest of the tick, the implementation's already recorded Node deviation.

No new production defect found. No pushes or GitHub actions performed.

Cleanup checks: both docker ps -a label filters (octipus-rust-test=1 and octipus-conformance=1) exited 0 with empty stdout. git diff --exit-code -- src/ mcp-server/ web/ rust/crates/octipus-api/src/cron.rs exited 0. git diff --check exited 0.
