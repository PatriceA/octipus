//! Companion authority checks against the migrated `PostgreSQL` schema.
#![allow(clippy::unwrap_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use common::{Pg, repo_root};
use octipus_memory::companion_basis::{BasisError, verify_companion_basis};
use serde_json::json;
use sqlx::PgPool;

const OWNER: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";
const CHAT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const CLEARED: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const AGED: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

async fn seeded(db: &PgPool) {
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut db.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    let setup = format!(
        r"INSERT INTO users (id, username, email) VALUES
           ('{OWNER}', 'owner', 'owner@example.test'), ('{OTHER}', 'other', 'other@example.test');
           INSERT INTO sessions (id, user_id, channel_type, channel_id, context) VALUES
           ('{CHAT}', '{OWNER}', 'webchat', 'chat',
              jsonb_build_object('conversationGeneration', 'new', 'clearedAt', (now() - interval '45 minutes')::text)),
           ('{AGED}', '{OWNER}', 'webchat', 'aged', '{{}}'),
           ('{CLEARED}', '{OWNER}', 'webchat', 'cleared',
              jsonb_build_object('clearedAt', (now() - interval '45 minutes')::text));"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(setup))
        .execute(db)
        .await
        .unwrap();
    let rows = [
        (
            1,
            CHAT,
            "user",
            "current words",
            10,
            r#"{"sessionGeneration":"new"}"#,
        ),
        (
            2,
            CHAT,
            "user",
            "winning words",
            10,
            r#"{"sessionGeneration":"new"}"#,
        ),
        (
            3,
            CHAT,
            "user",
            "private words",
            1,
            r#"{"sessionGeneration":"new","visibility":"internal"}"#,
        ),
        (
            4,
            CHAT,
            "user",
            "scheduled words",
            2,
            r#"{"sessionGeneration":"new","trigger":"schedule"}"#,
        ),
        (
            5,
            CHAT,
            "assistant",
            "assistant words",
            3,
            r#"{"sessionGeneration":"new"}"#,
        ),
        (
            6,
            CHAT,
            "user",
            "stale generation",
            4,
            r#"{"sessionGeneration":"old"}"#,
        ),
        (7, CHAT, "user", "legacy current", 20, "{}"),
        (8, CHAT, "user", "fourth eligible", 21, "{}"),
        (9, CHAT, "user", "fifth eligible", 22, "{}"),
        (10, CHAT, "user", "sixth eligible", 23, "{}"),
        (11, CLEARED, "user", "legacy cleared", 46, "{}"),
        (12, AGED, "user", "within window", 1430, "{}"),
        (13, AGED, "user", "outside window", 1450, "{}"),
    ];
    let mut tx = db.begin().await.unwrap();
    for (n, session, role, content, minutes, metadata) in rows {
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, metadata, created_at)
             VALUES ($1::uuid, $2::uuid, $3::message_role, $4, $5::jsonb, now() - make_interval(mins => $6))",
        )
        .bind(format!("00000000-0000-4000-8000-0000000000{n:02}"))
        .bind(session)
        .bind(role)
        .bind(content)
        .bind(metadata)
        .bind(minutes)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn owner_basis_filters_before_ordering_and_limits() {
    let pg = Pg::start();
    let db = PgPool::connect(&pg.url).await.unwrap();
    seeded(&db).await;

    let cases = [
        (" Winning words ", CHAT, OWNER, "user", true, Some("02")),
        ("current words", CHAT, OWNER, "user", true, None),
        ("current words", CHAT, OWNER, "user", false, Some("01")),
        ("legacy current", CHAT, OWNER, "user", false, Some("07")),
        ("fifth eligible", CHAT, OWNER, "user", false, Some("09")),
        ("sixth eligible", CHAT, OWNER, "user", false, None),
        ("legacy cleared", CLEARED, OWNER, "user", true, None),
        ("private words", CHAT, OWNER, "user", false, None),
        ("scheduled words", CHAT, OWNER, "user", false, None),
        ("assistant words", CHAT, OWNER, "user", false, None),
        ("stale generation", CHAT, OWNER, "user", false, None),
        ("winning words", CHAT, OTHER, "user", false, None),
        ("winning words", CHAT, OWNER, "schedule", false, None),
        ("within window", AGED, OWNER, "user", false, Some("12")),
        ("outside window", AGED, OWNER, "user", false, None),
    ];
    for (quote, session, user, trigger, this_turn, expected) in cases {
        let basis = json!({"source": "owner_message", "quote": quote});
        let result =
            verify_companion_basis(&db, &basis, session, user, trigger, None, this_turn).await;
        if let Some(suffix) = expected {
            let record = result.unwrap();
            assert_eq!(record.source, "owner_message");
            assert_eq!(record.quote, quote.trim());
            assert_eq!(
                record.message_id.unwrap(),
                format!("00000000-0000-4000-8000-0000000000{suffix}")
            );
        } else {
            assert!(
                matches!(result, Err(BasisError::Refused(_))),
                "{quote}: {result:?}"
            );
        }
    }

    // Sample the database-backed check after warm-up without a timing assertion.
    let basis = json!({"source": "owner_message", "quote": "winning words"});
    let start = std::time::Instant::now();
    for _ in 0..32 {
        verify_companion_basis(&db, &basis, CHAT, OWNER, "user", None, true)
            .await
            .unwrap();
    }
    eprintln!("32 warm current-turn basis checks: {:?}", start.elapsed());
    db.close().await;
    assert!(matches!(
        verify_companion_basis(&db, &basis, CHAT, OWNER, "user", None, true).await,
        Err(BasisError::Db(sqlx::Error::PoolClosed))
    ));
}
