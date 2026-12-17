//! R1 QA: the cron owner's hourly session cleanup (`maybeCleanupSessions`,
//! src/core/cron-runner.ts:138). Mirrors Node's
//! src/db/repositories/session-retention.test.ts: idle unpinned sessions past
//! `sessions.retentionDays` go with their messages; pinned, recent, busy
//! (running agent), monitor-waiting and channel-work sessions stay; the
//! webchat auto-archive completes idle webchat chats and leaves pinned ones.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use octipus_api::pipeline::Native;
use octipus_api::{AppState, cron};
use sqlx::PgPool;

const USER: &str = "6a2f0e1a-3c43-4f7e-9d1b-1c4f6b2a9e02";

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// A session idle for `days` days, its id.
async fn session(pool: &PgPool, channel: &str, days: i32, pinned: bool) -> String {
    sqlx::query_scalar(
        "INSERT INTO sessions (user_id, channel_type, channel_id, pinned, updated_at)
         VALUES ($1::uuid, $2, gen_random_uuid()::text, $3, now() - make_interval(days => $4)) RETURNING id::text",
    )
    .bind(USER)
    .bind(channel)
    .bind(pinned)
    .bind(days)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn status(pool: &PgPool, id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT status::text FROM sessions WHERE id = $1::uuid")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

fn state(pool: &PgPool) -> Arc<AppState> {
    Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(
                pool.clone(),
                HashMap::from([(
                    "MASTER_KEY".to_owned(),
                    "test-only-master-key-0123456789abcdef".to_owned(),
                )]),
            )),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_cleanup_archives_and_deletes_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    exec(
        &pool,
        &format!("INSERT INTO users (id, username) VALUES ('{USER}', 'ret')"),
    )
    .await;
    let st = state(&pool);

    let stale = session(&pool, "telegram", 20, false).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO messages (session_id, role, content) VALUES ('{stale}', 'user', 'old')"
        ),
    )
    .await;
    let kept = session(&pool, "telegram", 20, true).await;
    let recent = session(&pool, "telegram", 3, false).await;
    let busy = session(&pool, "telegram", 30, false).await;
    exec(&pool, &format!(
        "INSERT INTO agents (id, session_id, user_id, status) VALUES ('agent-ret1', '{busy}', '{USER}', 'running')"
    )).await;
    let waiting = session(&pool, "telegram", 30, false).await;
    exec(&pool, &format!(
        "INSERT INTO monitors (user_id, session_id, role, name, continuation, source, interval_seconds, deadline)
         VALUES ('{USER}', '{waiting}', 'general', 'ci', 'resume', '{{}}', 60, now() + interval '1 day')"
    )).await;
    let working = session(&pool, "slack", 30, false).await;
    let finished = session(&pool, "slack", 30, false).await;
    exec(&pool, &format!(
        "INSERT INTO tasks (user_id, title, status, source, source_ref) VALUES
           ('{USER}', 'Draft the notes', 'in_progress', 'channel', '{{\"sessionId\":\"{working}\"}}'),
           ('{USER}', 'Done already', 'done', 'channel', '{{\"sessionId\":\"{finished}\"}}')"
    )).await;
    let web_idle = session(&pool, "webchat", 10, false).await;
    let web_pinned = session(&pool, "webchat", 10, true).await;

    // Wired into the cron owner's tick; retention default 14 days.
    cron::state_tick(&st).await;

    assert_eq!(status(&pool, &stale).await, None);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE session_id = $1::uuid")
        .bind(&stale)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "messages go with the session");
    for id in [&kept, &recent, &busy, &waiting, &working] {
        assert!(status(&pool, id).await.is_some(), "{id} must stay");
    }
    assert_eq!(
        status(&pool, &finished).await,
        None,
        "done channel work does not hold a session"
    );
    assert_eq!(status(&pool, &web_idle).await.as_deref(), Some("completed"));
    assert_eq!(status(&pool, &web_pinned).await.as_deref(), Some("active"));

    let newly_stale = session(&pool, "telegram", 20, false).await;
    cron::state_tick(&st).await;
    assert!(status(&pool, &newly_stale).await.is_some());

    // retentionDays = 0: never delete (a fresh state loads the setting).
    exec(&pool, "INSERT INTO settings (key, value, value_type, category) VALUES ('sessions.retentionDays', '0', 'number', 'sessions')").await;
    let old = session(&pool, "telegram", 400, false).await;
    let (_, deleted) = cron::cleanup_sessions(&state(&pool), chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(deleted, 0);
    assert!(status(&pool, &old).await.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_cleanup_honors_strict_cutoffs_and_batches_oldest_first() {
    let (_pg, _url, pool) = common::start_pg().await;
    exec(
        &pool,
        &format!("INSERT INTO users (id, username) VALUES ('{USER}', 'ret')"),
    )
    .await;
    let st = state(&pool);
    let now = chrono::DateTime::parse_from_rfc3339("2026-01-15T12:00:00Z")
        .unwrap()
        .to_utc();

    exec(
        &pool,
        &format!(
            "INSERT INTO sessions (user_id, channel_type, channel_id, updated_at) VALUES
              ('{USER}', 'webchat', 'archive-at', '2026-01-08 12:00:00+00'),
              ('{USER}', 'webchat', 'archive-before', '2026-01-08 11:59:59.999+00'),
              ('{USER}', 'telegram', 'delete-at', '2026-01-01 12:00:00+00'),
              ('{USER}', 'telegram', 'delete-before', '2026-01-01 11:59:59.999+00');
             INSERT INTO sessions (user_id, channel_type, channel_id, updated_at)
             SELECT '{USER}', 'telegram', 'older-' || n, '2025-12-01 12:00:00+00'::timestamptz
             FROM generate_series(1, 500) AS n"
        ),
    )
    .await;

    let started = std::time::Instant::now();
    assert_eq!(cron::cleanup_sessions(&st, now).await.unwrap(), (1, 500));
    eprintln!("500-session retention batch: {:?}", started.elapsed());
    let remaining: Vec<(String, String)> =
        sqlx::query_as("SELECT channel_id, status::text FROM sessions ORDER BY channel_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        remaining
            .iter()
            .map(|(channel, status)| (channel.as_str(), status.as_str()))
            .collect::<Vec<_>>(),
        [
            ("archive-at", "active"),
            ("archive-before", "completed"),
            ("delete-at", "active"),
            ("delete-before", "active"),
        ]
    );
    assert_eq!(cron::cleanup_sessions(&st, now).await.unwrap(), (0, 1));
    assert_eq!(cron::cleanup_sessions(&st, now).await.unwrap(), (0, 0));
}
