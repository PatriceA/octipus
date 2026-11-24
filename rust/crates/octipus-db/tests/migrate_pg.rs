//! Migration runner against throwaway Postgres containers and the real Node
//! migrator. Needs Docker and the repository's `node_modules` (`npm ci`).
//!
//! Each test starts its own `pgvector/pgvector:pg16` container (the image
//! `contract/scripts/db.ts` dumps from), labelled `octipus-rust-test=1`, and
//! removes it with its volume when the test ends, failed or not.
// Helpers outside #[test] functions: a panic is how they fail the test
// (clippy.toml's allow-*-in-tests only covers #[test] bodies).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use octipus_db::{MigrateError, Migration, migrate, read_migrations};
use sqlx::{Connection, PgConnection};

const IMAGE: &str = "pgvector/pgvector:pg16";
const DB: &str = "octipus";
const PASSWORD: &str = "test-only";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn migrations_dir() -> PathBuf {
    repo_root().join("src/db/migrations")
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(args)
        .output()
        .expect("docker must be installed for the octipus-db integration tests");
    assert!(
        out.status.success(),
        "docker {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

struct Pg {
    name: String,
    url: String,
}

impl Pg {
    fn start() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "octipus-rust-db-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        docker(&[
            "run",
            "-d",
            "--name",
            &name,
            "--label",
            "octipus-rust-test=1",
            "-e",
            &format!("POSTGRES_PASSWORD={PASSWORD}"),
            "-e",
            &format!("POSTGRES_DB={DB}"),
            "-p",
            "127.0.0.1::5432",
            IMAGE,
        ]);
        // From here on, Drop removes the container even if startup fails.
        let mut pg = Self {
            name,
            url: String::new(),
        };
        let port = docker(&["port", &pg.name, "5432/tcp"]);
        let port = port.lines().next().unwrap().rsplit(':').next().unwrap();
        pg.url = format!("postgres://postgres:{PASSWORD}@127.0.0.1:{port}/{DB}");
        // -h: the init script's temporary server listens on the socket only.
        let deadline = Instant::now() + Duration::from_mins(1);
        while !Command::new("docker")
            .args([
                "exec",
                &pg.name,
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-U",
                "postgres",
                "-d",
                DB,
            ])
            .output()
            .is_ok_and(|o| o.status.success())
        {
            assert!(Instant::now() < deadline, "Postgres not ready in 60 s");
            std::thread::sleep(Duration::from_millis(250));
        }
        pg
    }

    async fn conn(&self) -> PgConnection {
        PgConnection::connect(&self.url).await.unwrap()
    }

    /// `pg_dump` exactly as `contract/scripts/db.ts` runs and filters it.
    fn dump(&self) -> String {
        let dump = docker(&[
            "exec",
            &self.name,
            "pg_dump",
            "-U",
            "postgres",
            "-d",
            DB,
            "--schema-only",
            "--no-owner",
            "--no-privileges",
        ]);
        let stable = dump
            .trim()
            .lines() // pg_dump output has no CR
            .filter(|l| !(l.starts_with("\\restrict ") || l.starts_with("\\unrestrict ")))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{}\n", stable.trim_end())
    }

    /// The repository's Node migrator (`npm run db:migrate`), run from `cwd`,
    /// which must contain `src/db/migrations`.
    fn node_migrate(&self, cwd: &Path) {
        let root = repo_root();
        let out = Command::new(root.join("node_modules/.bin/tsx"))
            .arg("--import")
            .arg(root.join("scripts/md-loader.mjs"))
            .arg(root.join("scripts/migrate.ts"))
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", std::env::var_os("HOME").unwrap_or_default())
            .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
            // Test-only secrets the Node config insists on (as contract/scripts/lib.ts).
            .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
            .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
            .env(
                "SESSION_SECRET",
                "test-only-session-secret-0123456789abcdef",
            )
            .env("NODE_ENV", "test")
            .env("TZ", "UTC")
            .env("STORAGE_MODE", "external")
            .env("DATABASE_URL", &self.url)
            .env("LOG_LEVEL", "warn")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "Node migrate failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for Pg {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", &self.name])
            .output();
    }
}

async fn journal_rows(conn: &mut PgConnection) -> Vec<(i32, String, Option<i64>)> {
    sqlx::query_as(
        r#"SELECT id, hash, created_at FROM "drizzle"."__drizzle_migrations" ORDER BY id"#,
    )
    .fetch_all(conn)
    .await
    .unwrap()
}

fn expected_rows(migrations: &[Migration]) -> Vec<(String, Option<i64>)> {
    migrations
        .iter()
        .map(|m| (m.hash.clone(), Some(m.when)))
        .collect()
}

fn without_ids(rows: Vec<(i32, String, Option<i64>)>) -> Vec<(String, Option<i64>)> {
    rows.into_iter().map(|(_, h, c)| (h, c)).collect()
}

fn contract_dump() -> String {
    fs::read_to_string(repo_root().join("contract/db-schema.sql")).unwrap()
}

fn assert_contract_dump(pg: &Pg) {
    // assert! rather than assert_eq!: the dumps are ~10k lines each.
    let dump = pg.dump();
    let contract = contract_dump();
    if dump != contract {
        let line = dump
            .lines()
            .zip(contract.lines())
            .position(|(a, b)| a != b)
            .map_or_else(|| "length".to_owned(), |i| (i + 1).to_string());
        panic!("pg_dump differs from contract/db-schema.sql (first difference at line {line})");
    }
}

#[tokio::test]
async fn fresh_database_migrated_by_rust_equals_the_contract_dump() {
    let pg = Pg::start();
    let migrations = read_migrations(&migrations_dir()).unwrap();
    let mut conn = pg.conn().await;

    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert_eq!(report.previous, None);
    assert_eq!(report.applied.len(), migrations.len());
    assert_eq!(
        without_ids(journal_rows(&mut conn).await),
        expected_rows(&migrations)
    );
    assert_contract_dump(&pg);

    let again = migrate(&mut conn, &migrations).await.unwrap();
    assert!(again.applied.is_empty());
    assert_eq!(again.previous, migrations.last().map(|m| m.when));
}

#[tokio::test]
async fn database_migrated_by_node_is_not_migrated_again() {
    let pg = Pg::start();
    pg.node_migrate(&repo_root());
    let migrations = read_migrations(&migrations_dir()).unwrap();
    let mut conn = pg.conn().await;
    let before = journal_rows(&mut conn).await;
    // Node's rows carry the same hashes Rust computes: the journal is shared.
    assert_eq!(without_ids(before.clone()), expected_rows(&migrations));
    let dump_before = pg.dump();

    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert!(report.applied.is_empty(), "{:?}", report.applied);
    assert_eq!(journal_rows(&mut conn).await, before);
    assert_eq!(pg.dump(), dump_before);
    assert_contract_dump(&pg);
}

#[tokio::test]
async fn rust_completes_a_database_partially_migrated_by_node() {
    const NODE_APPLIES: usize = 120;
    let pg = Pg::start();
    let migrations = read_migrations(&migrations_dir()).unwrap();

    // A copy of src/db/migrations whose journal stops after NODE_APPLIES entries.
    let work = tempfile::tempdir().unwrap();
    let partial = work.path().join("src/db/migrations");
    fs::create_dir_all(partial.join("meta")).unwrap();
    let mut journal: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(migrations_dir().join("meta/_journal.json")).unwrap(),
    )
    .unwrap();
    journal["entries"]
        .as_array_mut()
        .unwrap()
        .truncate(NODE_APPLIES);
    fs::write(partial.join("meta/_journal.json"), journal.to_string()).unwrap();
    for m in &migrations[..NODE_APPLIES] {
        fs::write(partial.join(format!("{}.sql", m.tag)), &m.sql).unwrap();
    }
    pg.node_migrate(work.path());

    let mut conn = pg.conn().await;
    assert_eq!(journal_rows(&mut conn).await.len(), NODE_APPLIES);
    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert_eq!(report.previous, Some(migrations[NODE_APPLIES - 1].when));
    let rest: Vec<_> = migrations[NODE_APPLIES..]
        .iter()
        .map(|m| m.tag.clone())
        .collect();
    assert_eq!(report.applied, rest);
    assert_eq!(
        without_ids(journal_rows(&mut conn).await),
        expected_rows(&migrations)
    );
    assert_contract_dump(&pg);
}

#[tokio::test]
async fn a_failing_migration_rolls_back_every_migration_of_the_run() {
    let pg = Pg::start();
    let first = Migration::new("0000_one", 10, "CREATE TABLE one (id int);");
    let second = Migration::new(
        "0001_two",
        20,
        "CREATE TABLE two (id int);\n--> statement-breakpoint\nINSERT INTO two VALUES (1);",
    );
    let broken = Migration::new(
        "0002_broken",
        30,
        "CREATE TABLE three (id int);\n--> statement-breakpoint\nSELECT * FROM no_such_table;",
    );
    let mut conn = pg.conn().await;

    let exists = async |conn: &mut PgConnection, name: &str| -> bool {
        sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
            .bind(name)
            .fetch_one(conn)
            .await
            .unwrap()
    };

    // First run on a fresh database: nothing survives, not even the bookkeeping.
    let err = migrate(&mut conn, &[first.clone(), second.clone(), broken.clone()])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MigrateError::Statement { tag, statement: 2, .. } if tag == "0002_broken"),
        "{err:?}"
    );
    for table in ["one", "two", "three", "drizzle.__drizzle_migrations"] {
        assert!(
            !exists(&mut conn, table).await,
            "{table} survived the rollback"
        );
    }

    // With `one` applied earlier, a failing run keeps exactly that state.
    migrate(&mut conn, std::slice::from_ref(&first))
        .await
        .unwrap();
    migrate(&mut conn, &[first.clone(), second.clone(), broken])
        .await
        .unwrap_err();
    assert!(exists(&mut conn, "one").await);
    assert!(!exists(&mut conn, "two").await);
    assert!(!exists(&mut conn, "three").await);
    assert_eq!(
        without_ids(journal_rows(&mut conn).await),
        expected_rows(std::slice::from_ref(&first))
    );

    // The connection is usable afterwards and the fixed journal completes.
    let report = migrate(&mut conn, &[first, second]).await.unwrap();
    assert_eq!(report.applied, ["0001_two"]);
}

#[tokio::test]
async fn concurrent_rust_runners_apply_each_migration_once() {
    let pg = Pg::start();
    let migrations = read_migrations(&migrations_dir()).unwrap();
    let (mut a, mut b) = (pg.conn().await, pg.conn().await);
    let (ra, rb) = tokio::join!(migrate(&mut a, &migrations), migrate(&mut b, &migrations));
    let mut applied = [ra.unwrap().applied.len(), rb.unwrap().applied.len()];
    applied.sort_unstable();
    assert_eq!(applied, [0, migrations.len()]);
    assert_eq!(
        without_ids(journal_rows(&mut a).await),
        expected_rows(&migrations)
    );
    assert_contract_dump(&pg);
}

#[tokio::test]
async fn journal_watermark_uses_timestamp_not_id_or_hash() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    migrate(&mut conn, &[]).await.unwrap();
    // Deliberately insert the lower timestamp last. Drizzle selects by
    // created_at, not SERIAL id, and does not compare historical hashes.
    sqlx::raw_sql(
        "INSERT INTO drizzle.__drizzle_migrations (hash, created_at) VALUES
         ('historical-hash', 20), ('newer-id', 10)",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    let before = journal_rows(&mut conn).await;
    let migrations = [
        Migration::new("older", 10, "SELECT * FROM must_not_execute"),
        Migration::new("equal", 20, "SELECT * FROM must_not_execute"),
        Migration::new("pending", 21, "CREATE TABLE pending (id int)"),
    ];
    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert_eq!(report.previous, Some(20));
    assert_eq!(report.applied, ["pending"]);
    let after = journal_rows(&mut conn).await;
    assert_eq!(&after[..before.len()], before);
    assert_eq!(after.last().unwrap().1, migrations[2].hash);

    // PostgreSQL DESC puts NULL first; Node Number(null) becomes zero.
    sqlx::raw_sql("INSERT INTO drizzle.__drizzle_migrations (hash) VALUES ('null-time')")
        .execute(&mut conn)
        .await
        .unwrap();
    let report = migrate(&mut conn, &[Migration::new("positive", 1, "SELECT 1")])
        .await
        .unwrap();
    assert_eq!(report.previous, Some(0));
    assert_eq!(report.applied, ["positive"]);
}

#[tokio::test]
async fn empty_statements_and_duplicate_timestamps_follow_drizzle() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    let migrations = [
        Migration::new("empty", 0, ""),
        Migration::new(
            "breakpoints",
            0,
            "--> statement-breakpoint\nSELECT 1;\n--> statement-breakpoint",
        ),
        Migration::new("negative", -1, "SELECT 2;"),
    ];
    // Selection compares every entry with the initial watermark, not the
    // timestamp of the preceding migration within the same run.
    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert_eq!(report.applied, ["empty", "breakpoints", "negative"]);
    assert_eq!(
        without_ids(journal_rows(&mut conn).await),
        expected_rows(&migrations)
    );
    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert_eq!(report.previous, Some(0));
    assert!(report.applied.is_empty());
}

#[tokio::test]
async fn extension_permission_failure_does_not_abort_plain_migrations() {
    let pg = Pg::start();
    let mut admin = pg.conn().await;
    sqlx::raw_sql(
        "CREATE ROLE migration_test_role; GRANT CREATE ON DATABASE octipus TO migration_test_role;
         GRANT CREATE ON SCHEMA public TO migration_test_role; SET ROLE migration_test_role",
    )
    .execute(&mut admin)
    .await
    .unwrap();
    // No extensions preinstalled: vector requires superuser; uuid-ossp
    // remains trusted on this image. A warning must leave the connection usable.
    let denied = sqlx::raw_sql("CREATE EXTENSION vector")
        .execute(&mut admin)
        .await
        .unwrap_err();
    assert_eq!(
        denied.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    let report = migrate(
        &mut admin,
        &[Migration::new("plain", 1, "CREATE TABLE plain (id int)")],
    )
    .await
    .unwrap();
    assert_eq!(report.applied, ["plain"]);
    assert_eq!(journal_rows(&mut admin).await.len(), 1);
}

#[tokio::test]
async fn pool_enforces_capacity_recovers_after_timeout_and_closes() {
    let pg = Pg::start();
    let config = octipus_core::config::DatabaseConfig {
        url: None,
        data_dir: String::new(),
        pool_size: 1,
        idle_timeout: Duration::ZERO,
        connection_timeout: Duration::from_secs(5),
    };
    let pool = octipus_db::connect(&octipus_core::Secret::new(&pg.url), &config)
        .await
        .unwrap();
    let held = pool.acquire().await.unwrap();
    assert!(matches!(
        pool.acquire().await,
        Err(sqlx::Error::PoolTimedOut)
    ));
    assert_eq!(pool.size(), 1);
    drop(held);
    let value: i32 = sqlx::query_scalar("SELECT 42")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(value, 42);
    pool.close().await;
    assert!(matches!(pool.acquire().await, Err(sqlx::Error::PoolClosed)));
}

#[tokio::test]
async fn no_op_migration_benchmark() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    let migrations = [Migration::new("one", 1, "CREATE TABLE one (id int)")];
    migrate(&mut conn, &migrations).await.unwrap();
    let before = journal_rows(&mut conn).await;
    let start = Instant::now();
    for _ in 0..20 {
        let report = migrate(&mut conn, &migrations).await.unwrap();
        assert!(report.applied.is_empty());
        assert_eq!(report.previous, Some(1));
    }
    eprintln!("20 no-op migration runs: {:?}", start.elapsed());
    assert_eq!(journal_rows(&mut conn).await, before);
}
