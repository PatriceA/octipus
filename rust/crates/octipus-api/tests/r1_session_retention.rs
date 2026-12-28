//! R1 QA: the cron owner's hourly session cleanup (`maybeCleanupSessions`,
//! src/core/cron-runner.ts:138). Mirrors Node's
//! src/db/repositories/session-retention.test.ts: idle unpinned sessions past
//! `sessions.retentionDays` go with their messages; pinned, recent, busy
//! (running agent), monitor-waiting and channel-work sessions stay; the
//! webchat auto-archive completes idle webchat chats and leaves pinned ones.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::common;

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
    Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )))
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

    // A snooze counts as activity until it ends.
    let snoozed = session(&pool, "telegram", 30, false).await;
    let web_snoozed = session(&pool, "webchat", 10, false).await;
    let woke_long_ago = session(&pool, "telegram", 30, false).await;
    exec(&pool, &format!(
        "ALTER TABLE sessions DISABLE TRIGGER update_sessions_updated_at;
         UPDATE sessions SET snoozed_until = now() + interval '1 day' WHERE id IN ('{snoozed}', '{web_snoozed}');
         UPDATE sessions SET snoozed_until = now() - interval '20 days' WHERE id = '{woke_long_ago}';
         ALTER TABLE sessions ENABLE TRIGGER update_sessions_updated_at"
    )).await;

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
    assert!(
        status(&pool, &snoozed).await.is_some(),
        "a snoozed session stays"
    );
    assert_eq!(status(&pool, &web_snoozed).await.as_deref(), Some("active"));
    assert_eq!(status(&pool, &woke_long_ago).await, None);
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

async fn seed_user(pool: &PgPool) {
    exec(
        pool,
        &format!("INSERT INTO users (id, username) VALUES ('{USER}', 'ret')"),
    )
    .await;
}

async fn count(pool: &PgPool, sql: &str, id: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Review of 761089f1: an unreadable or invalid retention policy deletes
/// nothing instead of falling back to 14 days; the webchat archive still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_fails_closed_on_unreadable_or_invalid_policy() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed_user(&pool).await;
    let old = session(&pool, "telegram", 400, false).await;
    let web = session(&pool, "webchat", 10, false).await;

    // Invalid stored values (Node's schema: integer 0..=3650).
    for bad in ["1.5", "abc", "-3", "4000"] {
        exec(&pool, &format!(
            "INSERT INTO settings (key, value, value_type, category) VALUES ('sessions.retentionDays', '{bad}', 'number', 'sessions')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value"
        )).await;
        let (_, deleted) = cron::cleanup_sessions(&state(&pool), chrono::Utc::now())
            .await
            .unwrap();
        assert_eq!(deleted, 0, "{bad} must not delete");
        assert!(status(&pool, &old).await.is_some(), "{bad}");
    }
    assert_eq!(status(&pool, &web).await.as_deref(), Some("completed"));

    // Settings unreadable: the snapshot never loads.
    exec(&pool, "ALTER TABLE settings RENAME TO settings_unreadable").await;
    let (_, deleted) = cron::cleanup_sessions(&state(&pool), chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(deleted, 0);
    assert!(status(&pool, &old).await.is_some());
}

/// QA of fbf688b2: a settings snapshot loaded before an outage must not
/// authorise deletion during it; the policy is read when deleting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_fails_closed_on_a_settings_outage_after_a_warm_snapshot() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed_user(&pool).await;
    let st = state(&pool);
    let first = session(&pool, "telegram", 400, false).await;
    // Warm: the first sweep reads a valid policy (default 14) and deletes.
    let (_, deleted) = cron::cleanup_sessions(&st, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    assert!(status(&pool, &first).await.is_none());

    exec(&pool, "ALTER TABLE settings RENAME TO settings_unreadable").await;
    let old = session(&pool, "telegram", 400, false).await;
    let (_, deleted) = cron::cleanup_sessions(&st, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(
        deleted, 0,
        "a warm snapshot must not delete during an outage"
    );
    assert!(status(&pool, &old).await.is_some());
}

/// A policy update committed after candidate selection must stop the sweep.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_stops_when_the_policy_changes_after_candidate_selection() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed_user(&pool).await;
    let st = state(&pool);
    let now = chrono::Utc::now();
    let first = session(&pool, "telegram", 40, false).await;
    let second = session(&pool, "telegram", 30, false).await;

    let mut policy_update = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1::uuid FOR UPDATE")
        .bind(&first)
        .execute(&mut *policy_update)
        .await
        .unwrap();
    let sweep = tokio::spawn({
        let st = Arc::clone(&st);
        async move { cron::cleanup_sessions(&st, now).await }
    });
    wait_for_session_recheck(&pool).await;
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category)
         VALUES ('sessions.retentionDays', '0', 'number', 'sessions')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .execute(&mut *policy_update)
    .await
    .unwrap();
    policy_update.commit().await.unwrap();

    assert_eq!(sweep.await.unwrap().unwrap(), (0, 0));
    assert!(status(&pool, &first).await.is_some());
    assert!(status(&pool, &second).await.is_some());
    assert_eq!(cron::cleanup_sessions(&st, now).await.unwrap(), (0, 0));

    exec(
        &pool,
        "DELETE FROM settings WHERE key = 'sessions.retentionDays'",
    )
    .await;
    assert_eq!(cron::cleanup_sessions(&st, now).await.unwrap(), (0, 2));
    assert!(status(&pool, &first).await.is_none());
    assert!(status(&pool, &second).await.is_none());
}

/// Review of 3d76d617: a policy write after the sweep's final policy read
/// waits for the delete to commit, the first insertion of the policy row
/// included; it never lands between the read and the delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retention_holds_policy_writes_off_until_the_delete_commits() {
    use std::time::Duration;

    let (_pg, _url, pool) = common::start_pg().await;
    seed_user(&pool).await;
    let st = state(&pool);
    let id = session(&pool, "telegram", 30, false).await;
    exec(
        &pool,
        &format!("INSERT INTO messages (session_id, role, content) VALUES ('{id}', 'user', 'x')"),
    )
    .await;
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM settings WHERE key = 'sessions.retentionDays' AND $1 <> ''",
            &id
        )
        .await,
        0,
        "no policy row: the default 14 applies"
    );

    // Park the sweep after its final policy read: its message delete waits.
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM messages WHERE session_id = $1::uuid FOR UPDATE")
        .bind(&id)
        .execute(&mut *hold)
        .await
        .unwrap();
    let sweep = tokio::spawn({
        let st = Arc::clone(&st);
        async move { cron::cleanup_sessions(&st, chrono::Utc::now()).await }
    });
    wait_for_lock_wait(&pool, "%DELETE FROM messages%").await;

    let mut writer = tokio::spawn({
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO settings (key, value, value_type, category)
                 VALUES ('sessions.retentionDays', '0', 'number', 'sessions')",
            )
            .execute(&pool)
            .await
        }
    });
    tokio::select! {
        done = &mut writer => panic!("policy write landed between the read and the delete: {done:?}"),
        () = wait_for_lock_wait(&pool, "%INSERT INTO settings%") => {}
    }
    assert!(!sweep.is_finished());

    hold.rollback().await.unwrap();
    assert_eq!(sweep.await.unwrap().unwrap(), (0, 1));
    tokio::time::timeout(Duration::from_secs(10), writer)
        .await
        .expect("policy write still blocked after the delete committed")
        .unwrap()
        .unwrap();
    assert!(status(&pool, &id).await.is_none());
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM settings WHERE key = 'sessions.retentionDays' AND value = '0' AND $1 <> ''",
            &id
        )
        .await,
        1
    );
}

/// Waits until a backend running a query matching `like` waits on a lock.
async fn wait_for_lock_wait(pool: &PgPool, like: &str) {
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                   AND query LIKE $1)",
            )
            .bind(like)
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no backend waited on a lock for {like}"));
}

/// Review of 761089f1: a pin committed while the sweep waits on the session
/// row is honoured; the eligibility recheck and the delete share one lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_honours_a_pin_committed_during_the_sweep() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed_user(&pool).await;
    let st = state(&pool);
    // Load the policy before the row lock is taken.
    assert_eq!(
        cron::cleanup_sessions(&st, chrono::Utc::now())
            .await
            .unwrap(),
        (0, 0)
    );
    let id = session(&pool, "telegram", 30, false).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO messages (session_id, role, content) VALUES ('{id}', 'user', 'keep me')"
        ),
    )
    .await;

    let mut pin = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1::uuid FOR UPDATE")
        .bind(&id)
        .execute(&mut *pin)
        .await
        .unwrap();
    let sweep = tokio::spawn({
        let st = Arc::clone(&st);
        async move { cron::cleanup_sessions(&st, chrono::Utc::now()).await }
    });
    wait_for_session_recheck(&pool).await;
    sqlx::query("UPDATE sessions SET pinned = true WHERE id = $1::uuid")
        .bind(&id)
        .execute(&mut *pin)
        .await
        .unwrap();
    pin.commit().await.unwrap();

    assert_eq!(sweep.await.unwrap().unwrap(), (0, 0));
    assert!(status(&pool, &id).await.is_some(), "pinned session stays");
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM messages WHERE session_id = $1::uuid",
            &id
        )
        .await,
        1,
        "its messages stay"
    );
}

async fn wait_for_session_recheck(pool: &PgPool) {
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                   AND query LIKE '%FOR UPDATE OF s%')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("sweep never reached the session row lock");
}

/// Review of 761089f1: a failed session delete rolls back its related-record
/// cleanup; nothing is half-deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_rolls_back_children_when_the_session_delete_fails() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed_user(&pool).await;
    let id = session(&pool, "telegram", 30, false).await;
    exec(&pool, &format!(
        "INSERT INTO messages (session_id, role, content) VALUES ('{id}', 'user', 'keep me');
         INSERT INTO agents (id, session_id, user_id, status) VALUES ('agent-rb1', '{id}', '{USER}', 'completed');
         CREATE FUNCTION refuse_session_delete() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'session delete refused'; END $$;
         CREATE TRIGGER refuse_session_delete BEFORE DELETE ON sessions
           FOR EACH ROW WHEN (OLD.id = '{id}') EXECUTE FUNCTION refuse_session_delete();"
    )).await;

    let err = cron::cleanup_sessions(&state(&pool), chrono::Utc::now())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("session delete refused"), "{err}");
    assert!(status(&pool, &id).await.is_some());
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM messages WHERE session_id = $1::uuid",
            &id
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM agents WHERE session_id = $1::uuid",
            &id
        )
        .await,
        1
    );
}
