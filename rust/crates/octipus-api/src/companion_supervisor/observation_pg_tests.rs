//! The wake receipt on a real Postgres (Docker, label `octipus-rust-test=1`):
//! a claim consumes its events, and a turn refused before it starts hands
//! them back instead of losing them.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use sqlx::PgPool;

use super::{Claimed, check_start, claim, settle_error, tick};

const OWNER: &str = "a0a0a0a0-0000-4000-8000-000000000001";
const WS: &str = "a0a0a0a0-0000-4000-8000-000000000002";
const SESSION: &str = "a0a0a0a0-0000-4000-8000-000000000003";
const SETTINGS: &str = "a0a0a0a0-0000-4000-8000-000000000004";

async fn setup(db: &PgPool) -> Claimed {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{OWNER}', 'owner', '{{}}');
           INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind)
             VALUES ('{WS}', '{OWNER}', '{OWNER}', 'default', 'Default', 'default', true, 'personal');
           INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
             VALUES ('{SESSION}', '{OWNER}', '{WS}', 'web', 'companion');
           INSERT INTO companion_settings (id, user_id, workspace_id, enabled, autonomy, supervisor_session_id, revision)
             VALUES ('{SETTINGS}', '{OWNER}', '{WS}', true, 'coordinate', '{SESSION}', 3);
           INSERT INTO companion_goals (user_id, workspace_id, request_key, title, request, outcome, acceptance_criteria, state)
             VALUES ('{OWNER}', '{WS}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'queued');"
    )))
    .execute(db)
    .await
    .unwrap();
    claim(db, SETTINGS)
        .await
        .unwrap()
        .expect("a goal event wakes the supervisor")
}

async fn state_of(db: &PgPool, c: &Claimed) -> (String, Option<String>, i32) {
    let wake: String = sqlx::query_scalar("SELECT status FROM companion_wakes WHERE id = $1::uuid")
        .bind(&c.wake_id)
        .fetch_one(db)
        .await
        .unwrap();
    let consumed: Option<String> = sqlx::query_scalar(
        "SELECT consumed_at::text FROM companion_events WHERE seq = ANY($1) LIMIT 1",
    )
    .bind(&c.event_seqs)
    .fetch_optional(db)
    .await
    .unwrap()
    .flatten();
    let reconciled: i32 = sqlx::query_scalar(
        "SELECT reconciled_revision FROM companion_settings WHERE id = $1::uuid",
    )
    .bind(SETTINGS)
    .fetch_one(db)
    .await
    .unwrap();
    (wake, consumed, reconciled)
}

#[tokio::test]
async fn a_claim_consumes_events_and_reserves_the_cap() {
    let (_pg, _url, db) = common::start_pg().await;
    let c = setup(&db).await;
    // The goal's own event, and the reconcile of settings never reconciled.
    assert_eq!((c.cap, c.revision, c.changes.len()), (1_000_000, 3, 2));
    assert_eq!(
        (c.changes[0].kind.as_str(), c.changes[1].kind.as_str()),
        ("goal", "reconcile")
    );
    let (wake, consumed, reconciled) = state_of(&db, &c).await;
    assert_eq!((wake.as_str(), reconciled), ("running", 3));
    assert!(consumed.is_some());
    // One wake per settings row: nothing is claimed while it runs.
    assert!(claim(&db, SETTINGS).await.unwrap().is_none());
    check_start(&db, &c).await.unwrap();
}

#[tokio::test]
async fn a_stale_revision_before_start_hands_the_events_back() {
    let (_pg, _url, db) = common::start_pg().await;
    let c = setup(&db).await;
    sqlx::query("UPDATE companion_settings SET revision = 4 WHERE id = $1::uuid")
        .bind(SETTINGS)
        .execute(&db)
        .await
        .unwrap();
    let why = check_start(&db, &c).await.unwrap_err();
    assert!(why.contains("reconfigured"), "{why}");
    settle_error(&db, &c, false, &why).await.unwrap();
    let (wake, consumed, reconciled) = state_of(&db, &c).await;
    assert_eq!(wake, "failed");
    assert_eq!(consumed, None, "the events are retried");
    // The settings moved on: its revision is ahead of what was reconciled.
    assert!(reconciled < 4);
    assert!(
        claim(&db, SETTINGS).await.unwrap().is_some(),
        "the next sweep claims the batch again"
    );
}

#[tokio::test]
async fn a_cleared_session_before_start_forces_a_full_reconcile() {
    let (_pg, _url, db) = common::start_pg().await;
    let c = setup(&db).await;
    sqlx::query("UPDATE sessions SET context = jsonb_build_object('clearedAt', 'later') WHERE id = $1::uuid")
        .bind(SESSION)
        .execute(&db)
        .await
        .unwrap();
    let why = check_start(&db, &c).await.unwrap_err();
    settle_error(&db, &c, false, &why).await.unwrap();
    let (wake, consumed, reconciled) = state_of(&db, &c).await;
    assert_eq!((wake.as_str(), consumed, reconciled), ("failed", None, -1));
}

#[tokio::test]
async fn a_failure_after_start_is_unknown_and_never_replayed() {
    let (_pg, _url, db) = common::start_pg().await;
    let c = setup(&db).await;
    check_start(&db, &c).await.unwrap();
    settle_error(&db, &c, true, "boom").await.unwrap();
    let (wake, consumed, reconciled) = state_of(&db, &c).await;
    assert_eq!((wake.as_str(), reconciled), ("unknown", 3));
    assert!(consumed.is_some());
    assert!(
        claim(&db, SETTINGS).await.unwrap().is_none(),
        "an unknown wake blocks the next one"
    );
}

#[tokio::test]
async fn the_tick_runs_clean_without_an_agent_host() {
    let (_pg, _url, db) = common::start_pg().await;
    let c = setup(&db).await;
    sqlx::query("UPDATE companion_wakes SET status = 'failed' WHERE id = $1::uuid")
        .bind(&c.wake_id)
        .execute(&db)
        .await
        .unwrap();
    let native = crate::pipeline::Native::new(
        db.clone(),
        [("MASTER_KEY".to_owned(), "k".to_owned())].into(),
    );
    let state = std::sync::Arc::new(
        crate::AppState::new(None, None)
            .unwrap()
            .with_native(native),
    );
    tick(&state).await.unwrap();
    // Nothing new to look at: the sweep claimed nothing.
    assert!(claim(&db, SETTINGS).await.unwrap().is_none());
}
