//! What a scheduled run stores, on a real Postgres (Docker, label
//! `octipus-rust-test=1`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use super::record_exchange;

#[tokio::test]
async fn a_scheduled_runs_question_is_marked_as_not_typed() {
    let (_pg, _url, db) = common::start_pg().await;
    let session = "cccccccc-0000-4000-8000-000000000001";
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('11111111-1111-4111-8111-111111111111', 'u');
         INSERT INTO sessions (id, user_id, channel_type, channel_id)
           VALUES ('{session}', '11111111-1111-4111-8111-111111111111', 'webchat', 'a')"
    )))
    .execute(&db)
    .await
    .unwrap();
    record_exchange(&db, session, "Check the build", "It passes.")
        .await
        .unwrap();
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT role::text, metadata->>'automated' FROM messages ORDER BY created_at",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("user".to_owned(), Some("true".to_owned())),
            ("assistant".to_owned(), None)
        ]
    );
}

/// A worker's answer is an agent's answer like any other (a guest link shows
/// only those).
#[tokio::test]
async fn a_scheduled_workers_answer_is_marked_as_an_answer() {
    let (_pg, _url, db) = common::start_pg().await;
    let session = "cccccccc-0000-4000-8000-000000000001";
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('11111111-1111-4111-8111-111111111111', 'u');
         INSERT INTO sessions (id, user_id, channel_type, channel_id)
           VALUES ('{session}', '11111111-1111-4111-8111-111111111111', 'webchat', 'a')"
    )))
    .execute(&db)
    .await
    .unwrap();
    record_exchange(&db, session, "Check the build", "It passes.")
        .await
        .unwrap();
    let marked: Option<String> = sqlx::query_scalar(
        "SELECT metadata->>'directReply' FROM messages WHERE role = 'assistant'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(marked.as_deref(), Some("true"));
}
