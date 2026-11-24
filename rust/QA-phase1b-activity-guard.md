# Phase 1b activity-guard QA — 2026-11-24

Starting revision: `a2de88c0`, branch `rust-port`. Scope: migration safety
after the pure-DML concurrency fix. Commands below ran in
`/home/patrice/Github Rep/octipus-rust/rust` unless stated otherwise.

## Findings and changes

Two high-severity safety gaps reproduced before the fix:

- With a second connection in a transaction and `track_activities=off`, the
  Rust runner applied pending work. Probe output:
  `Ok(MigrateReport { applied: ["second"], previous: Some(1) }); committed rows: 1`.
- With Rust logged in as a distinct non-superuser, PostgreSQL redacted the
  other role's activity, including `backend_type`, `state` and `xact_start`.
  The same pending-work probe returned the same applied migration and one
  committed row. An invisible Node migrator could therefore bypass the guard.

The guard now fails closed for disabled/redacted activity, including a NULL
backend type. It preserves the Rust advisory-lock and blocked-reader exemptions
and skips activity checks when no migrations are pending. Error text and the
operator README describe the new reason for waiting. A redacted idle session
can also delay pending work: restore visibility or close that session to retry.

Added three deterministic integration tests in
`crates/octipus-db/tests/migrate_pg.rs`, each with its own disposable container:

- `hidden_foreign_role_activity_cannot_bypass_migration_guard`: proves real
  cross-login redaction, requires `ConcurrentMigration` without changed data or
  journal, permits a no-op, then applies once after the hidden session closes.
- `disabled_activity_tracking_cannot_bypass_migration_guard`: repeats those
  boundaries with tracking disabled on the competing session.
- `cancelling_a_statement_rolls_back_and_releases_journal_lock`: synchronizes on
  an executing statement through `pg_stat_activity`, cancels it through
  PostgreSQL, checks the failing migration tag and statement index, unchanged
  journal and rolled-back DDL, then successfully retries. The journal read has
  a five-second database timeout to detect leaked locks.

Existing unit tests retain hash, breakpoint, timestamp and invalid-journal
coverage. Existing integration tests retain fresh/Node/partial schema parity,
transaction rollback, Node/Rust races and pool queuing. No HTTP API changed.

## Command evidence

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo test` (baseline) | 0 | 65 passed; 14 PostgreSQL integration tests |
| `cargo test -p octipus-db --test migrate_pg cannot_bypass_migration_guard -- --nocapture` (before fix) | 101 | 0 passed, 2 failed: disabled tracking bypass; role fixture initially lacked database CREATE privilege (`42501`, `permission denied for database octipus`) |
| `cargo test -p octipus-db --test migrate_pg hidden_foreign_role_activity_cannot_bypass_migration_guard -- --nocapture` (corrected fixture, before fix) | 101 | 0 passed, 1 failed: redacted activity bypass, one committed row |
| `cargo fmt` | 0 | No output |
| `cargo test -p octipus-db --test migrate_pg cannot_bypass_migration_guard -- --nocapture` (first guard correction) | 101 | 1 passed, 1 failed: NULL backend type still excluded hidden sessions |
| `cargo test -p octipus-db --test migrate_pg cannot_bypass_migration_guard -- --nocapture` (complete guard correction) | 0 | 2 passed, 0 failed |
| `cargo test -p octipus-db --test migrate_pg cancelling_a_pending_migration_rolls_back_and_releases_journal_lock -- --nocapture` (task-abort experiment) | 101 | 0 passed, 1 failed: `57014`, `canceling statement due to statement timeout` on journal read |
| `cargo test -p octipus-db --test migrate_pg cancelling_a_statement_rolls_back_and_releases_journal_lock -- --nocapture` (explicit server cancellation) | 0 | 1 passed, 0 failed |
| `cargo fmt --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile`; workspace pedantic remains enabled |
| `cargo test` (full suite after guard fix) | 0 | 68 passed, 0 failed, 0 ignored; all 17 PostgreSQL integration tests ran |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test -p octipus-db --test migrate_pg no_op_migration_benchmark -- --nocapture` | 0 | 1 passed; `20 no-op migration runs: 113.988774ms` |

Full-suite group counts: 11, 3, 13, 10, 11, 3, 17. All groups report zero
failures and ignored tests. Benchmark is informational, with no host-speed
assertion. Instrumented line/branch coverage was not collected.

## Acceptance

All five Phase 1b acceptance criteria are met by the full-suite run:
fresh Rust schema and partial Node/Rust schema match `contract/db-schema.sql`
byte for byte; a Node-migrated database produces no new journal entries;
failing statements roll back; all four Rust gates exit zero.

`serve` remains migration-free. No changes to `src/`, `mcp-server/` or `web/`.
After tests, repository-root command
`docker ps -a --filter label=octipus-rust-test=1 --format {{.Names}}`
exited zero with empty stdout. Tests remove their own containers; no unrelated
container was changed.

## Open issue outside this item

The task-abort experiment found that dropping a task-owned connection during
`SELECT pg_sleep(60)` does not guarantee prompt PostgreSQL transaction cleanup:
the journal remained locked past a five-second statement timeout. This is
distinct from explicit server statement cancellation, which rolls back and
passes. Medium severity: an aborted future can delay subsequent migrations;
no partial commit was observed. Follow-up plan item
`380dd1c0-2f66-481a-9a1f-36dabf5b4f09` records the reproducer and required
bounded-lock-release regression. No fix for task abortion is claimed here.

The existing post-startup pool connection-timeout deviation remains Phase 2
work. Root npm tests and Phase 1c remain separate plan items.

## Process test flake re-check (after 6da3e1bd)

QA had seen `serve_exposes_health_and_drains_on_sigterm_and_sigint` fail
intermittently with `ConnectionReset`. Commit `6da3e1bd` replaced connect
polling on a released port with waiting for the child's own
`octipus front listening` log line (emitted after `bind` in `main.rs`), and
retries on a new port when the child exits first. The retry relies on `serve`
exiting non-zero without the readiness line when the port is taken; the new
test `serve_fails_loud_without_listening_when_port_is_taken` pins that.

Evidence from `rust/`:

| Command | Exit | Result |
|---|---:|---|
| `cargo test --workspace` before the new test, three consecutive runs | 0, 0, 0 | 68 passed, 0 failed each |
| `cargo test -p octipus --test process`, 20 loops while `cargo test -p octipus-db --test migrate_pg` ran concurrently | 0 ×20; 0 | 0 process failures; 17 PostgreSQL tests passed |
| `cargo fmt --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo test --workspace` | 0 | 69 passed, 0 failed |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |

The original `ConnectionReset` was never reproduced, so the root cause
(a foreign listener on the released port) stays a strong hypothesis. No
`octipus-rust-test=1` containers remained afterwards.

## Independent final QA after b79e7679 — 2026-11-24

Started from clean `rust-port` at `b79e7679`. Existing `cargo test` ran first
and exited 0, including all 17 PostgreSQL integration tests. Added three
regressions without changing production code:

- `bin/octipus/tests/process.rs`:
  `migrate_skip_requires_the_exact_true_value_and_bypasses_file_loading`
  checks empty, `false`, `TRUE`, `1` and `true`. Only the exact value `true`
  succeeds with a nonexistent migrations directory and unreachable database;
  other values report the missing journal rather than skipping.
- Same file: `migrate_resolves_default_and_custom_directories_from_the_process_cwd`
  checks the default path and an explicit relative path containing spaces.
  Both find a fixture journal and report its missing SQL file before connecting.
  Each test uses an isolated temporary directory and a cleared child environment.
- `crates/octipus-db/tests/migrate_pg.rs`:
  `journal_insert_failure_rolls_back_successful_sql_and_all_pending_entries`
  installs a trigger that rejects the second pending journal insert after both
  SQL bodies succeed. Requires database error `P0001`, unchanged prior journal,
  no pending data visible from a second connection, and successful retry after
  removing the trigger. A five-second statement timeout bounds leaked-lock
  detection. Test owns and removes its PostgreSQL container.

The binary's dev-dependencies and lockfile add the already-workspace-owned
`tempfile` dependency for those isolated fixtures; no version change.

Commands from `rust/`, in order:

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test` (baseline) | 0 | All groups passed, including 17 PostgreSQL tests |
| `cargo test -p octipus --test process migrate_` | 0 | `3 passed; 0 failed; 0 ignored`, 3 filtered |
| `cargo test -p octipus-db --test migrate_pg journal_insert_failure -- --nocapture` | 0 | `1 passed; 0 failed; 0 ignored`, 17 filtered |
| `cargo fmt --check` (first attempt) | 1 | Formatting diff for the new three-element `.args` array |
| `cargo fmt` | 0 | No output; corrected that array layout |
| `cargo fmt --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile`; workspace pedantic enabled |
| `cargo test` (final) | 0 | 72 passed, 0 failed, 0 ignored; 18 PostgreSQL tests |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test -p octipus-db --test migrate_pg no_op_migration_benchmark -- --nocapture` | 0 | `1 passed; 0 failed`; `20 no-op migration runs: 129.447964ms` |

Final group counts: 11 + 6 + 13 + 10 + 11 + 3 + 18 = 72. Schema parity,
Node no-op/partial completion, rollback, mixed-runtime concurrency, pool
queuing and activity visibility checks all ran. Benchmark is informational,
without a host-speed threshold. No instrumented coverage was collected;
test counts are not a line/branch coverage percentage.

Root commands `git diff --check` and
`git diff --name-only -- src/ mcp-server/ web/` exited 0 with empty output.
No dedicated Docker tool was discoverable; registered shell command
`docker ps -a --filter label=octipus-rust-test=1 --format {{.Names}}`
exited 0 with empty output after the final tests. No unrelated container was
changed. No new product defect found. Previously tracked task-abort lock
retention and Phase 2 runtime pool timeout remain unresolved; this QA does
not claim to fix or re-test them. Root npm re-green is a separate item and
was not run here. Rust-front conformance remains the Phase 1 gate.
