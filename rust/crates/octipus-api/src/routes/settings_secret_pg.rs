//! Known issue #90 on a real Postgres (Docker, label `octipus-rust-test=1`,
//! removed on drop): the artifact signing key `artifacts.tokenSecret` through
//! the shared settings write. A failed write keeps the value out of its error
//! text, a stale shared-cache copy is evicted, and the listener reloads the
//! new value into a snapshot that was already warm.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;
use std::time::Duration;

use octipus_core::config::Env;
use serde_json::Value;

use super::ctx;
use crate::AppState;
use crate::pipeline::{Failure, Native};

const KEY: &str = "artifacts.tokenSecret";
const OLD: &str = "0000000000000000000000000000000000000000000000000000000000000001";
const STALE: &str = "stale-cached-signing-key-0123456789abcdef0123456789abcdef";
const REFUSED: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222222222222222222222222222";

async fn snapshot_value(state: &AppState) -> Option<Value> {
    let native = state.native.as_ref().unwrap();
    native.settings().current().await?.service.get(KEY).cloned()
}

#[tokio::test]
async fn signing_key_write_redacts_failures_evicts_the_cache_and_reloads_a_warm_snapshot() {
    let (pg, _url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category, is_secret, updated_by) VALUES ($1, $2, 'string', 'artifacts', true, 'seed')")
        .bind(KEY)
        .bind(OLD)
        .execute(&db)
        .await
        .unwrap();
    octipus_db::kv::set(&db, &format!("settings:{KEY}"), STALE, 3600)
        .await
        .unwrap();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    // Warm: the snapshot already serves the old key.
    assert_eq!(snapshot_value(&state).await, Some(Value::from(OLD)));

    // A failed write: the database refuses, the error text never holds it.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_signing_key() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'forced failure'; END $$;
         CREATE TRIGGER refuse_signing_key BEFORE INSERT OR UPDATE ON settings
           FOR EACH ROW WHEN (NEW.key = 'artifacts.tokenSecret') EXECUTE FUNCTION refuse_signing_key();",
    )
    .execute(&db)
    .await
    .unwrap();
    let c = ctx(&state).await.unwrap();
    match c.set(KEY, Value::from(REFUSED), "system:bootstrap").await {
        Err(Failure::Internal(message)) => {
            assert!(!message.contains(REFUSED), "{message}");
            assert!(message.contains("[redacted]"), "{message}");
        }
        other => panic!("the forced failure was not reported: {other:?}"),
    }
    let stored: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = $1")
        .bind(KEY)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(stored, OLD);
    sqlx::raw_sql(
        "DROP TRIGGER refuse_signing_key ON settings; DROP FUNCTION refuse_signing_key();",
    )
    .execute(&db)
    .await
    .unwrap();

    // A good write: stored, the stale cache copy gone, nothing cached.
    assert_eq!(
        c.set(KEY, Value::from(NEW), "system:bootstrap")
            .await
            .unwrap(),
        Ok(())
    );
    drop(c);
    let cached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM kv_store WHERE key = $1 OR strpos(value, $2) > 0 OR strpos(value, $3) > 0",
    )
    .bind(format!("settings:{KEY}"))
    .bind(NEW)
    .bind(STALE)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(cached, 0);

    // The value-less event reloads the warm snapshot from the row.
    state.native.as_ref().unwrap().settings().settle().await;
    let mut reloaded = snapshot_value(&state).await;
    for _ in 0..50 {
        if reloaded == Some(Value::from(NEW)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        reloaded = snapshot_value(&state).await;
    }
    assert_eq!(reloaded, Some(Value::from(NEW)));
    drop(state);
    db.close().await;
    drop(pg);
}
