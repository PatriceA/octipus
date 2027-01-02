//! Progress rows on a real Postgres (Docker, label `octipus-rust-test=1`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use super::*;

const USER: &str = "72727272-7272-4727-8727-000000000001";
const SESSION: &str = "72727272-7272-4727-8727-000000000002";

/// What an agent says in a hidden turn (a Companion check-in) stays out of the chat.
#[tokio::test]
async fn a_hidden_turn_stores_no_progress() {
    let (_pg, _url, pool) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('{USER}', 'owner');
         INSERT INTO sessions (id, user_id, channel_type, channel_id)
           VALUES ('{SESSION}', '{USER}', 'webchat', 'c');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let state = AppState::new(None, None).unwrap();
    let slot = Arc::default();
    for hidden in [true, false] {
        register_status_slot(SESSION, &slot, &[], hidden);
        let from = ProgressFrom {
            session_id: SESSION,
            user_id: USER,
            agent_id: "a",
            generation: None,
        };
        let sent = post_progress(&state, &pool, from, "a finding", (Value::Null, Value::Null))
            .await
            .unwrap();
        assert_eq!(sent.is_none(), hidden);
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, i64::from(!hidden));
    }
}
