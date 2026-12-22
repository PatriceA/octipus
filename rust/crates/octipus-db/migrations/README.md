# Schema migrations

The database schema is owned by the plain SQL files in this directory (phase 7 of
`docs/plans/rust-port-plan.md`). They were moved here unchanged from the Node
backend's `src/db/migrations`, so every hash and timestamp in
`drizzle.__drizzle_migrations` of a database migrated by Node still matches,
and `octipus migrate` (`crates/octipus-db/src/migrate.rs`) continues such a
database where Node stopped. `drizzle-kit` is no longer used; its snapshots in
`meta/` were dropped because nothing reads them.

## Adding a migration

1. Create `NNNN_short_name.sql`, where `NNNN` is the last tag's number plus one
   (zero-padded to four digits). Separate statements with
   `--> statement-breakpoint` on its own line; each part runs as one
   simple-query statement, all pending migrations in one transaction.
2. Append the journal entry to `meta/_journal.json`:
   `{"idx": <entries length>, "version": "7", "when": <ms, greater than the last entry's>, "tag": "NNNN_short_name", "breakpoints": true}`.
   The runner applies every entry whose `when` is greater than the newest
   applied `created_at`, so `when` must grow.
3. Never edit or reorder a file that is already in the journal: databases that
   applied it would not pick up the change.
4. Re-record `contract/db-schema.sql` from a fresh database migrated by the
   Rust runner (from `rust/`):
   `RECORD_DB_SCHEMA=1 cargo nextest run -p octipus-db -E 'test(fresh_database_migrated_by_rust_equals_the_contract_dump)'`,
   review the diff, then run `cargo nextest run -p octipus-db`:
   `repository_journal_matches_its_files` checks the rules above.

Tags before `0214` keep their Drizzle history (`0082` is used twice, `0141` is
missing); the numbering rule applies from `0214` on.
