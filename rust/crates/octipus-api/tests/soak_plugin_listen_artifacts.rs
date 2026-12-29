//! Known issue #81 (D14): the background work Node's cron tick and task
//! queue do that Rust did not: plugin schedules, the daily plugin update
//! check and the revocation catch-up (src/plugins/packages/), the listen
//! gate of rooms (src/channels/group-listen.ts, src/core/rooms/listen.ts),
//! and the `tasks:queue` types `artifact:cleanup`, `artifact:refresh` and
//! `artifact:agent-refresh` (src/core/artifacts/). Each runs here against a
//! throwaway Postgres (removed on drop) with Node's markers and rows. The
//! plugin tool and the model are local fakes; nothing reaches the network.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::type_complexity
)]

use crate::common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use octipus_api::pipeline::Native;
use octipus_api::plugin_ticks::{self, ToolCall};
use octipus_api::task_queue::{self, Consumer, ScheduleOptions};
use octipus_api::{AppState, listen_tick};
use octipus_core::config::Env;
use serde_json::{Value, json};
use sqlx::PgPool;

const ADMIN: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const CAROL: &str = "33333333-3333-4333-8333-333333333333";
const SPACE: &str = "44444444-4444-4444-8444-444444444444";
const ROOM: &str = "55555555-5555-4555-8555-555555555555";
const WS: &str = "66666666-6666-4666-8666-666666666666";

async fn seed(pool: &PgPool, extra: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ADMIN}', 'admin', true), ('{BOB}', 'bob', false), ('{CAROL}', 'carol', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS}', '{ADMIN}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"artifacts\",\"channels\"]', 'json', 'modules');
         {extra}"
    )))
    .execute(pool)
    .await
    .unwrap();
}

fn state(pool: &PgPool) -> Arc<AppState> {
    Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default())),
    )
}

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().to_utc()
}

async fn runs(pool: &PgPool, pkg: &str) -> Value {
    let raw: Option<String> = octipus_db::kv::get(pool, &format!("plugin-contrib-runs:{pkg}"))
        .await
        .unwrap();
    raw.map_or(Value::Null, |r| serde_json::from_str(&r).unwrap())
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_due_plugin_schedule_fires_once_as_the_installing_admin() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool, "").await;
    let calls: Arc<Mutex<Vec<(String, String, Value, String)>>> = Arc::default();
    let rec = Arc::clone(&calls);
    let call: ToolCall = Arc::new(move |pkg, tool, input, actor| {
        let rec = Arc::clone(&rec);
        Box::pin(async move {
            rec.lock().unwrap().push((pkg, tool.clone(), input, actor));
            Ok(if tool == "broken" {
                json!({ "isError": true, "content": [{ "type": "text", "text": "upstream said no" }] })
            } else {
                json!({ "content": [{ "type": "text", "text": "synced" }] })
            })
        })
    });
    let _sync = plugin_ticks::bind_schedule(
        "acme",
        &json!({ "id": "sync", "cron": "*/5 * * * *", "tool": "sync", "input": { "full": true } }),
        Some(ADMIN),
    );
    let gone = plugin_ticks::bind_schedule(
        "acme",
        &json!({ "id": "orphan", "cron": "*/5 * * * *", "tool": "sync" }),
        None,
    );
    let _demoted = plugin_ticks::bind_schedule(
        "other",
        &json!({ "id": "nightly", "cron": "0 3 * * *", "tool": "broken" }),
        Some(BOB),
    );
    let _broken = plugin_ticks::bind_schedule(
        "third",
        &json!({ "id": "hourly", "cron": "0 * * * *", "tool": "broken" }),
        Some(ADMIN),
    );

    // 10:04 is due for nothing; the first tick starts its window at its own minute.
    plugin_ticks::reset_schedule_clock();
    assert!(
        plugin_ticks::run_due_plugin_schedules_with(&pool, at("2026-12-18T10:04:00Z"), &call)
            .await
            .is_empty()
    );
    // 10:05: `acme/sync` and `acme/orphan` are due.
    let started =
        plugin_ticks::run_due_plugin_schedules_with(&pool, at("2026-12-18T10:05:10Z"), &call).await;
    assert_eq!(started.len(), 2);
    for h in started {
        h.await.unwrap();
    }
    // The same minute again (a second tick, or another instance): claimed once.
    assert!(
        plugin_ticks::run_due_plugin_schedules_with(&pool, at("2026-12-18T10:05:40Z"), &call)
            .await
            .is_empty()
    );
    plugin_ticks::reset_schedule_clock();
    assert!(
        plugin_ticks::run_due_plugin_schedules_with(&pool, at("2026-12-18T10:05:50Z"), &call)
            .await
            .is_empty()
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [(
            "acme".to_owned(),
            "sync".to_owned(),
            json!({ "full": true }),
            ADMIN.to_owned()
        )]
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM kv_store WHERE key LIKE 'plugin-schedule:acme:sync:2026-12-18T10:05:00.000Z'").await,
        1
    );
    let acme = runs(&pool, "acme").await;
    assert_eq!(acme["schedule:sync"]["ok"], json!(true));
    assert_eq!(acme["schedule:sync"]["error"], Value::Null);
    assert_eq!(acme["schedule:orphan"]["ok"], json!(false));
    assert_eq!(
        acme["schedule:orphan"]["error"],
        json!(
            "Not run: the admin who installed the package no longer exists; reinstall or upgrade it as an admin"
        )
    );

    // An unbound schedule never runs; a late tick catches up at most 5 minutes.
    gone();
    plugin_ticks::reset_schedule_clock();
    assert!(
        plugin_ticks::run_due_plugin_schedules_with(&pool, at("2026-12-18T02:51:00Z"), &call)
            .await
            .is_empty()
    );
    let late =
        plugin_ticks::run_due_plugin_schedules_with(&pool, at("2026-12-18T03:02:00Z"), &call).await;
    // 02:58-03:02 cover 03:00 (not 02:55). All three due entries spawn
    // tasks, but `other/nightly` is refused before calling its tool.
    assert_eq!(late.len(), 3);
    for h in late {
        h.await.unwrap();
    }
    assert_eq!(
        runs(&pool, "other").await["schedule:nightly"]["error"],
        json!(
            "Not run: the admin who installed the package is no longer an active admin; reinstall or upgrade it as an admin"
        )
    );
    let third = runs(&pool, "third").await;
    assert_eq!(third["schedule:hourly"]["ok"], json!(false));
    assert_eq!(third["schedule:hourly"]["error"], json!("upstream said no"));
    let mut tools: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| format!("{}/{}", c.0, c.1))
        .collect();
    tools.sort();
    assert_eq!(
        tools,
        ["acme/sync", "acme/sync", "third/broken"],
        "the demoted installer's schedule called nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_update_check_and_revocation_tick_keep_nodes_markers() {
    let (_pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    seed(
        &pool,
        &format!(
            "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.rootPath', '{}', 'string', 'workspace');",
            root.path().display()
        ),
    )
    .await;
    let s = state(&pool);
    plugin_ticks::reset_update_check();
    let t0 = at("2026-12-18T10:00:00Z");

    // Daily per process: runs, then not again for 24 h.
    assert!(plugin_ticks::maybe_run_update_check(&s, t0).await);
    assert!(!plugin_ticks::maybe_run_update_check(&s, t0 + chrono::Duration::hours(23)).await);
    assert!(plugin_ticks::maybe_run_update_check(&s, t0 + chrono::Duration::hours(24)).await);

    // Once per name and version across instances (`plugin_update_notices`).
    let update = json!({ "name": "acme", "installed": "1.0.0", "latest": "1.1.0", "registry": "marketplace",
        "diff": { "widened": true, "changes": [{ "change": "added", "text": "network: api.acme.test", "widens": true }] } });
    assert_eq!(
        plugin_ticks::notify_updates(&pool, std::slice::from_ref(&update))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        plugin_ticks::notify_updates(&pool, std::slice::from_ref(&update))
            .await
            .unwrap(),
        0
    );
    let (title, body): (String, String) = sqlx::query_as(
        "SELECT title, body FROM notifications WHERE type = 'plugin_update' AND user_id = $1::uuid",
    )
    .bind(ADMIN)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(title, "Plugin update: acme 1.1.0");
    assert_eq!(
        body,
        "acme 1.1.0 is available from the Octipus marketplace (installed: 1.0.0). Permissions: added network: api.acme.test. Upgrades are never automatic."
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM notifications WHERE type = 'plugin_update'"
        )
        .await,
        1,
        "admins only"
    );

    // The marketplace's last index is 10 days old: hourly freshness, one notice per file and date.
    sqlx::query(
        "INSERT INTO plugin_registry_state (registry_url, last_generated_at, last_index_sha256, last_signed_by)
         VALUES ($1, now() - interval '10 days', 'x', 'root')",
    )
    .bind(octipus_plugins::marketplace::MARKETPLACE_URL)
    .execute(&pool)
    .await
    .unwrap();
    let now = Utc::now();
    assert!(plugin_ticks::maybe_run_revocation_tick(&s, now).await);
    assert!(
        !plugin_ticks::maybe_run_revocation_tick(&s, now + chrono::Duration::minutes(59)).await
    );
    assert!(plugin_ticks::maybe_run_revocation_tick(&s, now + chrono::Duration::minutes(60)).await);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM plugin_update_notices WHERE name = 'marketplace:stale:index'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM notifications WHERE type = 'plugin_marketplace_stale'"
        )
        .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listen_room_offers_help_once_for_an_unanswered_question() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, slug, name, files_dir, kind, sponsor_user_id) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared', '{ADMIN}');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ADMIN}', 'owner'), ('{SPACE}', '{BOB}', 'editor');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, room_visibility, title)
               VALUES ('{ROOM}', '{ADMIN}', '{SPACE}', 'room', '{ROOM}', 'room', 'space', 'Ops');
             INSERT INTO room_modes (session_id, mode) VALUES ('{ROOM}', 'listen');
             INSERT INTO messages (session_id, role, content, author_user_id, created_at)
               VALUES ('{ROOM}', 'user', 'hi all', '{BOB}', now() - interval '40 minutes'),
                      ('{ROOM}', 'user', 'Does anyone know why the staging DB is slow?', '{BOB}', now() - interval '15 minutes');"
        ),
    )
    .await;
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let rec = Arc::clone(&seen);
    let deps = listen_tick::RoomDeps {
        state: state(&pool),
        complete: Some(Arc::new(move |system, user| {
            rec.lock().unwrap().push((system, user));
            Some("I could look into why the staging DB is slow.".into())
        })),
    };
    let out = listen_tick::run_room_listen_tick_with(&deps, Utc::now()).await;
    assert_eq!(out, vec![(ROOM.to_owned(), listen_tick::Outcome::Posted)]);
    let (content, meta): (String, String) = sqlx::query_as(
        "SELECT content, metadata::text FROM messages WHERE session_id = $1::uuid AND role = 'assistant'",
    )
    .bind(ROOM)
    .fetch_one(&pool)
    .await
    .unwrap();
    let meta: Value = serde_json::from_str(&meta).unwrap();
    assert_eq!(
        content,
        "I could look into why the staging DB is slow. Mention @octipus to hand it to me."
    );
    assert_eq!(meta["unprompted"], json!(true));
    let question: String = sqlx::query_scalar(
        "SELECT id::text FROM messages WHERE session_id = $1::uuid AND content LIKE 'Does anyone%'",
    )
    .bind(ROOM)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(meta["replyTo"], json!(question));
    let (count_today, probed): (i32, Option<String>) = sqlx::query_as(
        "SELECT unprompted_count::int4, last_probed_message_id::text FROM room_modes WHERE session_id = $1::uuid",
    )
    .bind(ROOM)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (count_today, probed.as_deref()),
        (1, Some(question.as_str()))
    );
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0]
                .0
                .starts_with("You are Octipus, an assistant in a team's shared room.")
        );
        assert!(
            seen[0]
                .1
                .contains("Does anyone know why the staging DB is slow?")
        );
        assert!(seen[0].1.contains("member \"bob\""), "{}", seen[0].1);
    }
    // The agent spoke last: the next tick finds nothing to probe and pays nothing.
    assert_eq!(
        listen_tick::run_room_listen_tick_with(&deps, Utc::now()).await,
        vec![(ROOM.to_owned(), listen_tick::Outcome::Capped)]
    );
    sqlx::query("UPDATE room_modes SET last_unprompted_at = NULL WHERE session_id = $1::uuid")
        .bind(ROOM)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        listen_tick::run_room_listen_tick_with(&deps, Utc::now()).await,
        vec![(ROOM.to_owned(), listen_tick::Outcome::NoCandidate)]
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// Runs the queue consumer with Node's artifact handlers until `done`.
async fn consume_until(pool: &PgPool, s: &Arc<AppState>, mut done: impl AsyncFnMut() -> bool) {
    let consumer = Consumer::new(pool.clone(), task_queue::native_handlers(s));
    let worker = tokio::spawn(consumer.run(1));
    let deadline = std::time::Instant::now() + Duration::from_mins(1);
    while !done().await {
        assert!(
            std::time::Instant::now() < deadline,
            "the queue did not consume the task"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    worker.abort();
}

async fn queued(pool: &PgPool, kind: &str) -> Vec<Value> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT payload FROM kv_queue WHERE queue = 'tasks:queue'")
            .fetch_all(pool)
            .await
            .unwrap();
    rows.iter()
        .map(|r| serde_json::from_str::<Value>(r).unwrap())
        .filter(|t| t["type"] == json!(kind))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_cleanup_runs_nodes_passes_and_rearms_its_chain() {
    let (_pg, _url, pool) = common::start_pg().await;
    let bundles = tempfile::tempdir().unwrap();
    let a = "a0000000-0000-4000-8000-000000000001"; // live, kept
    let old = "a0000000-0000-4000-8000-000000000002"; // inactive 10 days: expires
    let trash = "a0000000-0000-4000-8000-000000000003"; // in the trash 40 days: purged
    seed(
        &pool,
        &format!(
            "INSERT INTO settings (key, value, value_type, category) VALUES
               ('artifacts.retentionDays', '7', 'number', 'artifacts'),
               ('artifacts.bundlesDir', '{}', 'string', 'artifacts');
             INSERT INTO artifacts (id, slug, workspace_id, created_by_user_id, title, type, updated_at, deleted_at) VALUES
               ('{a}', 'a', '{WS}', '{ADMIN}', 'A', 'dashboard', now(), NULL),
               ('{old}', 'old', '{WS}', '{ADMIN}', 'Old', 'dashboard', now() - interval '10 days', NULL),
               ('{trash}', 'trash', '{WS}', '{ADMIN}', 'Trash', 'dashboard', now() - interval '50 days', now() - interval '40 days');
             INSERT INTO artifact_agent_refresh (artifact_id, owner_user_id, instruction, interval_minutes, schedule_chain)
               VALUES ('{old}', '{ADMIN}', 'refresh', 60, 'c1');
             INSERT INTO artifact_share_links (artifact_id, token_hash, expires_at, created_by_user_id) VALUES
               ('{a}', 'h1', now() - interval '1 minute', '{ADMIN}'), ('{a}', 'h2', now() + interval '1 day', '{ADMIN}');
             INSERT INTO artifact_data_sources (id, artifact_id, name, kind, principal_id)
               VALUES ('b0000000-0000-4000-8000-000000000001', '{a}', 's', 'http', '{ADMIN}');
             INSERT INTO artifact_data_snapshots (source_id, payload_json, captured_at)
               SELECT 'b0000000-0000-4000-8000-000000000001', '{{}}'::jsonb, now() - make_interval(mins => g) FROM generate_series(1, 53) g;",
            bundles.path().display()
        ),
    )
    .await;
    // Versions of `a`: 7, the current one the oldest; each has a bundle dir.
    let mut versions = Vec::new();
    for i in 0..7 {
        let v: String = sqlx::query_scalar(
            "INSERT INTO artifact_versions (artifact_id, created_at) VALUES ($1::uuid, now() - make_interval(mins => $2)) RETURNING id::text",
        )
        .bind(a)
        .bind(100 - i)
        .fetch_one(&pool)
        .await
        .unwrap();
        std::fs::create_dir_all(bundles.path().join(a).join(&v)).unwrap();
        versions.push(v);
    }
    sqlx::query("UPDATE artifacts SET current_version_id = $2::uuid WHERE id = $1::uuid")
        .bind(a)
        .bind(&versions[0])
        .execute(&pool)
        .await
        .unwrap();
    std::fs::create_dir_all(bundles.path().join(trash).join("v")).unwrap();

    let s = state(&pool);
    octipus_db::kv::set(&pool, "artifact:cleanup:chain", "chain-1", 0)
        .await
        .unwrap();
    task_queue::schedule(
        &pool,
        "artifact:cleanup",
        "artifact:cleanup",
        json!({ "chain": "chain-1" }),
        &ScheduleOptions::default(),
    )
    .await
    .unwrap();
    let p = pool.clone();
    consume_until(&pool, &s, async || {
        queued(&p, "artifact:cleanup")
            .await
            .iter()
            .any(|t| t["status"] == json!("pending") && t["attempts"] == json!(0))
            && count(&p, "SELECT count(*) FROM artifacts").await == 2
    })
    .await;

    // Retention moved `old` to the trash and stopped its agent schedule; the trash was purged with its files.
    let deleted: Option<String> =
        sqlx::query_scalar("SELECT deleted_at::text FROM artifacts WHERE id = $1::uuid")
            .bind(old)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(deleted.is_some());
    let (chain, reason): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT schedule_chain, schedule_disabled_reason FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
    )
    .bind(old)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (chain, reason.as_deref()),
        (
            None,
            Some("The artifact expired after 7 days without activity")
        )
    );
    assert!(!bundles.path().join(trash).exists());
    assert_eq!(
        count(&pool, "SELECT count(*) FROM artifact_data_snapshots").await,
        50
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM artifact_share_links").await,
        1
    );
    // Bundles: the newest 5 versions plus the current one stay.
    let mut kept: Vec<String> = std::fs::read_dir(bundles.path().join(a))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    kept.sort();
    let mut want: Vec<String> = versions[2..]
        .iter()
        .cloned()
        .chain([versions[0].clone()])
        .collect();
    want.sort();
    assert_eq!(kept, want);
    // Re-armed an hour out on the same chain.
    let next = queued(&pool, "artifact:cleanup").await;
    assert_eq!(next.len(), 1);
    assert_eq!(next[0]["payload"], json!({ "chain": "chain-1" }));
    let due = DateTime::parse_from_rfc3339(next[0]["scheduledAt"].as_str().unwrap()).unwrap();
    assert!(due.to_utc() > Utc::now() + chrono::Duration::minutes(55));

    // A superseded chain still cleans, then ends.
    octipus_db::kv::set(&pool, "artifact:cleanup:chain", "chain-2", 0)
        .await
        .unwrap();
    sqlx::query("DELETE FROM kv_queue WHERE queue = 'tasks:queue'")
        .execute(&pool)
        .await
        .unwrap();
    task_queue::schedule(
        &pool,
        "artifact:cleanup",
        "artifact:cleanup",
        json!({ "chain": "chain-1" }),
        &ScheduleOptions::default(),
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO artifact_share_links (artifact_id, token_hash, expires_at, created_by_user_id) VALUES ($1::uuid, 'h3', now() - interval '1 minute', $2::uuid)")
        .bind(a)
        .bind(ADMIN)
        .execute(&pool)
        .await
        .unwrap();
    consume_until(&pool, &s, async || {
        count(&p, "SELECT count(*) FROM artifact_share_links").await == 1
            && count(
                &p,
                "SELECT count(*) FROM kv_queue WHERE queue = 'tasks:queue'",
            )
            .await
                == 0
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_refresh_and_agent_refresh_tasks_do_nodes_work() {
    let (_pg, _url, pool) = common::start_pg().await;
    let art = "a0000000-0000-4000-8000-000000000001";
    let gone = "a0000000-0000-4000-8000-000000000009";
    let src = "b0000000-0000-4000-8000-000000000001";
    seed(
        &pool,
        &format!(
            "INSERT INTO artifacts (id, slug, workspace_id, created_by_user_id, title, type) VALUES
               ('{art}', 'a', '{WS}', '{ADMIN}', 'Prices', 'dashboard');
             INSERT INTO artifact_data_sources (id, artifact_id, name, kind, config_json, refresh_seconds, principal_id)
               VALUES ('{src}', '{art}', 's', 'skill_query', '{{\"skill\":\"x\",\"prompt\":\"y\"}}', 600, '{ADMIN}');
             INSERT INTO artifact_agent_refresh (artifact_id, owner_user_id, instruction, interval_minutes, schedule_chain, schedule_set_at)
               VALUES ('{art}', '{ADMIN}', 'refresh the prices', 60, 'c1', now());"
        ),
    )
    .await;
    let s = state(&pool);
    let p = pool.clone();
    let refresh = |source: &'static str| {
        let pool = pool.clone();
        async move {
            task_queue::schedule(
                &pool,
                "artifact:x",
                "artifact:refresh",
                json!({ "sourceId": source }),
                &ScheduleOptions::default(),
            )
            .await
            .unwrap();
        }
    };

    // Nobody watched it: skipped, re-queued one interval out.
    refresh(src).await;
    consume_until(&pool, &s, async || {
        queued(&p, "artifact:refresh")
            .await
            .iter()
            .any(|t| t["agentId"] == json!(format!("artifact:{art}")))
    })
    .await;
    let status: Option<String> = sqlx::query_scalar(
        "SELECT last_status::text FROM artifact_data_sources WHERE id = $1::uuid",
    )
    .bind(src)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        status.as_deref(),
        Some("pending"),
        "an unwatched source is not refreshed"
    );
    let next = queued(&pool, "artifact:refresh").await;
    let due = DateTime::parse_from_rfc3339(next[0]["scheduledAt"].as_str().unwrap())
        .unwrap()
        .to_utc();
    assert!(due > Utc::now() + chrono::Duration::minutes(9));
    sqlx::query("DELETE FROM kv_queue WHERE queue = 'tasks:queue'")
        .execute(&pool)
        .await
        .unwrap();

    // Viewed: refreshed (the dispatch's own refusal recorded on the source), then re-queued.
    task_queue::record_artifact_view(&pool, art);
    refresh(src).await;
    consume_until(&pool, &s, async || {
        count(
            &p,
            "SELECT count(*) FROM artifact_data_sources WHERE last_status = 'error'",
        )
        .await
            == 1
            && !queued(&p, "artifact:refresh").await.is_empty()
    })
    .await;
    let error: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM artifact_data_sources WHERE id = $1::uuid")
            .bind(src)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        error.as_deref(),
        Some("skill_query refresh not yet enabled (rate limit pending)")
    );
    sqlx::query("DELETE FROM kv_queue WHERE queue = 'tasks:queue'")
        .execute(&pool)
        .await
        .unwrap();

    // A deleted source ends its chain.
    refresh(gone).await;
    consume_until(&pool, &s, async || {
        count(
            &p,
            "SELECT count(*) FROM kv_queue WHERE queue = 'tasks:queue'",
        )
        .await
            == 0
    })
    .await;

    // Agent refresh: a stale chain does nothing.
    let agent = |chain: &'static str| {
        let pool = pool.clone();
        async move {
            task_queue::schedule(
                &pool,
                &format!("artifact:{art}"),
                "artifact:agent-refresh",
                json!({ "artifactId": art, "chain": chain }),
                &ScheduleOptions {
                    max_attempts: Some(1),
                    ..ScheduleOptions::default()
                },
            )
            .await
            .unwrap();
        }
    };
    agent("old").await;
    consume_until(&pool, &s, async || {
        count(
            &p,
            "SELECT count(*) FROM kv_queue WHERE queue = 'tasks:queue'",
        )
        .await
            == 0
    })
    .await;
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM artifact_agent_refresh WHERE last_attempt_at IS NOT NULL"
        )
        .await,
        0
    );

    // The live chain: the attempt runs (no agent runtime here, so it fails),
    // counts toward the failure streak, and the chain re-arms with backoff.
    agent("c1").await;
    consume_until(&pool, &s, async || {
        count(&p, "SELECT count(*) FROM artifact_agent_refresh WHERE consecutive_failures = 1 AND run_started_at IS NULL").await == 1
            && queued(&p, "artifact:agent-refresh").await.len() == 1
    })
    .await;
    let (outcome, next_run): (Option<String>, Option<f64>) = sqlx::query_as(
        "SELECT last_outcome, extract(epoch FROM next_run_at - now())::float8 FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
    )
    .bind(art)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(outcome.as_deref(), Some("failed"));
    // 60 min doubled once: two hours out.
    assert!(next_run.unwrap() > 7000.0, "{next_run:?}");
    let next = queued(&pool, "artifact:agent-refresh").await;
    assert_eq!(
        next[0]["payload"],
        json!({ "artifactId": art, "chain": "c1" })
    );
    assert_eq!(next[0]["maxAttempts"], json!(1));
    sqlx::query("DELETE FROM kv_queue WHERE queue = 'tasks:queue'")
        .execute(&pool)
        .await
        .unwrap();

    // Five failures in a row: the schedule stops and the owner is told once.
    sqlx::query(
        "UPDATE artifact_agent_refresh SET consecutive_failures = 4 WHERE artifact_id = $1::uuid",
    )
    .bind(art)
    .execute(&pool)
    .await
    .unwrap();
    agent("c1").await;
    consume_until(&pool, &s, async || {
        count(
            &p,
            "SELECT count(*) FROM notifications WHERE type = 'artifact_refresh_disabled'",
        )
        .await
            == 1
    })
    .await;
    let (chain, reason): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT schedule_chain, schedule_disabled_reason FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
    )
    .bind(art)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(chain, None);
    assert!(
        reason.unwrap().starts_with(
            "Stopped after 5 scheduled refreshes in a row did not succeed. Last error: "
        )
    );
    assert!(queued(&pool, "artifact:agent-refresh").await.is_empty());
    let title: String = sqlx::query_scalar(
        "SELECT title FROM notifications WHERE type = 'artifact_refresh_disabled'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(title, "Scheduled refresh of \"Prices\" was turned off");
}
