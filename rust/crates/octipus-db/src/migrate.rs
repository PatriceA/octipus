//! Migration runner compatible with the Node backend's Drizzle migrations.
//!
//! Reproduces `runExternalMigrations` in `src/db/migrate.ts`, which calls
//! drizzle-orm's `readMigrationFiles` (`drizzle-orm/migrator.js`) and
//! `PgDialect.migrate` (`drizzle-orm/pg-core/dialect.js`):
//!
//! 1. `CREATE EXTENSION IF NOT EXISTS vector` and `"uuid-ossp"`; a failure is
//!    only a warning.
//! 2. Schema `drizzle` and table `drizzle.__drizzle_migrations
//!    (id SERIAL PRIMARY KEY, hash text NOT NULL, created_at bigint)`.
//! 3. The row with the greatest `created_at` is the last applied migration.
//!    Every journal entry whose `when` is greater is applied, in journal order,
//!    all of them in one transaction: the file is split on
//!    `--> statement-breakpoint`, each part executed, then
//!    `(sha256 hex of the file, when)` is inserted.
//!
//! A database migrated by Node is therefore never re-migrated, and either
//! backend can continue where the other stopped.
//!
//! Deliberate differences, none observable after a successful single run:
//! - All journal files are read and checked before the database is touched
//!   ([`read_migrations`]; Node creates the extensions first).
//! - One transaction covers steps 2 and 3. It starts with
//!   `pg_advisory_xact_lock`, so concurrent Rust runners serialise and never
//!   race on creating the bookkeeping table. Consequence: after a failed first
//!   run, the `drizzle` schema is rolled back too, where Node leaves the empty
//!   bookkeeping table behind.
//! - Node cannot see that advisory lock: Drizzle reads the last applied row
//!   *before* its own transaction, without any lock, and holds no lock Rust
//!   could see until its DML or its first bookkeeping insert. So the Rust
//!   transaction locks `drizzle.__drizzle_migrations` in `ACCESS EXCLUSIVE`
//!   mode, reads the watermark and, only if something is pending, checks that
//!   no other client session of this database may be a migrator that already
//!   read the old watermark ([`UNSAFE_SESSION`]): a session inside a
//!   transaction, or an idle one whose last statement touched the journal.
//!   Disabled tracking or cross-role redaction also counts as unsafe because
//!   the session's migration activity cannot be ruled out.
//!   Node's migrator keeps its single connection (`max: 1`) from that read
//!   until its commit, so it always matches. Sessions waiting for Rust's
//!   advisory lock (other Rust runners) and sessions blocked on reading the
//!   journal without a transaction id (a migrator that will read Rust's
//!   result) are safe. If an unsafe session exists, Rust rolls back, waits
//!   and retries; once Node has committed it finds nothing pending. After
//!   [`CONCURRENT_WAIT`] it gives up with [`MigrateError::ConcurrentMigration`].
//!   Consequence: pending migrations are not applied while another session
//!   holds a long transaction on the same database (a running Node app may
//!   delay Rust; nothing is ever applied twice).
//!   On a database without the bookkeeping table, Node and Rust racing to
//!   create it make one of them fail on the duplicate `CREATE TABLE`; nothing
//!   is applied twice.
//! - If the client disappears mid-run (aborted task, killed process), the
//!   server rolls the transaction back and releases its locks within about
//!   [`CONNECTION_CHECK_MS`] instead of when the running statement ends
//!   ([`bound_lock_retention`], Postgres 14+).
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};

/// The SQL migrations and their journal, relative to the repository root
/// (the default of `octipus migrate --migrations-dir`).
pub const MIGRATIONS_DIR: &str = "rust/crates/octipus-db/migrations";

/// Drizzle's statement separator in generated migration files.
pub const STATEMENT_BREAKPOINT: &str = "--> statement-breakpoint";

/// Advisory lock key held while migrations run (ASCII "octi-mig").
const LOCK_KEY: i64 = 0x6f63_7469_2d6d_6967;

/// How long [`migrate`] waits for other sessions that may be migrating.
pub const CONCURRENT_WAIT: Duration = Duration::from_mins(1);

/// Pause between attempts while another session may be migrating.
const RETRY_PAUSE: Duration = Duration::from_millis(100);

/// How often the server checks that the migrating client is still connected
/// (milliseconds, `client_connection_check_interval`); bounds how long an
/// abandoned migration keeps its locks.
const CONNECTION_CHECK_MS: &str = "1000";

/// A client session of this database, other than ours, that may have read the
/// journal watermark before our lock and apply the same migrations later.
/// Redacted or disabled activity is unsafe too: absence of visible activity
/// cannot prove that a foreign session is outside a migration transaction.
/// `$1`/`$2`: [`LOCK_KEY`] as `pg_locks` shows a bigint advisory key.
const UNSAFE_SESSION: &str = r"
SELECT a.pid FROM pg_stat_activity a
WHERE a.datid = (SELECT oid FROM pg_database WHERE datname = current_database())
  AND (a.backend_type = 'client backend' OR a.backend_type IS NULL)
  AND a.pid <> pg_backend_pid()
  AND (a.xact_start IS NOT NULL OR a.query ILIKE '%\_\_drizzle\_migrations%'
       OR a.state IS NULL OR a.state = 'disabled')
  AND NOT EXISTS (SELECT 1 FROM pg_locks l WHERE l.pid = a.pid
        AND l.locktype = 'advisory' AND l.classid::bigint = $1 AND l.objid::bigint = $2
        AND l.objsubid = 1)
  AND NOT (a.backend_xid IS NULL AND EXISTS (SELECT 1 FROM pg_locks l WHERE l.pid = a.pid
        AND NOT l.granted AND l.mode = 'AccessShareLock'
        AND l.relation = 'drizzle.__drizzle_migrations'::regclass))
LIMIT 1";

/// One journal entry with its SQL file.
#[derive(Clone, PartialEq, Eq)]
pub struct Migration {
    /// Journal `tag`, also the file name without `.sql`.
    pub tag: String,
    /// Journal `when` (milliseconds); stored as `created_at`.
    pub when: i64,
    /// File contents.
    pub sql: String,
    /// sha256 of the file contents, lowercase hex; stored as `hash`.
    pub hash: String,
}

impl fmt::Debug for Migration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Migration")
            .field("tag", &self.tag)
            .field("when", &self.when)
            .field("hash", &self.hash)
            .finish_non_exhaustive()
    }
}

impl Migration {
    /// Build a migration from its journal entry and file contents.
    #[must_use]
    pub fn new(tag: impl Into<String>, when: i64, sql: impl Into<String>) -> Self {
        let sql = sql.into();
        let hash = format!("{:x}", Sha256::digest(sql.as_bytes()));
        Self {
            tag: tag.into(),
            when,
            sql,
            hash,
        }
    }

    /// The statements Drizzle executes, in order: the file split on
    /// [`STATEMENT_BREAKPOINT`], parts unchanged (whitespace included).
    pub fn statements(&self) -> impl Iterator<Item = &str> {
        self.sql.split(STATEMENT_BREAKPOINT)
    }
}

/// Outcome of [`migrate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateReport {
    /// Tags applied by this run, in order. Empty when the database was current.
    pub applied: Vec<String>,
    /// `created_at` of the last migration applied before this run.
    pub previous: Option<i64>,
}

/// Migrations could not be read or applied.
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error("cannot read migration journal {}: {source}", path.display())]
    JournalRead { path: PathBuf, source: io::Error },
    #[error("invalid migration journal {}: {source}", path.display())]
    JournalParse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("invalid migration tag `{tag}` in the journal")]
    InvalidTag { tag: String },
    /// A journal entry has no readable SQL file (Drizzle: "No file … found").
    #[error("cannot read migration file {} for journal entry `{tag}`: {source}", path.display())]
    MissingFile {
        tag: String,
        path: PathBuf,
        source: io::Error,
    },
    /// Setting up the migrations table, locking or committing failed.
    #[error("migration bookkeeping failed: {0}")]
    Database(#[from] sqlx::Error),
    /// Another session may be a Node migrator for the whole wait, including
    /// when its activity is redacted or tracking is disabled. Nothing applied.
    #[error(
        "another session (pid {pid}) may be migrating this database (open transaction, \
         journal access or unobservable activity); nothing was applied, retry when it has finished"
    )]
    ConcurrentMigration { pid: i32 },
    /// A migration statement failed; every migration of this run was rolled back.
    #[error(
        "migration `{tag}` failed at statement {statement} (all migrations of this run rolled back): {source}"
    )]
    Statement {
        tag: String,
        /// 1-based index of the breakpoint-separated statement.
        statement: usize,
        source: sqlx::Error,
    },
}

#[derive(Deserialize)]
struct Journal {
    entries: Vec<JournalEntry>,
}

#[derive(Deserialize)]
struct JournalEntry {
    tag: String,
    when: i64,
}

/// Read `<dir>/meta/_journal.json` and the SQL file of every entry, in
/// journal order. Every file must exist, applied or not, as in Drizzle.
///
/// # Errors
/// [`MigrateError`] for an unreadable or malformed journal, a tag that is not
/// a plain file name, or a missing/unreadable file.
pub fn read_migrations(dir: &Path) -> Result<Vec<Migration>, MigrateError> {
    let path = dir.join("meta").join("_journal.json");
    let text = std::fs::read_to_string(&path).map_err(|source| MigrateError::JournalRead {
        path: path.clone(),
        source,
    })?;
    let journal: Journal = serde_json::from_str(&text)
        .map_err(|source| MigrateError::JournalParse { path, source })?;
    journal
        .entries
        .into_iter()
        .map(|entry| {
            if entry.tag.is_empty() || entry.tag.contains(['/', '\\']) || entry.tag == ".." {
                return Err(MigrateError::InvalidTag { tag: entry.tag });
            }
            let path = dir.join(format!("{}.sql", entry.tag));
            match std::fs::read_to_string(&path) {
                Ok(sql) => Ok(Migration::new(entry.tag, entry.when, sql)),
                Err(source) => Err(MigrateError::MissingFile {
                    tag: entry.tag,
                    path,
                    source,
                }),
            }
        })
        .collect()
}

/// Migrations to apply after `last`, Drizzle's rule: all when nothing was
/// applied, else those with `when > last`, in journal order. A `NULL`
/// `created_at` counts as 0 (`Number(null)` in Drizzle).
pub fn pending(migrations: &[Migration], last: Option<i64>) -> impl Iterator<Item = &Migration> {
    migrations
        .iter()
        .filter(move |m| last.is_none_or(|last| last < m.when))
}

/// Apply all pending `migrations` on `conn`, waiting up to
/// [`CONCURRENT_WAIT`] for other sessions that may be migrating. See the
/// module documentation.
///
/// # Errors
/// [`MigrateError::Statement`] when a migration fails, after rolling back
/// every migration of this run; [`MigrateError::ConcurrentMigration`] when
/// the wait ran out; [`MigrateError::Database`] for bookkeeping failures.
pub async fn migrate(
    conn: &mut PgConnection,
    migrations: &[Migration],
) -> Result<MigrateReport, MigrateError> {
    migrate_waiting(conn, migrations, CONCURRENT_WAIT).await
}

/// Make the server abort this transaction soon after our client vanishes.
///
/// Postgres only notices a closed client socket when it next talks to the
/// client, so a dropped connection (aborted task, killed process) would keep
/// a running statement, and every lock of the transaction, alive until that
/// statement ends. `client_connection_check_interval` (Postgres 14+) makes
/// the backend poll the socket while a statement runs or waits for a lock.
/// `SET LOCAL` scopes it to this transaction, so the caller's session is
/// unchanged. Servers without it (older versions, unsupported platforms)
/// reject the setting; that is only a warning, in a savepoint so the
/// transaction stays usable.
async fn bound_lock_retention(tx: &mut PgConnection) -> Result<(), sqlx::Error> {
    let mut savepoint = tx.begin().await?;
    match sqlx::query("SELECT set_config('client_connection_check_interval', $1, true)")
        .bind(CONNECTION_CHECK_MS)
        .execute(&mut *savepoint)
        .await
    {
        Ok(_) => savepoint.commit().await,
        Err(err) => {
            tracing::warn!(
                %err,
                "client_connection_check_interval unsupported; an abandoned migration keeps \
                 its locks until its running statement ends"
            );
            savepoint.rollback().await
        }
    }
}

/// Take the advisory lock, create the bookkeeping table if needed, lock it
/// `ACCESS EXCLUSIVE` and return the watermark (`NULL` `created_at` as 0).
async fn lock_journal(tx: &mut PgConnection) -> Result<Option<i64>, sqlx::Error> {
    bound_lock_retention(tx).await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK_KEY)
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(r#"CREATE SCHEMA IF NOT EXISTS "drizzle""#)
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(
        r#"CREATE TABLE IF NOT EXISTS "drizzle"."__drizzle_migrations" (
            id SERIAL PRIMARY KEY,
            hash text NOT NULL,
            created_at bigint
        )"#,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::raw_sql(r#"LOCK TABLE "drizzle"."__drizzle_migrations" IN ACCESS EXCLUSIVE MODE"#)
        .execute(&mut *tx)
        .await?;
    Ok(sqlx::query_scalar::<_, Option<i64>>(
        r#"SELECT created_at FROM "drizzle"."__drizzle_migrations" ORDER BY created_at DESC LIMIT 1"#,
    )
    .fetch_optional(&mut *tx)
    .await?
    .map(|created_at| created_at.unwrap_or(0)))
}

/// [`migrate`] with an explicit wait for concurrent migrators.
///
/// # Errors
/// As [`migrate`].
pub async fn migrate_waiting(
    conn: &mut PgConnection,
    migrations: &[Migration],
    max_wait: Duration,
) -> Result<MigrateReport, MigrateError> {
    for (extension, sql, missing) in [
        (
            "vector",
            "CREATE EXTENSION IF NOT EXISTS vector",
            "pgvector extension not available — embeddings/vector search will be disabled",
        ),
        (
            "uuid-ossp",
            r#"CREATE EXTENSION IF NOT EXISTS "uuid-ossp""#,
            "uuid-ossp extension not available — ensure it is installed by a superuser",
        ),
    ] {
        match sqlx::raw_sql(sql).execute(&mut *conn).await {
            Ok(_) => tracing::info!(extension, "extension enabled"),
            Err(err) => tracing::warn!(%err, "{missing}"),
        }
    }

    let deadline = Instant::now() + max_wait;
    let (mut tx, previous) = loop {
        let mut tx = conn.begin().await?;
        let previous = lock_journal(&mut tx).await?;
        if pending(migrations, previous).next().is_none() {
            break (tx, previous);
        }
        let unsafe_pid: Option<i32> = sqlx::query_scalar(UNSAFE_SESSION)
            .bind(LOCK_KEY >> 32)
            .bind(LOCK_KEY & 0xffff_ffff)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(pid) = unsafe_pid else {
            break (tx, previous);
        };
        tx.rollback().await?;
        if Instant::now() >= deadline {
            return Err(MigrateError::ConcurrentMigration { pid });
        }
        tracing::info!(pid, "another session may be migrating; waiting");
        tokio::time::sleep(RETRY_PAUSE).await;
    };

    let mut applied = Vec::new();
    for migration in pending(migrations, previous) {
        tracing::info!(tag = %migration.tag, "applying migration");
        for (index, statement) in migration.statements().enumerate() {
            // Simple-query protocol, no parameters: the text runs verbatim.
            // The files are the repository's own migrations, not user input.
            let sql = sqlx::AssertSqlSafe(statement);
            if let Err(source) = sqlx::raw_sql(sql).execute(&mut *tx).await {
                // The statement error is the one to report; if the explicit
                // rollback fails too, the server aborts the transaction when
                // the connection closes.
                if let Err(err) = tx.rollback().await {
                    tracing::warn!(%err, "rollback after a failed migration failed");
                }
                return Err(MigrateError::Statement {
                    tag: migration.tag.clone(),
                    statement: index + 1,
                    source,
                });
            }
        }
        sqlx::query(
            r#"INSERT INTO "drizzle"."__drizzle_migrations" ("hash", "created_at") VALUES ($1, $2)"#,
        )
        .bind(&migration.hash)
        .bind(migration.when)
        .execute(&mut *tx)
        .await?;
        applied.push(migration.tag.clone());
    }
    tx.commit().await?;
    Ok(MigrateReport { applied, previous })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn m(tag: &str, when: i64) -> Migration {
        Migration::new(tag, when, "")
    }

    fn tags<'a>(it: impl Iterator<Item = &'a Migration>) -> Vec<&'a str> {
        it.map(|m| m.tag.as_str()).collect()
    }

    #[test]
    fn statements_split_on_breakpoints_verbatim() {
        let mig = Migration::new(
            "t",
            1,
            "CREATE TABLE a (id int);\n--> statement-breakpoint\nCREATE INDEX i ON a (id);--> statement-breakpoint\n",
        );
        assert_eq!(
            mig.statements().collect::<Vec<_>>(),
            [
                "CREATE TABLE a (id int);\n",
                "\nCREATE INDEX i ON a (id);",
                "\n"
            ]
        );
        assert_eq!(Migration::new("t", 1, "SELECT 1;").statements().count(), 1);
    }

    #[test]
    fn hash_is_sha256_hex_of_the_file_like_node_crypto() {
        // Reference values from Node: createHash('sha256').update(s).digest('hex')
        for (sql, node) in [
            (
                "SELECT 1;",
                "17db4fd369edb9244b9f91d9aeed145c3d04ad8ba6e95d06247f07a63527d11a",
            ),
            (
                "é",
                "4a99557e4033c3539de2eb65472017cad5f9557f7a0625a09f1c3f6e2ba69c4c",
            ),
        ] {
            assert_eq!(Migration::new("t", 1, sql).hash, node, "{sql}");
        }
    }

    #[test]
    fn pending_follows_drizzle_comparison() {
        let all = [m("a", 10), m("b", 20), m("c", 30)];
        assert_eq!(tags(pending(&all, None)), ["a", "b", "c"]);
        assert_eq!(tags(pending(&all, Some(0))), ["a", "b", "c"]);
        assert_eq!(tags(pending(&all, Some(10))), ["b", "c"]);
        assert_eq!(tags(pending(&all, Some(25))), ["c"]);
        assert_eq!(tags(pending(&all, Some(30))), Vec::<&str>::new());
        // Journal order is kept; an entry older than the last applied one is
        // skipped even when it was never applied, exactly as Drizzle does.
        let unordered = [m("x", 30), m("y", 5), m("z", 40)];
        assert_eq!(tags(pending(&unordered, Some(10))), ["x", "z"]);
    }

    fn write_dir(journal: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("meta")).unwrap();
        fs::write(dir.path().join("meta/_journal.json"), journal).unwrap();
        for (name, sql) in files {
            fs::write(dir.path().join(name), sql).unwrap();
        }
        dir
    }

    #[test]
    fn reads_entries_in_journal_order() {
        let dir = write_dir(
            r#"{"version":"7","dialect":"postgresql","entries":[
                {"idx":0,"version":"7","when":20,"tag":"0001_b","breakpoints":true},
                {"idx":1,"version":"7","when":10,"tag":"0000_a","breakpoints":true}]}"#,
            &[("0000_a.sql", "A"), ("0001_b.sql", "B")],
        );
        let migs = read_migrations(dir.path()).unwrap();
        assert_eq!(
            migs.iter()
                .map(|m| (m.tag.as_str(), m.when, m.sql.as_str()))
                .collect::<Vec<_>>(),
            [("0001_b", 20, "B"), ("0000_a", 10, "A")]
        );
    }

    #[test]
    fn appended_sql_preserves_the_node_journal_watermark_and_file_bytes() {
        let legacy = "SELECT 1;\r\n";
        let next = "SELECT 2;\n";
        let dir = write_dir(
            r#"{"version":"7","dialect":"postgresql","entries":[
                {"idx":213,"version":"7","when":100,"tag":"0213_legacy","breakpoints":true},
                {"idx":214,"version":"7","when":101,"tag":"0214_rust","breakpoints":true}]}"#,
            &[("0213_legacy.sql", legacy), ("0214_rust.sql", next)],
        );
        let migrations = read_migrations(dir.path()).unwrap();

        assert_eq!(migrations[0].sql.as_bytes(), legacy.as_bytes());
        assert_eq!(migrations[1].sql.as_bytes(), next.as_bytes());
        assert_eq!(
            tags(pending(&migrations, Some(99))),
            ["0213_legacy", "0214_rust"]
        );
        assert_eq!(tags(pending(&migrations, Some(100))), ["0214_rust"]);
        assert!(pending(&migrations, Some(101)).next().is_none());
    }

    #[test]
    fn journal_and_file_mismatches_are_errors() {
        let journal = r#"{"entries":[{"when":1,"tag":"0000_a"},{"when":2,"tag":"0001_missing"}]}"#;
        let dir = write_dir(journal, &[("0000_a.sql", "A")]);
        let err = read_migrations(dir.path()).unwrap_err();
        assert!(
            matches!(&err, MigrateError::MissingFile { tag, .. } if tag == "0001_missing"),
            "{err:?}"
        );
        assert!(err.to_string().contains("0001_missing.sql"), "{err}");

        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            read_migrations(empty.path()).unwrap_err(),
            MigrateError::JournalRead { .. }
        ));

        let bad = write_dir(r#"{"entries":[{"tag":"0000_a"}]}"#, &[("0000_a.sql", "A")]);
        assert!(matches!(
            read_migrations(bad.path()).unwrap_err(),
            MigrateError::JournalParse { .. }
        ));

        for tag in ["../escape", "a/b", "", ".."] {
            let journal = format!(r#"{{"entries":[{{"when":1,"tag":"{tag}"}}]}}"#);
            let dir = write_dir(&journal, &[]);
            assert!(
                matches!(
                    read_migrations(dir.path()).unwrap_err(),
                    MigrateError::InvalidTag { .. }
                ),
                "{tag}"
            );
        }
    }

    #[test]
    fn debug_omits_sql_body() {
        let dbg = format!("{:?}", Migration::new("t", 1, "SECRET-LOOKING SQL"));
        assert!(
            dbg.contains("tag: \"t\"") && !dbg.contains("SECRET-LOOKING"),
            "{dbg}"
        );
    }

    #[test]
    fn repository_journal_matches_its_files() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        assert!(dir.ends_with(MIGRATIONS_DIR), "{}", dir.display());
        let migs = read_migrations(&dir).unwrap();
        assert!(migs.len() >= 214, "{}", migs.len());
        assert!(migs.windows(2).all(|w| w[0].when < w[1].when));

        // Every SQL file is a journal entry: a file without one never runs.
        let mut files: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter_map(|n| n.strip_suffix(".sql").map(str::to_owned))
            .collect();
        files.sort();
        let mut tags: Vec<String> = migs.iter().map(|m| m.tag.clone()).collect();
        tags.sort();
        assert_eq!(files, tags);

        // Drizzle journal shape, and the numbering rule of migrations/README.md
        // from 0214 on (earlier tags keep their Drizzle history).
        let journal: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join("meta/_journal.json")).unwrap())
                .unwrap();
        assert_eq!(journal["dialect"], "postgresql");
        let number = |tag: &str| tag.get(..4).and_then(|n| n.parse::<u32>().ok());
        for (i, entry) in journal["entries"].as_array().unwrap().iter().enumerate() {
            assert_eq!(entry["idx"], i, "{entry}");
            assert_eq!(entry["version"], "7", "{entry}");
            assert_eq!(entry["breakpoints"], true, "{entry}");
            let tag = entry["tag"].as_str().unwrap();
            assert_eq!(tag.as_bytes().get(4), Some(&b'_'), "{tag}");
            if i >= 214 {
                assert_eq!(
                    number(tag),
                    number(&migs[i - 1].tag).map(|n| n + 1),
                    "{tag}"
                );
            }
        }
    }
}
