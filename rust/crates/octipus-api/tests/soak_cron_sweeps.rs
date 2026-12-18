//! Known issue #81: the retention sweeps of Node's `processCronTick`
//! (src/core/cron-runner.ts) that the Phase 6 soak found missing in Rust,
//! run through the cron owner's tick ([`cron::sweeps::tick`], called by
//! `cron::state_tick`). One test per sweep: Node's deletions or compression,
//! then the once-per-interval marker (`lastX = 0`: the first tick runs it,
//! the next waits the full interval). Each test runs in its own process
//! (nextest), so the in-memory markers start at 0 like Node's.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::HashMap;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{Duration as Days, Utc};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, cron};
use sqlx::PgPool;

const USER: &str = "6a2f0e1a-3c43-4f7e-9d1b-1c4f6b2a9e81";

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A native state over `pool` whose `workspace.rootPath` is `root`.
async fn setup(pool: &PgPool, root: &Path) -> Arc<AppState> {
    exec(
        pool,
        &format!("INSERT INTO users (id, username) VALUES ('{USER}', 'sweeps')"),
    )
    .await;
    Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(
                pool.clone(),
                HashMap::from([
                    (
                        "MASTER_KEY".to_owned(),
                        "test-only-master-key-0123456789abcdef".to_owned(),
                    ),
                    (
                        "WORKSPACE_PATH".to_owned(),
                        root.to_string_lossy().into_owned(),
                    ),
                ]),
            )),
    )
}

/// One tick at `now`; waits for the prunes it spawned.
async fn tick(st: &AppState, now: chrono::DateTime<Utc>) -> usize {
    let handles = cron::sweeps::tick(st, now).await;
    let n = handles.len();
    for h in handles {
        h.await.unwrap();
    }
    n
}

async fn embedding(pool: &PgPool, purpose: &str, content: &str, days: i32) {
    sqlx::query(
        "INSERT INTO embeddings (source_id, content, embedding, model, purpose, content_sha256, embedding_version, user_id, created_at)
         VALUES ('notes/' || gen_random_uuid(), $1, '[0.1,0.2,0.3]'::vector, 'test', $2, md5(random()::text), 'test/3', $3::uuid,
                 now() - make_interval(days => $4))",
    )
    .bind(content)
    .bind(purpose)
    .bind(USER)
    .bind(days)
    .execute(pool)
    .await
    .unwrap();
}

async fn contents(pool: &PgPool) -> Vec<String> {
    let mut all: Vec<String> = sqlx::query_scalar("SELECT content FROM embeddings")
        .fetch_all(pool)
        .await
        .unwrap();
    all.sort();
    all
}

const LONG: &str = "a knowledge entry long enough to pass the fifty character minimum";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn knowledge_cleanup_runs_weekly_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let st = setup(&pool, dir.path()).await;

    embedding(&pool, "ephemeral", &format!("old {LONG}"), 40).await;
    embedding(&pool, "ephemeral", &format!("recent {LONG}"), 3).await;
    embedding(&pool, "document", "tiny", 1).await;
    embedding(&pool, "document", "[short but bracketed]", 1).await;
    embedding(&pool, "document", &format!("doc {LONG}"), 400).await;

    let now = Utc::now();
    tick(&st, now).await;
    assert_eq!(
        contents(&pool).await,
        vec![
            "[short but bracketed]".to_owned(),
            format!("doc {LONG}"),
            format!("recent {LONG}"),
        ],
        "the seeded ephemeral policy (7 days) drops the old row, minContentLength 50 the short one"
    );
    let audit: (String, bool, i32, i32, i32, i32) = sqlx::query_as(
        "SELECT triggered_by, dry_run, max_age_days, min_content_length, total_removed, stale_agent_outputs
           FROM cleanup_audit_log",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit, ("scheduled".to_owned(), false, 30, 50, 2, 0));

    // Weekly: a tick within the week leaves a new short entry alone.
    embedding(&pool, "document", "tiny again", 1).await;
    tick(&st, now + Days::hours(1)).await;
    tick(&st, now + Days::days(7) - Days::milliseconds(1)).await;
    assert!(contents(&pool).await.contains(&"tiny again".to_owned()));
    assert_eq!(
        count(&pool, "SELECT count(*) FROM cleanup_audit_log").await,
        1
    );
    tick(&st, now + Days::days(7)).await;
    assert!(!contents(&pool).await.contains(&"tiny again".to_owned()));
    assert_eq!(
        count(&pool, "SELECT count(*) FROM cleanup_audit_log").await,
        2
    );
}

async fn agent(pool: &PgPool, id: &str, status: &str, completed_days: Option<i32>) {
    sqlx::query(
        "INSERT INTO agents (id, session_id, user_id, status, completed_at)
         VALUES ($1, gen_random_uuid(), $2, $3::agent_status, now() - make_interval(days => $4));
        ",
    )
    .bind(id)
    .bind(USER)
    .bind(status)
    .bind(completed_days.unwrap_or(0))
    .execute(pool)
    .await
    .unwrap();
    if completed_days.is_none() {
        sqlx::query("UPDATE agents SET completed_at = NULL WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO agent_events (agent_id, session_id, type) VALUES ($1, 's', 'thought')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn agent_ids(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT id FROM agents ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_history_cleanup_runs_weekly_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let st = setup(&pool, dir.path()).await;

    agent(&pool, "a-old", "completed", Some(20)).await;
    agent(&pool, "a-old-failed", "failed", Some(15)).await;
    agent(&pool, "b-recent", "completed", Some(5)).await;
    agent(&pool, "c-running", "running", None).await;

    let now = Utc::now();
    tick(&st, now).await;
    assert_eq!(
        agent_ids(&pool).await,
        ["b-recent", "c-running"],
        "14-day default"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM agent_events WHERE agent_id LIKE 'a-%'"
        )
        .await,
        0,
        "the removed agents' events go too"
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM agent_events").await, 2);

    // The operator's `agent_history` window; read on the next weekly run only.
    exec(
        &pool,
        "INSERT INTO retention_policies (purpose, max_age_days) VALUES ('agent_history', 3)",
    )
    .await;
    tick(&st, now + Days::days(6)).await;
    assert_eq!(agent_ids(&pool).await, ["b-recent", "c-running"]);
    // 7 days on, b-recent finished 12 days before: past 3, inside 14.
    tick(&st, now + Days::days(7)).await;
    assert_eq!(agent_ids(&pool).await, ["c-running"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trajectory_compress_runs_daily_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let st = setup(&pool, dir.path()).await;
    let traj = dir.path().join("trajectories");
    std::fs::create_dir_all(&traj).unwrap();
    let file = |d: chrono::DateTime<Utc>| traj.join(format!("{}.jsonl", d.format("%Y-%m-%d")));

    let now = Utc::now();
    let yesterday = file(now - Days::days(1));
    std::fs::write(&yesterday, "{\"id\":1}\n").unwrap();
    std::fs::write(file(now), "{\"id\":2}\n").unwrap();
    tick(&st, now).await;
    assert!(!yesterday.exists(), "the source goes");
    let mut gz = yesterday.clone().into_os_string();
    gz.push(".gz");
    let mut text = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&gz).unwrap())
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "{\"id\":1}\n");
    assert!(file(now).exists(), "today's file is still being written");

    // Daily: today's file is yesterday's a day on, not an hour on.
    tick(&st, now + Days::hours(23)).await;
    assert!(file(now).exists());
    tick(&st, now + Days::days(1)).await;
    assert!(!file(now).exists());

    // Idempotent: a leftover source beside its .gz is removed, no file is a no-op.
    std::fs::write(&yesterday, "again").unwrap();
    assert_eq!(
        cron::sweeps::compress_trajectory_for_date(now - Days::days(1), dir.path()).unwrap(),
        cron::sweeps::Compressed::AlreadyCompressed
    );
    assert!(!yesterday.exists());
    assert_eq!(
        cron::sweeps::compress_trajectory_for_date(now - Days::days(30), dir.path()).unwrap(),
        cron::sweeps::Compressed::NoFile
    );
}

async fn seed_logs(pool: &PgPool, days: i32, tag: &str) {
    exec(
        pool,
        &format!(
            "INSERT INTO audit_log (action, created_at, details) VALUES
               ('api_request', now() - interval '{days} days', '{{\"t\":\"{tag}-api\"}}'),
               ('login', now() - interval '{days} days', '{{\"t\":\"{tag}-login\"}}');
             INSERT INTO hook_executions (source, status, trigger_type, action_type, created_at)
               VALUES ('hook', 'success', 'schedule', '{tag}', now() - interval '{days} days');
             INSERT INTO notifications (user_id, type, title, read, created_at) VALUES
               ('{USER}', 'x', '{tag}-read', true, now() - interval '{days} days'),
               ('{USER}', 'x', '{tag}-unread', false, now() - interval '{days} days');
             INSERT INTO permission_requests (user_id, agent_id, skill_id, action, context, status, created_at) VALUES
               ('{USER}', '{tag}-settled', 't', 'a', '{{}}', 'approved', now() - interval '{days} days'),
               ('{USER}', '{tag}-pending', 't', 'a', '{{}}', 'pending', now() - interval '{days} days');
             INSERT INTO context_turns (user_id, session_id, event, created_at)
               VALUES ('{USER}', '{tag}', 'turn_start', now() - interval '{days} days');"
        ),
    )
    .await;
}

async fn log_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT details->>'t' FROM audit_log
         UNION ALL SELECT 'hook-' || action_type FROM hook_executions
         UNION ALL SELECT title FROM notifications
         UNION ALL SELECT agent_id FROM permission_requests
         UNION ALL SELECT 'turn-' || session_id FROM context_turns ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A model-ready cache copy `name` in `files`, last modified `days` ago.
fn cache_file(files: &Path, name: &str, days: u64) -> std::path::PathBuf {
    let cache = files.join(".octipus/media/cache");
    std::fs::create_dir_all(&cache).unwrap();
    let path = cache.join(name);
    let f = std::fs::File::create(&path).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
        .unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_and_media_cache_prune_runs_daily_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let st = setup(&pool, dir.path()).await;

    seed_logs(&pool, 100, "old").await;
    seed_logs(&pool, 10, "new").await;
    let personal = dir.path().join("users/u1/workspaces/w1/files");
    let space = dir.path().join("spaces/s1/files");
    let hash = |c: char| c.to_string().repeat(64);
    let old_png = cache_file(&personal, &format!("{}.png", hash('a')), 40);
    let new_png = cache_file(&personal, &format!("{}.png", hash('b')), 5);
    let foreign = cache_file(&personal, "notes.png", 40);
    let old_jpg = cache_file(&space, &format!("{}.jpg", hash('c')), 31);
    // A cache reached through a link is skipped (an agent may write links).
    let elsewhere = dir.path().join("elsewhere");
    let linked = cache_file(&elsewhere, &format!("{}.png", hash('d')), 40);
    let linked_ws = dir.path().join("users/u1/workspaces/w2/files");
    std::fs::create_dir_all(&linked_ws).unwrap();
    std::os::unix::fs::symlink(elsewhere.join(".octipus"), linked_ws.join(".octipus")).unwrap();

    let now = Utc::now();
    assert_eq!(tick(&st, now).await, 2, "log and media prunes start");
    assert_eq!(
        log_rows(&pool).await,
        [
            "hook-new",
            "new-api",
            "new-login",
            "new-pending",
            "new-read",
            "new-settled",
            "new-unread",
            "old-login",
            "old-pending",
            "old-unread",
            "turn-new",
        ],
        "90 days: api_request audit, hook runs, read notifications, settled requests, context turns"
    );
    assert!(!old_png.exists() && !old_jpg.exists());
    assert!(new_png.exists() && foreign.exists() && linked.exists());

    // Daily: nothing starts an hour on, a day on it runs again.
    seed_logs(&pool, 100, "late").await;
    assert_eq!(tick(&st, now + Days::hours(1)).await, 0);
    assert!(log_rows(&pool).await.contains(&"late-api".to_owned()));
    assert_eq!(tick(&st, now + Days::days(1)).await, 2);
    assert!(!log_rows(&pool).await.contains(&"late-api".to_owned()));

    // `log_history` with NULL max_age_days turns pruning off; a value sets it.
    exec(
        &pool,
        "INSERT INTO retention_policies (purpose, max_age_days) VALUES ('log_history', NULL)",
    )
    .await;
    assert_eq!(
        cron::sweeps::prune_log_tables(&pool, now, 5000, 200)
            .await
            .unwrap(),
        None
    );
    exec(
        &pool,
        "UPDATE retention_policies SET max_age_days = 5 WHERE purpose = 'log_history'",
    )
    .await;
    let removed = cron::sweeps::prune_log_tables(&pool, now, 1, 200)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        removed,
        [
            ("audit_log.api_request", 1),
            ("hook_executions", 1),
            ("notifications.read", 1),
            ("permission_requests.settled", 1),
            ("context_turns", 1),
        ],
        "batches of 1 go on until the target is drained"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_background_jobs_are_pruned_once_like_node_boot() {
    let (_pg, _url, pool) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let st = setup(&pool, dir.path()).await;
    let job = |title: &str, status: &str, finished_days: Option<i32>| {
        format!(
            "INSERT INTO background_jobs (kind, status, user_id, title, finished_at) VALUES ('learning', '{status}', '{USER}', '{title}', {})",
            finished_days.map_or("NULL".to_owned(), |d| format!(
                "now() - interval '{d} days'"
            ))
        )
    };
    for (title, status, days) in [
        ("done-old", "done", Some(40)),
        ("error-old", "error", Some(31)),
        ("interrupted-old", "interrupted", Some(60)),
        ("cancelled-old", "cancelled", Some(45)),
        ("done-new", "done", Some(10)),
        ("queued", "queued", None),
        ("running", "running", None),
    ] {
        exec(&pool, &job(title, status, days)).await;
    }
    let titles = || async {
        sqlx::query_scalar::<_, String>("SELECT title FROM background_jobs ORDER BY title")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    let now = Utc::now();
    tick(&st, now).await;
    assert_eq!(titles().await, ["done-new", "queued", "running"]);
    // Once per process, as Node's boot runs it.
    exec(&pool, &job("done-late", "done", Some(40))).await;
    tick(&st, now + Days::days(31)).await;
    assert!(titles().await.contains(&"done-late".to_owned()));
}
