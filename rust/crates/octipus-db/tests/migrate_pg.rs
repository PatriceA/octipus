//! Migration runner against throwaway Postgres containers. Databases of the
//! old Node backend are made by [`node_migrate`], which sends Postgres what
//! Node's migrator sent (`the_node_migrator_here_sends_what_nodes_sent`).
//! Needs Docker.
//!
//! Each test starts its own `pgvector/pgvector:pg18-trixie` container (the image
//! `contract/scripts/db.ts` dumps from), labelled `octipus-rust-test=1`, and
//! removes it with its volume when the test ends, failed or not.
// Helpers outside #[test] functions: a panic is how they fail the test
// (clippy.toml's allow-*-in-tests only covers #[test] bodies).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use octipus_db::{MigrateError, Migration, migrate, migrate_waiting, read_migrations};
use sqlx::{Connection, PgConnection, Row};

use crate::common;
use crate::saved;
use common::{DB, Pg, docker, repo_root};

fn migrations_dir() -> PathBuf {
    repo_root().join(octipus_db::MIGRATIONS_DIR)
}

impl Pg {
    async fn conn(&self) -> PgConnection {
        PgConnection::connect(&self.url).await.unwrap()
    }

    /// `pg_dump` exactly as `contract/scripts/db.ts` runs and filters it.
    fn dump(&self) -> String {
        self.dump_of(DB)
    }

    fn dump_of(&self, db: &str) -> String {
        let dump = docker(&[
            "exec",
            &self.name,
            "pg_dump",
            "-U",
            "postgres",
            "-d",
            db,
            "--schema-only",
            "--no-owner",
            "--no-privileges",
        ]);
        stable_dump(&dump)
    }

    /// A real backup of the whole database (schema and data, custom format)
    /// restored into a new database `db` of the same server; the source is
    /// only read. Returns the restored database's URL.
    fn dump_and_restore(&self, db: &str) -> String {
        let file = format!("/tmp/{db}.dump");
        docker(&[
            "exec", &self.name, "pg_dump", "-U", "postgres", "-d", DB, "-Fc", "-f", &file,
        ]);
        docker(&[
            "exec",
            &self.name,
            "createdb",
            "-U",
            "postgres",
            "-T",
            "template0",
            db,
        ]);
        docker(&[
            "exec",
            &self.name,
            "pg_restore",
            "-U",
            "postgres",
            "-d",
            db,
            "--exit-on-error",
            &file,
        ]);
        self.url.replace(&format!("/{DB}"), &format!("/{db}"))
    }
}

/// The migrations the old Node backend shipped, checked against the journal
/// it left; the ones after them are Rust's own.
fn node_migrations() -> Vec<Migration> {
    let journal: Vec<(String, Option<i64>)> =
        serde_json::from_value(saved::saved("migrator", "journal")).unwrap();
    let mut migrations = read_migrations(&migrations_dir()).unwrap();
    migrations.truncate(journal.len());
    assert_eq!(
        expected_rows(&migrations),
        journal,
        "a migration Node applied was changed"
    );
    migrations
}

/// Node's migrator (`npm run db:migrate`, drizzle's `migrate` over postgres-js)
/// with `migrations` as its folder: the same statements in the same order on
/// one connection, everything pending in one transaction.
async fn node_migrate(url: String, migrations: Vec<Migration>) {
    let mut conn = PgConnection::connect(&url).await.unwrap();
    for sql in [
        "CREATE EXTENSION IF NOT EXISTS vector",
        r#"CREATE EXTENSION IF NOT EXISTS "uuid-ossp""#,
        r#"CREATE SCHEMA IF NOT EXISTS "drizzle""#,
        r#"CREATE TABLE IF NOT EXISTS "drizzle"."__drizzle_migrations" (
            id SERIAL PRIMARY KEY, hash text NOT NULL, created_at bigint )"#,
    ] {
        sqlx::raw_sql(sql).execute(&mut conn).await.unwrap();
    }
    let last = sqlx::raw_sql(
        r#"select id, hash, created_at from "drizzle"."__drizzle_migrations" order by created_at desc limit 1"#,
    )
    .fetch_optional(&mut conn)
    .await
    .unwrap()
    .map(|row| row.get::<i64, _>("created_at"));
    sqlx::raw_sql("begin").execute(&mut conn).await.unwrap();
    for m in migrations {
        if last.is_some_and(|last| last >= m.when) {
            continue;
        }
        for sql in m.sql.split("--> statement-breakpoint") {
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        sqlx::query(
            r#"insert into "drizzle"."__drizzle_migrations" ("hash", "created_at") values($1, $2)"#,
        )
        .bind(m.hash)
        .bind(m.when)
        .execute(&mut conn)
        .await
        .unwrap();
    }
    sqlx::raw_sql("commit").execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
}

/// Every statement the server logged for sessions that touched the journal,
/// one list per session: white space collapsed, parameters appended.
fn migrator_statements(pg: &Pg) -> Vec<Vec<String>> {
    let out = Command::new("docker")
        .args(["logs", &pg.name])
        .output()
        .unwrap();
    let mut sessions: Vec<(String, Vec<String>)> = Vec::new();
    // A record starts with `@<pid>|`; its other lines belong to the statement.
    for record in String::from_utf8_lossy(&out.stderr).split("\n@") {
        let Some((pid, text)) = record.split_once('|') else {
            continue;
        };
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let at = sessions.iter().position(|(p, _)| p == pid);
        if let Some(parameters) = text.strip_prefix("DETAIL: Parameters: ") {
            let last = sessions[at.unwrap()].1.last_mut().unwrap();
            *last = format!("{last} -- {parameters}");
            continue;
        }
        let Some((_, sql)) = text
            .strip_prefix("LOG: statement: ")
            .map(|sql| ("", sql))
            .or_else(|| text.strip_prefix("LOG: execute ")?.split_once(": "))
        else {
            continue;
        };
        let at = at.unwrap_or_else(|| {
            sessions.push((pid.to_owned(), Vec::new()));
            sessions.len() - 1
        });
        sessions[at].1.push(sql.to_owned());
    }
    sessions
        .into_iter()
        .map(|(_, statements)| statements)
        .filter(|s| s.iter().any(|sql| sql.contains("__drizzle_migrations")))
        .collect()
}

/// A fresh database, then one with nothing pending: the stand-in's statements
/// are the ones Node's migrator sent for the same two migrations.
#[tokio::test]
async fn the_node_migrator_here_sends_what_nodes_sent() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    for sql in [
        "ALTER SYSTEM SET log_statement = 'all'",
        "ALTER SYSTEM SET log_line_prefix = '@%p|'",
        "SELECT pg_reload_conf()",
    ] {
        sqlx::raw_sql(sql).execute(&mut conn).await.unwrap();
    }
    conn.close().await.unwrap();
    // The server reloads in the background: wait until a new session logs.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut conn = pg.conn().await;
        let logs: String = sqlx::query_scalar("SHOW log_statement")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        if logs == "all" {
            break;
        }
        assert!(Instant::now() < deadline, "the server never reloaded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let probe = [
        ("0000_table", 1, "CREATE TABLE probe (id int)"),
        (
            "0001_rows",
            2,
            "INSERT INTO probe VALUES (1);\n--> statement-breakpoint\nINSERT INTO probe VALUES (2);",
        ),
    ];
    let migrations = probe.map(|(tag, when, sql)| Migration::new(tag, when, sql));
    node_migrate(pg.url.clone(), migrations.to_vec()).await;
    node_migrate(pg.url.clone(), migrations.to_vec()).await;
    let want: Vec<Vec<String>> =
        serde_json::from_value(saved::saved("migrator", "statements")).unwrap();
    // Docker may hand over the last log lines a moment later.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut sent = migrator_statements(&pg);
    while sent != want && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        sent = migrator_statements(&pg);
    }
    assert_eq!(sent, want);
}

fn stable_dump(dump: &str) -> String {
    let stable = dump
        .trim()
        .lines() // pg_dump output has no CR
        .filter(|l| {
            !(l.starts_with("\\restrict ")
                || l.starts_with("\\unrestrict ")
                || l.starts_with("-- Dumped from database version ")
                || l.starts_with("-- Dumped by pg_dump version "))
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{}\n", stable.trim_end())
}

#[test]
fn dump_metadata_changes_do_not_hide_schema_changes() {
    let sql = "SET transaction_timeout = 0;\nCREATE TABLE sample (id integer NOT NULL);";
    for version in ["16.13", "18.7 (Debian 18.7-1.pgdg12+2)", "18.99"] {
        let dump = format!(
            "\\restrict random-{version}\n-- Dumped from database version {version}\n-- Dumped by pg_dump version {version}\n{sql}\n\\unrestrict random-{version}\n"
        );
        assert_eq!(stable_dump(&dump), format!("{sql}\n"));
        assert_ne!(
            stable_dump(&dump.replace("integer NOT NULL", "bigint NOT NULL")),
            stable_dump(&dump)
        );
    }
}

#[test]
fn dump_filter_preserves_lookalikes_and_handles_empty_boundaries() {
    for empty in ["", "\n", "  \n\t", "\\restrict key\n\\unrestrict key\n"] {
        assert_eq!(stable_dump(empty), "\n");
    }
    let schema = concat!(
        "-- Dumped from database versioned_table\n",
        "-- Dumped by pg_dump versions are not schema metadata\n",
        "CREATE TABLE sample (id integer CONSTRAINT sample_id_not_null NOT NULL);\n",
        "COMMENT ON TABLE sample IS '-- Dumped from database version 18.7';\n",
        "COMMENT ON COLUMN sample.id IS '\\restrict literal';\n"
    );
    assert_eq!(stable_dump(schema), schema);
    assert_eq!(stable_dump(&stable_dump(schema)), schema);
}

#[tokio::test]
async fn postgres18_layout_and_not_null_contract() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    let version: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(version.parse::<u32>().unwrap() / 10_000, 18);
    let data: String = sqlx::query_scalar("SHOW data_directory")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(data, "/var/lib/postgresql/18/docker");
    let mounts = docker(&["inspect", "--format", "{{json .Mounts}}", &pg.name]);
    let mounts: serde_json::Value = serde_json::from_str(&mounts).unwrap();
    assert!(
        mounts
            .as_array()
            .unwrap()
            .iter()
            .any(|m| { m["Destination"] == "/var/lib/postgresql" })
    );

    sqlx::query("CREATE TABLE pg18_original (id integer NOT NULL)")
        .execute(&mut conn)
        .await
        .unwrap();
    // pg18 retains the original NOT NULL constraint name after a rename;
    // this accounts for the named constraints in the re-recorded contract.
    sqlx::query("ALTER TABLE pg18_original RENAME TO pg18_boundary")
        .execute(&mut conn)
        .await
        .unwrap();
    let error = sqlx::query("INSERT INTO pg18_boundary VALUES (NULL)")
        .execute(&mut conn)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23502")
    );
    sqlx::query("INSERT INTO pg18_boundary VALUES (-2147483648), (2147483647)")
        .execute(&mut conn)
        .await
        .unwrap();
    let values: Vec<i32> = sqlx::query_scalar("SELECT id FROM pg18_boundary ORDER BY id")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(values, [i32::MIN, i32::MAX]);
    let dump = pg.dump();
    assert!(dump.contains("SET transaction_timeout = 0;"));
    assert!(dump.contains("CONSTRAINT pg18_original_id_not_null NOT NULL"));
    assert!(!dump.contains("-- Dumped from database version "));
    assert!(!dump.contains("-- Dumped by pg_dump version "));
    assert!(
        !dump
            .lines()
            .any(|line| line.starts_with("\\restrict ") || line.starts_with("\\unrestrict "))
    );
    conn.close().await.unwrap();
    drop(pg);
}

/// `created_at` of every journal row: each migration exactly once.
async fn assert_each_migration_once(conn: &mut PgConnection, migrations: &[Migration]) {
    let created: Vec<Option<i64>> = journal_rows(conn).await.into_iter().map(|r| r.2).collect();
    let expected: Vec<Option<i64>> = migrations.iter().map(|m| Some(m.when)).collect();
    assert_eq!(created, expected);
}

/// Wait until session `pid` runs a statement starting with `prefix`.
/// The query must not name the journal table: an idle session whose last
/// statement did counts as a possible migrator for the Rust runner.
async fn wait_for_statement(conn: &mut PgConnection, pid: i32, prefix: &str) {
    let deadline = Instant::now() + Duration::from_mins(1);
    while !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
           WHERE pid = $1 AND state = 'active' AND starts_with(query, $2))",
    )
    .bind(pid)
    .bind(prefix)
    .fetch_one(&mut *conn)
    .await
    .unwrap()
    {
        assert!(Instant::now() < deadline, "pid {pid} never ran `{prefix}`");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn pid(conn: &mut PgConnection) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(conn)
        .await
        .unwrap()
}

/// Wait until some client session other than `except` holds a granted
/// ACCESS EXCLUSIVE relation lock.
async fn wait_for_foreign_ddl_lock(conn: &mut PgConnection, except: &[i32]) {
    let deadline = Instant::now() + Duration::from_mins(1);
    loop {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
               WHERE l.locktype = 'relation' AND l.mode = 'AccessExclusiveLock' AND l.granted
                 AND a.backend_type = 'client backend' AND l.pid <> ALL($1))",
        )
        .bind(except)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        if found {
            return;
        }
        assert!(Instant::now() < deadline, "no DDL lock appeared in 60 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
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
    // The schema is owned by the SQL migrations (phase 7): after adding one,
    // re-record the contract dump from a fresh Rust migrate.
    if std::env::var_os("RECORD_DB_SCHEMA").is_some_and(|v| v == "1") {
        fs::write(repo_root().join("contract/db-schema.sql"), pg.dump()).unwrap();
    }
    assert_contract_dump(&pg);

    let again = migrate(&mut conn, &migrations).await.unwrap();
    assert!(again.applied.is_empty());
    assert_eq!(again.previous, migrations.last().map(|m| m.when));
}

/// A goal without an outcome or criteria can still be changed afterwards.
#[tokio::test]
async fn an_old_goal_without_criteria_becomes_a_thread() {
    let pg = Pg::start();
    let migrations = read_migrations(&migrations_dir()).unwrap();
    let end = migrations
        .iter()
        .position(|migration| migration.tag == "0221_companion_threads")
        .unwrap();
    let mut conn = pg.conn().await;
    migrate(&mut conn, &migrations[..end]).await.unwrap();
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username) VALUES ('11111111-1111-4111-8111-111111111111', 'goals');
           INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
             ('11111111-1111-4111-8111-111111111112', '11111111-1111-4111-8111-111111111111', 'default', 'D', 'd', true, 'personal');
           INSERT INTO companion_goals (user_id, workspace_id, request_key, title, request, outcome, acceptance_criteria)
           SELECT '11111111-1111-4111-8111-111111111111', '11111111-1111-4111-8111-111111111112', gen_random_uuid(), t, 'r', o, c::jsonb
             FROM (VALUES ('full', 'o', '["c"]'), ('no criteria', 'o', '[]'), ('no list', 'o', '{}'), ('no outcome', '', '["c"]')) v(t, o, c);"#,
    ).execute(&mut conn).await.unwrap();
    migrate(&mut conn, &migrations[..=end]).await.unwrap();
    let kinds: Vec<(String, String, String)> = sqlx::query_as(
        "UPDATE companion_goals SET protection_level = 2 RETURNING title, kind, outcome",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let is = |t: &str, k: &str, o: &str| (t.to_owned(), k.to_owned(), o.to_owned());
    assert_eq!(
        kinds,
        [
            is("full", "goal", "o"),
            is("no criteria", "thread", "o"),
            is("no list", "thread", "o"),
            is("no outcome", "thread", "")
        ]
    );
}

#[tokio::test]
async fn file_product_migration_backfills_latest_events_for_existing_sessions() {
    let pg = Pg::start();
    let migrations = read_migrations(&migrations_dir()).unwrap();
    let end = migrations
        .iter()
        .position(|migration| migration.tag == "0214_session_file_products")
        .unwrap();
    let mut conn = pg.conn().await;
    migrate(&mut conn, &migrations[..end]).await.unwrap();
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username) VALUES ('11111111-1111-4111-8111-111111111111', 'products');
           INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES
             ('11111111-1111-4111-8111-111111111112', '11111111-1111-4111-8111-111111111111', 'telegram', 'products');
           INSERT INTO agent_events (agent_id, session_id, type, data) VALUES
             ('worker','11111111-1111-4111-8111-111111111112','action','{"type":"file_change","path":"cat.txt","action":"write"}'),
             ('worker','11111111-1111-4111-8111-111111111112','action','{"type":"file_change","path":"cat.txt","action":"edit"}'),
             ('worker','11111111-1111-4111-8111-111111111112','action','{"type":"tool_call","path":"read.txt"}'),
             ('orphan','11111111-1111-4111-8111-111111111113','action','{"type":"file_change","path":"orphan.txt"}');"#,
    ).execute(&mut conn).await.unwrap();
    migrate(&mut conn, &migrations[..=end]).await.unwrap();
    let latest: Vec<(String, String, i64, i64)> =
        sqlx::query_as("SELECT path, action, first_event_id, event_id FROM session_file_products")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].0, "cat.txt");
    assert_eq!(latest[0].1, "edit");

    // A replayed older event can arrive after the backfill, but cannot undo it.
    sqlx::query("DELETE FROM agent_events WHERE id = $1::bigint - 1")
        .bind(latest[0].3)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO agent_events (id, agent_id, session_id, type, data)
        VALUES (($1::bigint - 1)::int, 'worker','11111111-1111-4111-8111-111111111112','action',
          '{"type":"file_change","path":"cat.txt","action":"write"}')"#,
    )
    .bind(latest[0].3)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("DELETE FROM agent_events")
        .execute(&mut conn)
        .await
        .unwrap();
    let retained: Vec<(String, String, i64, i64)> =
        sqlx::query_as("SELECT path, action, first_event_id, event_id FROM session_file_products")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(latest, retained);

    sqlx::query("DELETE FROM sessions WHERE id = '11111111-1111-4111-8111-111111111112'")
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM session_file_products")
            .fetch_one(&mut conn)
            .await
            .unwrap(),
        0
    );
}

/// The origins of notes and proposed skills from before they were recorded:
/// known where the agent or every reference still names a conversation, else
/// unclear.
#[tokio::test]
async fn the_origins_of_existing_notes_and_proposals_are_filled_in() {
    let pg = Pg::start();
    let migrations = read_migrations(&migrations_dir()).unwrap();
    let end = migrations
        .iter()
        .position(|migration| migration.tag == "0234_content_origins")
        .unwrap();
    let mut conn = pg.conn().await;
    migrate(&mut conn, &migrations[..end]).await.unwrap();
    let (user, chat, run) = (
        "11111111-1111-4111-8111-111111111111",
        "11111111-1111-4111-8111-111111111112",
        "11111111-1111-4111-8111-111111111113",
    );
    let proposal = |name: &str, refs: String| {
        format!(
            "INSERT INTO skill_proposals (user_id, fingerprint, name, description, draft_prompt_template, source_refs, last_exemplar_at)
               VALUES ('{user}', '{name}', '{name}', 'd', 't', '{refs}', now());"
        )
    };
    let note = |slug: &str, agent: &str| {
        format!(
            "INSERT INTO notes (user_id, slug, title, body, body_sha256, created_by_agent_id)
               VALUES ('{user}', '{slug}', '{slug}', 'b', 'x', {agent});"
        )
    };
    let sql = [
        format!(
            "INSERT INTO users (id, username) VALUES ('{user}', 'origins');
             INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{chat}', '{user}', 'web', 'c');
             INSERT INTO agents (id, session_id, user_id, status, role) VALUES ('here', '{chat}', '{user}', 'completed', 'worker');
             INSERT INTO trajectory_runs (id, user_id, root_session_id, outcome, started_at, ended_at, jsonl_path, jsonl_line)
               SELECT '{run}', '{user}', '{chat}', o, now(), now(), 'x', 1 FROM unnest(enum_range(NULL::trajectory_outcome)) o LIMIT 1;"
        ),
        note("typed", "NULL"),
        note("agent", "'here'"),
        note("pruned", "'gone'"),
        proposal("a-session", format!(r#"["learning:session:{chat}"]"#)),
        proposal("a-run", format!(r#"["trajectory:{run}"]"#)),
        proposal("mixed", format!(r#"["trajectory:{run}", "text"]"#)),
        proposal("old-text", r#"["text"]"#.to_owned()),
    ]
    .concat();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut conn)
        .await
        .unwrap();
    migrate(&mut conn, &migrations[..=end]).await.unwrap();
    let mut got: Vec<(String, Vec<String>, Option<i16>)> = sqlx::query_as(
        "SELECT slug, written_in::text[], written_level FROM notes
         UNION ALL SELECT name, written_in::text[], written_level FROM skill_proposals",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    got.sort();
    let known = || vec![chat.to_owned()];
    let want = [
        ("a-run", known(), None),
        ("a-session", known(), None),
        ("agent", known(), None),
        ("mixed", vec![], None),
        ("old-text", vec![], None),
        ("pruned", vec![], Some(4)),
        ("typed", vec![], None),
    ]
    .map(|(name, ids, level)| (name.to_owned(), ids, level));
    assert_eq!(got, want);
}

/// Choices of a database skill its user no longer has go without a word;
/// those of a mounted skill, which has no row, stay.
#[tokio::test]
async fn leftover_choices_of_lost_skills_are_removed() {
    let pg = Pg::start();
    let migrations = read_migrations(&migrations_dir()).unwrap();
    let end = migrations
        .iter()
        .position(|migration| migration.tag == "0239_workspace_skills")
        .unwrap();
    let mut conn = pg.conn().await;
    migrate(&mut conn, &migrations[..end]).await.unwrap();
    sqlx::raw_sql(
        r"INSERT INTO users (id, username) VALUES
            ('11111111-1111-4111-8111-111111111111', 'member'), ('11111111-1111-4111-8111-111111111112', 'left');
          INSERT INTO organizations (id, name, slug) VALUES ('11111111-1111-4111-8111-111111111113', 'O', 'o');
          INSERT INTO org_members (org_id, user_id, role) VALUES
            ('11111111-1111-4111-8111-111111111113', '11111111-1111-4111-8111-111111111111', 'member');
          INSERT INTO skills (id, name, description, user_id, org_id, is_system) VALUES
            ('shared', 'S', 'd', NULL, '11111111-1111-4111-8111-111111111113', false),
            ('own', 'O', 'd', '11111111-1111-4111-8111-111111111112', NULL, false),
            ('system', 'Y', 'd', NULL, NULL, true);
          INSERT INTO skill_selections (user_id, skill_id, mode)
            SELECT u.id::text, s, 'always' FROM users u,
              unnest(ARRAY['shared', 'own', 'system', 'deleted', 'external:agents-user:away:SKILL']) s;
          INSERT INTO skill_selections (user_id, skill_id, scope, mode) VALUES
            ('11111111-1111-4111-8111-111111111112', 'shared', 'chat', 'session');",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    migrate(&mut conn, &migrations[..=end]).await.unwrap();
    let mut kept: Vec<String> = sqlx::query_scalar(
        "SELECT u.username || ' ' || c.skill_id FROM skill_selections c JOIN users u ON u.id::text = c.user_id",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    kept.sort();
    assert_eq!(
        kept,
        [
            "left external:agents-user:away:SKILL",
            "left own",
            "left system",
            "member external:agents-user:away:SKILL",
            "member shared",
            "member system",
        ]
    );
    let told: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(told, 0);
}

#[tokio::test]
async fn database_migrated_by_node_applies_only_rust_owned_migrations() {
    let pg = Pg::start();
    let node_migrations = node_migrations();
    node_migrate(pg.url.clone(), node_migrations.clone()).await;
    let mut migrations = read_migrations(&migrations_dir()).unwrap();
    let mut conn = pg.conn().await;
    let before = journal_rows(&mut conn).await;
    let pending = &migrations[node_migrations.len()..];
    assert_eq!(without_ids(before.clone()), expected_rows(&node_migrations));
    sqlx::query("INSERT INTO settings (key, value, category) VALUES ('phase7.fixture', 'preserve me', 'qa')")
        .execute(&mut conn)
        .await
        .unwrap();

    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert_eq!(report.previous, node_migrations.last().map(|m| m.when));
    let pending_tags: Vec<_> = pending.iter().map(|m| m.tag.as_str()).collect();
    assert_eq!(report.applied, pending_tags);
    let after = journal_rows(&mut conn).await;
    assert_eq!(&after[..before.len()], before);
    assert_eq!(without_ids(after.clone()), expected_rows(&migrations));
    assert_contract_dump(&pg);

    // Exercise a new SQL migration even while the production journal has no
    // Rust-owned entries. Existing data must survive and be visible to its SQL.
    let last = migrations.last().unwrap();
    let next_number = last.tag.split_once('_').unwrap().0.parse::<u32>().unwrap() + 1;
    let tag = format!("{next_number:04}_qa_copy_existing_setting");
    let fixture = Migration::new(
        &tag,
        last.when + 1,
        "CREATE TABLE phase7_fixture AS SELECT value FROM settings WHERE key = 'phase7.fixture';",
    );
    migrations.push(fixture);

    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert_eq!(report.applied, [tag]);
    let upgraded = journal_rows(&mut conn).await;
    assert_eq!(&upgraded[..after.len()], after);
    assert_eq!(without_ids(upgraded.clone()), expected_rows(&migrations));
    for query in [
        "SELECT value FROM settings WHERE key = 'phase7.fixture'",
        "SELECT value FROM phase7_fixture",
    ] {
        let value: String = sqlx::query_scalar(query)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(value, "preserve me");
    }
    let again = migrate(&mut conn, &migrations).await.unwrap();
    assert!(again.applied.is_empty());
    assert_eq!(journal_rows(&mut conn).await, upgraded);
}

#[tokio::test]
async fn rust_completes_a_database_partially_migrated_by_node() {
    const NODE_APPLIES: usize = 120;
    let pg = Pg::start();
    let migrations = read_migrations(&migrations_dir()).unwrap();

    node_migrate(pg.url.clone(), migrations[..NODE_APPLIES].to_vec()).await;

    let mut conn = pg.conn().await;
    assert_eq!(journal_rows(&mut conn).await.len(), NODE_APPLIES);
    sqlx::query(
        "INSERT INTO settings (key, value, category) VALUES ('ki64.fixture', 'restore me', 'qa')",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    let node_journal = journal_rows(&mut conn).await;

    // KI #64: the upgrade also holds for a backup of that database. A real
    // dump with data, restored into a copy, which Rust completes; the source
    // copy is left exactly as Node migrated it.
    let restored_url = pg.dump_and_restore("restored");
    let mut restored = PgConnection::connect(&restored_url).await.unwrap();
    assert_eq!(journal_rows(&mut restored).await, node_journal);
    let report = migrate(&mut restored, &migrations).await.unwrap();
    assert_eq!(report.previous, Some(migrations[NODE_APPLIES - 1].when));
    assert_eq!(report.applied.len(), migrations.len() - NODE_APPLIES);
    assert_eq!(
        without_ids(journal_rows(&mut restored).await),
        expected_rows(&migrations)
    );
    let value: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'ki64.fixture'")
        .fetch_one(&mut restored)
        .await
        .unwrap();
    assert_eq!(value, "restore me");
    assert!(
        pg.dump_of("restored") == contract_dump(),
        "restored copy's schema differs from contract/db-schema.sql"
    );
    restored.close().await.unwrap();
    assert_eq!(
        journal_rows(&mut conn).await,
        node_journal,
        "source copy changed"
    );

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
async fn journal_insert_failure_rolls_back_successful_sql_and_all_pending_entries() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    let migrations = [
        Migration::new("initial", 1, "CREATE TABLE ledger (value int)"),
        Migration::new("second", 2, "INSERT INTO ledger VALUES (2)"),
        Migration::new("third", 3, "INSERT INTO ledger VALUES (3)"),
    ];
    migrate(&mut conn, &migrations[..1]).await.unwrap();
    let before = journal_rows(&mut conn).await;
    // Fail after both pending SQL bodies and the first journal insert succeed.
    // A bookkeeping failure must be atomic too, not only a SQL body failure.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_journal_insert() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             IF NEW.created_at = 3 THEN RAISE EXCEPTION 'test journal insert rejected'; END IF;
             RETURN NEW;
           END $$;
         CREATE TRIGGER reject_insert BEFORE INSERT ON drizzle.__drizzle_migrations
           FOR EACH ROW EXECUTE FUNCTION reject_journal_insert()",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    let err = migrate(&mut conn, &migrations).await.unwrap_err();
    match err {
        MigrateError::Database(source) => assert_eq!(
            source.as_database_error().unwrap().code().as_deref(),
            Some("P0001")
        ),
        other => panic!("unexpected error: {other:?}"),
    }
    // Flush the transaction's drop rollback and bound leaked-lock detection.
    sqlx::raw_sql("SET statement_timeout = '5s'")
        .execute(&mut conn)
        .await
        .unwrap();
    let mut observer = pg.conn().await;
    sqlx::raw_sql("SET statement_timeout = '5s'")
        .execute(&mut observer)
        .await
        .unwrap();
    assert_eq!(journal_rows(&mut observer).await, before);
    let values: Vec<i32> = sqlx::query_scalar("SELECT value FROM ledger ORDER BY value")
        .fetch_all(&mut observer)
        .await
        .unwrap();
    assert!(values.is_empty(), "pending data survived: {values:?}");
    observer.close().await.unwrap();

    sqlx::raw_sql("DROP TRIGGER reject_insert ON drizzle.__drizzle_migrations")
        .execute(&mut conn)
        .await
        .unwrap();
    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert_eq!(report.previous, Some(1));
    assert_eq!(report.applied, ["second", "third"]);
    assert_eq!(
        without_ids(journal_rows(&mut conn).await),
        expected_rows(&migrations)
    );
    let values: Vec<i32> = sqlx::query_scalar("SELECT value FROM ledger ORDER BY value")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(values, [2, 3]);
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

// Inject attempts and time so startup retry boundaries can be checked without
// relying on a slow host to happen to exceed the first-handshake timeout.
async fn retry_queue_fixture_connect<T, F, Fut>(
    mut connect: F,
    mut now: impl FnMut() -> Instant,
    deadline: Instant,
) -> Result<T, octipus_db::PoolError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, octipus_db::PoolError>>,
{
    loop {
        match connect().await {
            Err(octipus_db::PoolError::Connect(sqlx::Error::PoolTimedOut)) if now() < deadline => {
                eprintln!("first handshake exceeded 200 ms; retrying");
            }
            other => return other,
        }
    }
}

#[tokio::test]
async fn queue_fixture_startup_recovers_only_until_first_success() {
    use std::collections::VecDeque;
    use std::future::ready;

    let now = Instant::now();
    for timeouts in [0, 1, 3] {
        let mut outcomes = VecDeque::new();
        for _ in 0..timeouts {
            outcomes.push_back(Err(octipus_db::PoolError::Connect(
                sqlx::Error::PoolTimedOut,
            )));
        }
        outcomes.push_back(Ok(42));
        let result = retry_queue_fixture_connect(
            || ready(outcomes.pop_front().expect("retried after success")),
            || now,
            now + Duration::from_secs(30),
        )
        .await;
        assert_eq!(result.unwrap(), 42);
        assert!(outcomes.is_empty());
    }
}

#[tokio::test]
async fn queue_fixture_startup_stops_at_deadline_and_preserves_timeout() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(30);
    for exhausted_at in [deadline, deadline + Duration::from_nanos(1)] {
        let mut times = [
            deadline.checked_sub(Duration::from_nanos(1)).unwrap(),
            exhausted_at,
        ]
        .into_iter();
        let mut attempts = 0;
        let error = retry_queue_fixture_connect(
            || {
                attempts += 1;
                std::future::ready(Err::<(), _>(octipus_db::PoolError::Connect(
                    sqlx::Error::PoolTimedOut,
                )))
            },
            || times.next().expect("retried after deadline"),
            deadline,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            octipus_db::PoolError::Connect(sqlx::Error::PoolTimedOut)
        ));
        assert_eq!(attempts, 2);
        assert!(times.next().is_none());
    }
}

#[tokio::test]
async fn queue_fixture_startup_preserves_non_timeout_errors_without_retry() {
    let now = Instant::now();
    for error in [
        octipus_db::PoolError::Connect(sqlx::Error::Io(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
        ))),
        octipus_db::PoolError::Connect(sqlx::Error::Protocol("handshake rejected".into())),
        octipus_db::PoolError::Connect(sqlx::Error::PoolClosed),
        // Even a timeout wrapped as an invalid URL must not be retried.
        octipus_db::PoolError::InvalidUrl(sqlx::Error::PoolTimedOut),
    ] {
        let expected = format!("{error:?}");
        let mut error = Some(error);
        let result = retry_queue_fixture_connect(
            || std::future::ready(Err::<(), _>(error.take().expect("retried a real failure"))),
            || panic!("real failure consulted retry deadline"),
            now + Duration::from_secs(30),
        )
        .await
        .unwrap_err();
        assert_eq!(format!("{result:?}"), expected);
        assert!(error.is_none());
    }
}

#[tokio::test]
async fn pool_queues_acquisitions_beyond_the_connection_timeout_like_postgres_js() {
    const CONNECT_MS: u64 = 200;
    let pg = Pg::start();

    let config = octipus_core::config::DatabaseConfig {
        url: None,
        data_dir: String::new(),
        pool_size: 1,
        idle_timeout: Duration::ZERO,
        connection_timeout: Duration::from_millis(CONNECT_MS),
    };
    // connect() bounds the first handshake by CONNECT_MS. Under the full
    // parallel gate a SCRAM handshake can take longer than 200 ms (gate run
    // 20261211T183330Z-912362-7310 failed here with Connect(PoolTimedOut)), so
    // only that timeout is retried, up to a deadline; any other connect error
    // (refused, auth) fails at once. The pool keeps the 200 ms config the
    // queue assertions below are about.
    let secret = octipus_core::Secret::new(&pg.url);
    let deadline = Instant::now() + Duration::from_secs(30);
    let pool = retry_queue_fixture_connect(
        || octipus_db::connect(&secret, &config),
        Instant::now,
        deadline,
    )
    .await
    .unwrap();
    let held = pool.acquire().await.unwrap();
    let started = Instant::now();
    let queued = tokio::spawn({
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i32>("SELECT 42")
                .fetch_one(&pool)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(CONNECT_MS * 3)).await;
    assert!(
        !queued.is_finished(),
        "queued query did not wait for the slot"
    );
    assert_eq!(pool.size(), 1);
    drop(held);
    assert_eq!(queued.await.unwrap().unwrap(), 42);
    assert!(started.elapsed() > Duration::from_millis(CONNECT_MS));
    pool.close().await;
    assert!(matches!(pool.acquire().await, Err(sqlx::Error::PoolClosed)));
}

#[tokio::test]
async fn node_starting_during_a_rust_migration_waits_and_applies_nothing() {
    const NODE_APPLIES: usize = 120;
    let pg = Pg::start();
    let mut migrations = read_migrations(&migrations_dir()).unwrap();
    node_migrate(pg.url.clone(), migrations[..NODE_APPLIES].to_vec()).await;

    // Rust applies the rest; its first pending migration sleeps so that Node
    // starts while the Rust transaction is open. pg_sleep changes no schema.
    let slow = &migrations[NODE_APPLIES];
    migrations[NODE_APPLIES] = Migration::new(
        slow.tag.clone(),
        slow.when,
        format!(
            "SELECT pg_sleep(3);\n--> statement-breakpoint\n{}",
            slow.sql
        ),
    );
    let mut rust = pg.conn().await;
    let rust_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut rust)
        .await
        .unwrap();
    let rust_run = tokio::spawn(async move { migrate(&mut rust, &migrations).await });

    let mut observer = pg.conn().await;
    // Rust runs its first pending statement only with the journal locked.
    wait_for_statement(&mut observer, rust_pid, "SELECT pg_sleep(3)").await;
    // Node with the full journal, started while Rust holds the lock.
    let node = tokio::spawn(node_migrate(pg.url.clone(), node_migrations()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!node.is_finished(), "Node did not wait for Rust");
    let report = rust_run.await.unwrap().unwrap();
    node.await.expect("Node migrate failed");
    assert_eq!(
        report.applied.len(),
        read_migrations(&migrations_dir()).unwrap().len() - NODE_APPLIES
    );
    assert_each_migration_once(&mut observer, &read_migrations(&migrations_dir()).unwrap()).await;
    assert_contract_dump(&pg);
}

#[tokio::test]
async fn rust_waits_for_a_node_migration_in_progress_and_applies_only_its_own() {
    let pg = Pg::start();
    // Node's first migration keeps its transaction, and the DDL locks of its
    // new tables, open for a few seconds before Node inserts any journal row.
    // Node knows only its own pinned journal; Rust then applies exactly the
    // Rust-owned suffix past it (empty until the first such migration).
    let mut node_side = node_migrations();
    let node_len = node_side.len();
    let first = &node_side[0];
    node_side[0] = Migration::new(
        first.tag.clone(),
        first.when,
        format!(
            "{}\n--> statement-breakpoint\nSELECT pg_sleep(3);",
            first.sql
        ),
    );
    let node = tokio::spawn(node_migrate(pg.url.clone(), node_side));

    let migrations = read_migrations(&migrations_dir()).unwrap();
    let mut conn = pg.conn().await;
    let own_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    // Node creates the bookkeeping table outside its transaction; any DDL
    // lock after that belongs to the migration transaction.
    let deadline = Instant::now() + Duration::from_mins(1);
    while !sqlx::query_scalar::<_, bool>(
        "SELECT to_regclass('drizzle.__drizzle_migrations') IS NOT NULL",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap()
    {
        assert!(Instant::now() < deadline, "Node never created its journal");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_for_foreign_ddl_lock(&mut conn, &[own_pid]).await;
    let report = migrate(&mut conn, &migrations).await.unwrap();
    let rust_only: Vec<_> = migrations[node_len..]
        .iter()
        .map(|m| m.tag.clone())
        .collect();
    assert_eq!(report.applied, rust_only);
    node.await.expect("Node migrate failed");
    assert_each_migration_once(&mut conn, &migrations).await;
    assert_contract_dump(&pg);
}

#[tokio::test]
async fn rust_waits_for_a_pure_dml_node_migration_before_its_journal_insert() {
    let pg = Pg::start();
    let create = Migration::new("0000_table", 1, "CREATE TABLE dml_probe (id int)");
    let insert = Migration::new(
        "0001_rows",
        2,
        "INSERT INTO dml_probe VALUES (1);\n--> statement-breakpoint\nSELECT pg_sleep(3);",
    );
    node_migrate(pg.url.clone(), vec![create.clone()]).await;

    // Node inserts the row, then sleeps before its journal insert: the window
    // in which it holds no lock on the journal or any DDL lock.
    let migrations = vec![create, insert];
    let node = tokio::spawn(node_migrate(pg.url.clone(), migrations.clone()));
    let mut conn = pg.conn().await;
    let own_pid = pid(&mut conn).await;
    let deadline = Instant::now() + Duration::from_mins(1);
    while !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid <> $1
           AND backend_xid IS NOT NULL AND query LIKE '%pg_sleep(3)%')",
    )
    .bind(own_pid)
    .fetch_one(&mut conn)
    .await
    .unwrap()
    {
        assert!(Instant::now() < deadline, "Node never reached its sleep");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let report = migrate(&mut conn, &migrations).await.unwrap();
    assert!(report.applied.is_empty(), "{:?}", report.applied);
    node.await.expect("Node migrate failed");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dml_probe")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    assert_each_migration_once(&mut conn, &migrations).await;
}

#[tokio::test]
async fn sessions_that_may_be_migrating_hold_off_rust_until_the_wait_ends() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    let first = Migration::new("first", 1, "CREATE TABLE first (id int)");
    let second = Migration::new("second", 2, "CREATE TABLE second (id int)");
    migrate(&mut conn, std::slice::from_ref(&first))
        .await
        .unwrap();
    let pending = [first, second];
    let wait = Duration::from_millis(300);

    // An open transaction, and an idle session whose last statement read the
    // journal (a migrator between its watermark read and its transaction).
    let mut other = pg.conn().await;
    let other_pid = pid(&mut other).await;
    for setup in [
        "BEGIN; SELECT 1",
        "COMMIT; SELECT count(*) FROM drizzle.__drizzle_migrations",
    ] {
        sqlx::raw_sql(setup).execute(&mut other).await.unwrap();
        let start = Instant::now();
        let err = migrate_waiting(&mut conn, &pending, wait)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MigrateError::ConcurrentMigration { pid } if pid == other_pid),
            "{setup}: {err:?}"
        );
        assert!(start.elapsed() >= wait, "{setup}: gave up early");
        assert_eq!(journal_rows(&mut conn).await.len(), 1, "{setup}");
    }

    // Nothing pending: no wait, whatever other sessions do.
    let report = migrate_waiting(&mut conn, &pending[..1], Duration::ZERO)
        .await
        .unwrap();
    assert!(report.applied.is_empty());

    // An idle connection that did something else, like a serving Node app's
    // pool, does not hold Rust off.
    sqlx::raw_sql("SELECT 1").execute(&mut other).await.unwrap();
    let report = migrate_waiting(&mut conn, &pending, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(report.applied, ["second"]);
}

#[tokio::test]
async fn hidden_foreign_role_activity_cannot_bypass_migration_guard() {
    let pg = Pg::start();
    let mut admin = pg.conn().await;
    let first = Migration::new("first", 1, "CREATE TABLE role_probe (id int)");
    let second = Migration::new("second", 2, "INSERT INTO role_probe VALUES (1)");
    migrate(&mut admin, std::slice::from_ref(&first))
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE ROLE rust_qa LOGIN PASSWORD 'test-only';
         GRANT CREATE ON DATABASE octipus TO rust_qa;
         GRANT ALL ON SCHEMA public, drizzle TO rust_qa;
         GRANT ALL ON ALL TABLES IN SCHEMA public, drizzle TO rust_qa;
         GRANT ALL ON ALL SEQUENCES IN SCHEMA drizzle TO rust_qa",
    )
    .execute(&mut admin)
    .await
    .unwrap();
    // Real distinct login: SET ROLE would retain the postgres session owner
    // and would not exercise pg_stat_activity's cross-role redaction.
    let options = pg
        .url
        .parse::<sqlx::postgres::PgConnectOptions>()
        .unwrap()
        .username("rust_qa");
    let mut rust = PgConnection::connect_with(&options).await.unwrap();
    let admin_pid = pid(&mut admin).await;
    sqlx::raw_sql("BEGIN; INSERT INTO role_probe VALUES (1)")
        .execute(&mut admin)
        .await
        .unwrap();
    let hidden: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT state, xact_start::text FROM pg_stat_activity WHERE pid = $1")
            .bind(admin_pid)
            .fetch_one(&mut rust)
            .await
            .unwrap();
    assert_eq!(
        hidden,
        (None, None),
        "probe must exercise redacted activity"
    );

    let pending = [first, second];
    let result = migrate_waiting(&mut rust, &pending, Duration::ZERO).await;
    sqlx::raw_sql("ROLLBACK").execute(&mut admin).await.unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM role_probe")
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert!(
        matches!(result, Err(MigrateError::ConcurrentMigration { pid }) if pid == admin_pid),
        "redacted activity must fail closed, got {result:?}; committed rows: {rows}"
    );
    assert_eq!(rows, 0);
    assert_eq!(journal_rows(&mut admin).await.len(), 1);
    let no_op = migrate_waiting(&mut rust, &pending[..1], Duration::ZERO)
        .await
        .unwrap();
    assert!(no_op.applied.is_empty());
    admin.close().await.unwrap();
    // The server lists a closed session a moment longer.
    let resumed = migrate_waiting(&mut rust, &pending, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(resumed.applied, ["second"]);
    assert_eq!(journal_rows(&mut rust).await.len(), 2);
}

#[tokio::test]
async fn disabled_activity_tracking_cannot_bypass_migration_guard() {
    let pg = Pg::start();
    let mut rust = pg.conn().await;
    let first = Migration::new("first", 1, "CREATE TABLE tracking_probe (id int)");
    let second = Migration::new("second", 2, "INSERT INTO tracking_probe VALUES (1)");
    migrate(&mut rust, std::slice::from_ref(&first))
        .await
        .unwrap();
    let mut other = pg.conn().await;
    let other_pid = pid(&mut other).await;
    sqlx::raw_sql("SET track_activities = off; BEGIN; INSERT INTO tracking_probe VALUES (1)")
        .execute(&mut other)
        .await
        .unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM pg_stat_activity WHERE pid = $1")
        .bind(other_pid)
        .fetch_one(&mut rust)
        .await
        .unwrap();
    assert_eq!(state, "disabled");
    let pending = [first, second];
    let result = migrate_waiting(&mut rust, &pending, Duration::ZERO).await;
    sqlx::raw_sql("ROLLBACK").execute(&mut other).await.unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_probe")
        .fetch_one(&mut rust)
        .await
        .unwrap();
    assert!(
        matches!(result, Err(MigrateError::ConcurrentMigration { pid }) if pid == other_pid),
        "disabled activity must fail closed, got {result:?}; committed rows: {rows}"
    );
    assert_eq!(rows, 0);
    assert_eq!(journal_rows(&mut rust).await.len(), 1);
    let no_op = migrate_waiting(&mut rust, &pending[..1], Duration::ZERO)
        .await
        .unwrap();
    assert!(no_op.applied.is_empty());
    other.close().await.unwrap();
    // The server lists a closed session a moment longer.
    let resumed = migrate_waiting(&mut rust, &pending, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(resumed.applied, ["second"]);
    assert_eq!(journal_rows(&mut rust).await.len(), 2);
}

#[tokio::test]
async fn cancelling_a_statement_rolls_back_and_releases_journal_lock() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    let first = Migration::new("first", 1, "CREATE TABLE cancel_base (id int)");
    migrate(&mut conn, std::slice::from_ref(&first))
        .await
        .unwrap();
    let before = journal_rows(&mut conn).await;
    let rust_pid = pid(&mut conn).await;
    let pending = [
        first.clone(),
        Migration::new(
            "second",
            2,
            "CREATE TABLE cancel_pending (id int);\n--> statement-breakpoint\nSELECT pg_sleep(60)",
        ),
    ];
    let task = tokio::spawn(async move { migrate(&mut conn, &pending).await });
    let mut observer = pg.conn().await;
    wait_for_statement(&mut observer, rust_pid, "\nSELECT pg_sleep(60)").await;
    let cancelled: bool = sqlx::query_scalar("SELECT pg_cancel_backend($1)")
        .bind(rust_pid)
        .fetch_one(&mut observer)
        .await
        .unwrap();
    assert!(cancelled);
    let err = task.await.unwrap().unwrap_err();
    assert!(
        matches!(err, MigrateError::Statement { ref tag, statement: 2, .. } if tag == "second"),
        "{err:?}"
    );
    // Bounded database-side check: cancellation must release the journal's
    // ACCESS EXCLUSIVE lock, not leave the next runner blocked indefinitely.
    sqlx::raw_sql("SET statement_timeout = '5s'")
        .execute(&mut observer)
        .await
        .unwrap();
    assert_eq!(journal_rows(&mut observer).await, before);
    let absent: bool = sqlx::query_scalar("SELECT to_regclass('public.cancel_pending') IS NULL")
        .fetch_one(&mut observer)
        .await
        .unwrap();
    assert!(absent, "uncommitted DDL survived cancellation");
    let retry = [
        first,
        Migration::new("second", 2, "CREATE TABLE cancel_pending (id int)"),
    ];
    let report = migrate(&mut observer, &retry).await.unwrap();
    assert_eq!(report.applied, ["second"]);
    assert_each_migration_once(&mut observer, &retry).await;
}

#[tokio::test]
async fn aborting_a_migration_task_releases_the_journal_lock_promptly() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    let first = Migration::new("first", 1, "CREATE TABLE abort_base (id int)");
    migrate(&mut conn, std::slice::from_ref(&first))
        .await
        .unwrap();
    let before = journal_rows(&mut conn).await;
    let rust_pid = pid(&mut conn).await;
    let pending = [
        first.clone(),
        Migration::new(
            "second",
            2,
            "CREATE TABLE abort_pending (id int);\n--> statement-breakpoint\nSELECT pg_sleep(60)",
        ),
    ];
    // The task owns the connection: aborting it drops the socket while the
    // server is still inside pg_sleep, without any server-side cancel.
    let task = tokio::spawn(async move { migrate(&mut conn, &pending).await });
    let mut observer = pg.conn().await;
    wait_for_statement(&mut observer, rust_pid, "\nSELECT pg_sleep(60)").await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let aborted = Instant::now();
    // The backend must notice the closed socket and roll back well before
    // pg_sleep(60) ends; a leaked lock makes this read hit the 5 s timeout.
    sqlx::raw_sql("SET statement_timeout = '5s'")
        .execute(&mut observer)
        .await
        .unwrap();
    assert_eq!(journal_rows(&mut observer).await, before);
    assert!(
        aborted.elapsed() < Duration::from_secs(5),
        "{:?}",
        aborted.elapsed()
    );
    let absent: bool = sqlx::query_scalar("SELECT to_regclass('public.abort_pending') IS NULL")
        .fetch_one(&mut observer)
        .await
        .unwrap();
    assert!(absent, "uncommitted DDL survived the aborted task");
    let retry = [
        first,
        Migration::new("second", 2, "CREATE TABLE abort_pending (id int)"),
    ];
    let report = migrate(&mut observer, &retry).await.unwrap();
    assert_eq!(report.applied, ["second"]);
    assert_each_migration_once(&mut observer, &retry).await;
    // The check interval is SET LOCAL: the caller's session keeps its value.
    let interval: String = sqlx::query_scalar("SHOW client_connection_check_interval")
        .fetch_one(&mut observer)
        .await
        .unwrap();
    assert_eq!(interval, "0");
}

#[tokio::test]
async fn migration_connection_check_is_local_on_commit_no_op_and_rollback() {
    let pg = Pg::start();
    let mut conn = pg.conn().await;
    sqlx::raw_sql("SET client_connection_check_interval = '7s'")
        .execute(&mut conn)
        .await
        .unwrap();
    let first = Migration::new(
        "first",
        1,
        "CREATE TABLE check_interval AS SELECT \
         current_setting('client_connection_check_interval')::interval = interval '1 second' AS bounded",
    );
    let report = migrate(&mut conn, std::slice::from_ref(&first))
        .await
        .unwrap();
    assert_eq!(report.applied, ["first"]);
    let bounded: bool = sqlx::query_scalar("SELECT bounded FROM check_interval")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert!(
        bounded,
        "migration did not override the caller's 7 s interval"
    );
    let before = journal_rows(&mut conn).await;

    // Success and the no-op path must both restore the caller's setting.
    for _ in 0..2 {
        let interval: String = sqlx::query_scalar("SHOW client_connection_check_interval")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(interval, "7s");
        assert!(
            migrate(&mut conn, std::slice::from_ref(&first))
                .await
                .unwrap()
                .applied
                .is_empty()
        );
    }

    let failing = [
        first,
        Migration::new(
            "second",
            2,
            "CREATE TABLE check_interval_rollback (id int);\n--> statement-breakpoint\nSELECT 1 / 0",
        ),
    ];
    let err = migrate(&mut conn, &failing).await.unwrap_err();
    assert!(matches!(err, MigrateError::Statement { statement: 2, .. }));
    let interval: String = sqlx::query_scalar("SHOW client_connection_check_interval")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(interval, "7s");
    assert_eq!(journal_rows(&mut conn).await, before);
    let absent: bool =
        sqlx::query_scalar("SELECT to_regclass('public.check_interval_rollback') IS NULL")
            .fetch_one(&mut conn)
            .await
            .unwrap();
    assert!(absent, "failed migration DDL survived rollback");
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
