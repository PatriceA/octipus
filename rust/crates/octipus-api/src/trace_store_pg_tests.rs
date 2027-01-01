//! The guards around storing a full trace on a real Postgres (Docker, label
//! `octipus-rust-test=1`): what a turn end to end cannot time or set up.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use octipus_agent::trajectories::trace::{RunInfo, TraceRun, TraceScope, TraceTurn};
use octipus_models::{Message, Request};
use octipus_security::vault::{VaultKeyRow, VaultKeys};
use sqlx::PgPool;

use super::{allowed, host};
use crate::AppState;
use crate::pipeline::Native;

const USER: &str = "71717171-7171-4717-8717-000000000001";
const WS: &str = "71717171-7171-4717-8717-000000000002";
const SESSION: &str = "71717171-7171-4717-8717-000000000003";
const MASTER: &str = "test-only-master-key-0123456789abcdef";

async fn exec(db: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db)
        .await
        .unwrap();
}

/// A user, a personal workspace that opted in and a session in it.
async fn seed(db: &PgPool, root: &Path) -> (Arc<AppState>, TraceTurn) {
    exec(
        db,
        &format!(
            r#"INSERT INTO users (id, username) VALUES ('{USER}', 'owner');
               INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind, metadata)
                 VALUES ('{WS}', '{USER}', 'w', 'W', 'w', false, 'personal', '{{"fullTrace": true}}');
               INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
                 VALUES ('{SESSION}', '{USER}', '{WS}', 'webchat', 'c');
               INSERT INTO settings (key, value, value_type, category)
                 VALUES ('trajectories.fullTrace', 'true', 'boolean', 'logging');"#
        ),
    )
    .await;
    let env = [("MASTER_KEY".to_owned(), MASTER.to_owned())].into();
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(db.clone(), env));
    let turn = TraceTurn {
        root_session_id: SESSION.into(),
        user_id: USER.into(),
        workspace_id: WS.into(),
        channel: None,
        workspace_root: root.to_path_buf(),
    };
    (Arc::new(state), turn)
}

async fn scope(state: &Arc<AppState>, db: &PgPool, turn: &TraceTurn) -> Arc<dyn TraceScope> {
    host(Arc::downgrade(state), db.clone())(turn.clone())
        .await
        .expect("the turn is traced")
}

/// Stores a run of one request; its path.
async fn store(scope: &Arc<dyn TraceScope>, text: &str) -> Option<String> {
    let run = TraceRun::new(
        Arc::clone(scope),
        RunInfo {
            agent_id: "agent".into(),
            parent_agent_id: None,
            role: "general".into(),
            model_name: "m".into(),
            model_id: "m".into(),
            provider: "openai".into(),
        },
    );
    run.capture().request(&Request {
        messages: vec![Message::user(text)],
        ..Request::default()
    });
    run.store().await
}

fn files(root: &Path) -> usize {
    super::days(&super::dir(root))
        .iter()
        .map(|(_, day)| super::entries(day).len())
        .sum()
}

/// The database rule that a shared workspace has no owning user is not the
/// only thing that keeps it out.
#[tokio::test]
async fn a_shared_workspace_is_never_traced() {
    let (pg, _url, db) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let (state, turn) = seed(&db, root.path()).await;
    let traced = async || allowed(&state, &db, &turn).await.unwrap().is_some();
    assert!(traced().await);
    exec(&db, "UPDATE workspaces SET kind = 'shared', user_id = NULL").await;
    assert!(!traced().await);
    exec(
        &db,
        &format!(
            "ALTER TABLE workspaces DROP CONSTRAINT workspaces_kind_chk;
             UPDATE workspaces SET user_id = '{USER}'"
        ),
    )
    .await;
    assert!(!traced().await);
    db.close().await;
    drop(pg);
}

/// A session or workspace deleted, or a turn discarded, after the store
/// checked them and before its file is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_written_while_its_owner_goes_is_removed() {
    let (pg, _url, db) = common::start_pg().await;
    for gone in ["sessions", "workspaces", "turn"] {
        let root = tempfile::tempdir().unwrap();
        let (state, turn) = seed(&db, root.path()).await;
        let scope = scope(&state, &db, &turn).await;
        // The store reads the model row after its checks: hold it there.
        let mut tx = db.begin().await.unwrap();
        sqlx::query("LOCK TABLE model_config IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await
            .unwrap();
        let stored = tokio::spawn({
            let scope = Arc::clone(&scope);
            async move { store(&scope, "hello").await }
        });
        loop {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND relation = 'model_config'::regclass AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            if waits {
                break;
            }
            assert!(!stored.is_finished(), "{gone}: never reached the model row");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if gone == "turn" {
            scope.discard();
        } else {
            exec(&db, &format!("DELETE FROM {gone}")).await;
        }
        tx.rollback().await.unwrap();
        assert_eq!(stored.await.unwrap(), None, "{gone}");
        assert_eq!(files(root.path()), 0, "{gone}");
        exec(&db, "TRUNCATE users, settings CASCADE").await;
    }
    db.close().await;
    drop(pg);
}

/// Masking reads every secret of the user twice a turn; that must not bury
/// the accesses somebody made.
#[tokio::test]
async fn masking_leaves_no_access_in_the_audit() {
    let (pg, _url, db) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let (state, turn) = seed(&db, root.path()).await;
    let row = VaultKeyRow {
        scope: "user",
        user_id: USER,
        workspace_id: None,
    };
    let ct = VaultKeys::new(MASTER)
        .unwrap()
        .encrypt_for_row(row, r#"{"user": "x", "password": "hunter22"}"#)
        .unwrap();
    sqlx::query(
        "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, key_version)
         VALUES ($1, 'user', 'mine', 'api_key', $2, $3, $4, $5)",
    )
    .bind(USER)
    .bind(ct.encrypted_value)
    .bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag)
    .bind(ct.key_version)
    .execute(&db)
    .await
    .unwrap();
    let path = store(&scope(&state, &db, &turn).await, "it is hunter22")
        .await
        .unwrap();
    let text = std::fs::read_to_string(root.path().join(path)).unwrap();
    assert!(text.contains("it is [REDACTED_CREDENTIAL]"), "{text}");
    let seen: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT sum(access_count::int) FROM vault)::bigint,
                (SELECT count(*) FROM audit_log WHERE action::text = 'credential_accessed')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(seen, (0, 0));
    db.close().await;
    drop(pg);
}
