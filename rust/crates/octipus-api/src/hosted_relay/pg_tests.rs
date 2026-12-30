//! Relay `link` / `unlink` rows on a real Postgres (Docker, label
//! `octipus-rust-test=1`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use super::*;

const USER: &str = "11111111-1111-4111-8111-111111111111";

#[tokio::test]
async fn a_link_row_binds_the_chat_to_whoever_asked_and_unlink_unbinds() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('{USER}', 'u')"
    )))
    .execute(&db)
    .await
    .unwrap();
    octipus_db::kv::set(&db, &format!("{KV_TG_LINK}tok"), USER, 60)
        .await
        .unwrap();
    let body = json!({"token": "tok", "chat_id": 42, "user_id": 42, "username": "pat"});
    let bound = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT user_id::text FROM channel_identities WHERE channel_type = 'telegram' AND external_id = '42'",
        )
        .fetch_optional(&db)
        .await
        .unwrap()
    };

    // An unknown token binds nobody.
    let stranger = json!({"token": "other", "user_id": 43});
    telegram_link(&db, &stranger).await.unwrap();
    telegram_link(&db, &body).await.unwrap();
    assert_eq!(bound().await.as_deref(), Some(USER));
    assert_eq!(
        octipus_db::kv::get(&db, &format!("{KV_TG_LINK}tok"))
            .await
            .unwrap(),
        None,
        "the token is spent"
    );
    // Delivered twice: still one binding.
    telegram_link(&db, &body).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_identities")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        inbound_user(&db, "42").await.as_deref(),
        Some(USER),
        "the Telegram adapter finds the linked user"
    );

    telegram_unlink(&db, &json!({"chat_id": 42, "user_id": 42}))
        .await
        .unwrap();
    assert_eq!(bound().await, None);
}

async fn inbound_user(db: &PgPool, external: &str) -> Option<String> {
    crate::routes::channels::inbound::find_user(db, "telegram", external)
        .await
        .unwrap()
}
