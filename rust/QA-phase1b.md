# Phase 1b independent QA — 2026-11-24

Scope: commit `f6c87834`, Drizzle-compatible migration runner and sqlx pool.
All Cargo commands below ran in `/home/patrice/Github Rep/octipus-rust/rust`.
No reference backend files were changed.

## Commands and evidence

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo test` (baseline) | 0 | 52 passed, 0 failed, 0 ignored; all five original Postgres integration tests ran |
| `cargo fmt` | 0 | No output |
| `cargo test -p octipus-db -- --nocapture` (first added-test run) | 101 | 22 passed, 1 failed; pool test failed at initial connect with `Connect(PoolTimedOut)` |
| `cargo fmt --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile`; workspace pedantic lint remains enabled |
| `cargo test` (final) | 0 | 60 passed, 0 failed, 0 ignored; 10 Postgres integration tests ran |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |

The first pool test used a 50 ms connection/acquisition timeout, too short for
parallel container startup. The test now uses five seconds, still holding the
only pool connection to deterministically check acquisition timeout, then
release/reuse and pool closure. No product change was needed.

Final test group stdout: `11 passed`, `3 passed`, `13 passed`, `10 passed`,
`10 passed`, `3 passed`, `10 passed`; every group had zero failures/ignored.

## Added coverage

- `crates/octipus-db/tests/journal_edges.rs`: three tests for empty/invalid
  journal input, non-integer/out-of-range timestamps, invalid UTF-8 SQL,
  Windows traversal tags, signed timestamp limits and byte preservation.
- `crates/octipus-db/tests/migrate_pg.rs`: five tests for timestamp rather than
  id/hash watermark selection (including NULL parity), empty SQL and duplicate
  timestamps, recoverable extension permission failure, pool capacity/recovery/
  closure, and no-op migration timing. Every integration test owns a separate
  throwaway pgvector container.
- Original fresh-Rust and partial-Node/Rust dumps still match the contract byte
  for byte; original Node-migrated journal remains unchanged; original rollback
  and concurrent-Rust-runner tests still pass.

Inspected installed Drizzle `PgDialect.migrate` and `readMigrationFiles`, Node
`runExternalMigrations`, and contract dump flags/filters. Added tests preserve
their initial-watermark selection and journal ordering rules.

Benchmark observation from the focused run: `20 no-op migration runs:
13.204008ms`. Informational only; no host-speed threshold or Node performance
comparison. Instrumented line/branch coverage was not collected.

## Cleanup and limits

`docker ps -a --filter label=octipus-rust-test=1 --format {{.Names}}` exited 0
with empty stdout after the final suite. Docker integration tests used the
existing test helper; no dedicated Docker tool was registered. Unrelated
containers were not changed. `git diff --check` exited 0; diff for `src/`,
`mcp-server/`, and `web/` was empty.

No product defects reproduced. Existing limits remain: concurrent Node/Rust
migration is not coordinated because Node takes no advisory lock; sqlx logs
Postgres notices; zero connection timeout maps to 24 hours in the pool adapter.
Phase 1c proxy and full Rust-front conformance remain outside this item.
