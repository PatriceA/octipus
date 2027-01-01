//! A migrated database of a test's own on the one Postgres of the test run
//! (`scripts/test-postgres.sh`, started by nextest). Cloning a template takes
//! some ten milliseconds; a container with all migrations takes seconds.
//!
//! The server is everyone's: a test that stops it, changes its settings or
//! roles, needs a database by name, or reads `pg_stat_activity` or `pg_locks`
//! without `current_database()` takes a container of its own.
#![allow(clippy::unwrap_used, clippy::expect_used, dead_code)]

use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use sqlx::{AssertSqlSafe, Connection, PgConnection};

const TEMPLATE: &str = "octipus_template";

pub struct SharedDb {
    pub url: String,
    server: String,
    name: String,
}

impl SharedDb {
    /// `None` outside nextest, or where its setup script found no Docker.
    pub fn create() -> Option<Self> {
        let server = std::env::var("OCTIPUS_TEST_PG")
            .ok()
            .filter(|s| !s.is_empty())?;
        let name = blocking(create(server.clone()));
        Some(Self {
            url: format!("{server}/{name}"),
            server,
            name,
        })
    }
}

impl Drop for SharedDb {
    fn drop(&mut self) {
        let (server, name) = (self.server.clone(), self.name.clone());
        // The server finishes the drop by itself, so this does not wait for it:
        // it waits for every session that is just logging in, and that may be
        // one of this test, whose only thread is here. A failure leaves the
        // database to the end of the run.
        blocking(async move {
            if let Ok(mut admin) = PgConnection::connect(&format!("{server}/postgres")).await {
                let drop = exec(&mut admin, format!("DROP DATABASE {name} WITH (FORCE)"));
                let _ = tokio::time::timeout(Duration::from_millis(100), drop).await;
            }
        });
    }
}

/// On a thread with a runtime of its own: callers are sync, async and `Drop`.
fn blocking<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    std::thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    })
    .join()
    .expect("the shared test Postgres")
}

async fn exec(db: &mut PgConnection, sql: String) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(db).await?;
    Ok(())
}

async fn has_template(admin: &mut PgConnection) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(TEMPLATE)
        .fetch_one(admin)
        .await
        .unwrap()
}

async fn create(server: String) -> String {
    let deadline = Instant::now() + Duration::from_mins(3);
    let mut admin = loop {
        match PgConnection::connect(&format!("{server}/postgres")).await {
            Ok(admin) => break admin,
            Err(error) => assert!(Instant::now() < deadline, "not ready in 180 s: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    if !has_template(&mut admin).await {
        // One test makes it, the others wait here. The lock ends with `admin`.
        exec(&mut admin, "SELECT pg_advisory_lock(1)".into())
            .await
            .unwrap();
        if !has_template(&mut admin).await {
            make_template(&server, &mut admin).await;
        }
        exec(&mut admin, "SELECT pg_advisory_unlock(1)".into())
            .await
            .unwrap();
    }
    let name: String =
        sqlx::query_scalar("SELECT 'test_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&mut admin)
            .await
            .unwrap();
    exec(
        &mut admin,
        format!("CREATE DATABASE {name} TEMPLATE {TEMPLATE}"),
    )
    .await
    .unwrap();
    name
}

/// Under another name until it is complete: a test killed half-way leaves one
/// that the next test replaces.
async fn make_template(server: &str, admin: &mut PgConnection) {
    exec(
        admin,
        "DROP DATABASE IF EXISTS octipus_building WITH (FORCE)".into(),
    )
    .await
    .unwrap();
    exec(admin, "CREATE DATABASE octipus_building".into())
        .await
        .unwrap();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join(octipus_db::MIGRATIONS_DIR);
    let migrations = octipus_db::read_migrations(&dir).unwrap();
    let mut db = PgConnection::connect(&format!("{server}/octipus_building"))
        .await
        .unwrap();
    octipus_db::migrate(&mut db, &migrations).await.unwrap();
    db.close().await.unwrap();
    exec(
        admin,
        format!("ALTER DATABASE octipus_building RENAME TO {TEMPLATE}"),
    )
    .await
    .unwrap();
}
