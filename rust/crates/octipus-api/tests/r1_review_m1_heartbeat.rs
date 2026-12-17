//! Review M1 (D14): the cron owner's tick runs Node's `maybeRunHeartbeats`
//! natively ([`octipus_api::cron::heartbeat`]). A plain heartbeat with a due
//! task writes one `heartbeat_digest` and remembers what it surfaced; a role
//! heartbeat without the board grant skips and tells the owner once; with it,
//! the role's worker runs on the agent host (fake OpenAI-compatible model)
//! with the `tasks` tool, its run is logged and the lease is given back;
//! quiet hours skip. Probes are faked. Needs Docker; the container is
//! removed on drop.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use octipus_api::cron::heartbeat::{self, BoxFut, Probes};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";

/// No `gh`, no calendar, no mailbox.
struct NoProbes;

impl Probes for NoProbes {
    fn gh<'a>(&'a self, _: &'a [String]) -> BoxFut<'a, Result<String, String>> {
        Box::pin(async { Err("gh not installed".into()) })
    }
    fn token<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn get_json<'a>(
        &'a self,
        _: String,
        _: Vec<(&'static str, String)>,
    ) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async { Err("offline".into()) })
    }
}

/// First chat call: check the task out; then "done". Records the bodies.
async fn fake(task: String) -> (String, Arc<Mutex<Vec<Value>>>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let rec = Arc::clone(&seen);
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let (rec, task) = (Arc::clone(&rec), task.clone());
            async move {
                let first = {
                    let mut r = rec.lock().unwrap();
                    r.push(body.clone());
                    r.len() == 1
                };
                let calls = first.then(|| json!([{"id": "t1", "type": "function", "function": {
                    "name": "tasks__checkout_task", "arguments": json!({"id": task}).to_string()}}]));
                let usage = json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12});
                let finish = if calls.is_some() { "tool_calls" } else { "stop" };
                let content = if calls.is_some() { "" } else { "done" };
                if body["stream"] == json!(true) {
                    let mut delta = json!({"role": "assistant", "content": content});
                    if let Some(c) = &calls {
                        let mut c = c.clone();
                        c[0]["index"] = json!(0);
                        delta["tool_calls"] = c;
                    }
                    let chunk = |delta: Value, fin: Value| json!({"id": "c", "object": "chat.completion.chunk", "created": 0,
                        "model": body["model"], "choices": [{"index": 0, "delta": delta, "finish_reason": fin}]});
                    let mut tail = chunk(json!({}), Value::Null);
                    tail["choices"] = json!([]);
                    tail["usage"] = usage;
                    let text: String = [chunk(delta, Value::Null), chunk(json!({}), json!(finish)), tail]
                        .iter()
                        .map(|c| format!("data: {c}\n\n"))
                        .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
                        .collect();
                    ([("content-type", "text/event-stream")], text).into_response()
                } else {
                    let mut message = json!({"role": "assistant", "content": content});
                    if let Some(c) = calls {
                        message["tool_calls"] = c;
                    }
                    axum::Json(json!({"id": "c", "object": "chat.completion", "created": 0, "model": body["model"],
                        "choices": [{"index": 0, "message": message, "finish_reason": finish}], "usage": usage}))
                    .into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (root, seen)
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn setting(pool: &PgPool, key: &str, value: &str, kind: &str) {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, 'test')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(key)
    .bind(value)
    .bind(kind)
    .execute(pool)
    .await
    .unwrap();
}

fn state(pool: &PgPool) -> Arc<AppState> {
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into()])
            .with_native(Native::new(
                pool.clone(),
                HashMap::from([(
                    "MASTER_KEY".to_owned(),
                    "test-only-master-key-0123456789abcdef".to_owned(),
                )]),
            )),
    );
    // The router starts the agent host the role turn runs on.
    let _ = router(Arc::clone(&state));
    state
}

async fn one<
    T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
>(
    pool: &PgPool,
    sql: &str,
) -> T {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn hook(pool: &PgPool, user: &str, cfg: &Value) -> String {
    sqlx::query_scalar(
        "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config)
         VALUES ($1::uuid, 'Heartbeat', 'heartbeat', $2::jsonb, 'spawn_agent', '{}'::jsonb) RETURNING id::text",
    )
    .bind(user)
    .bind(cfg.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn due_again(pool: &PgPool, id: &str) {
    sqlx::query("UPDATE hooks SET next_run_at = NULL WHERE id = $1::uuid")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

async fn last_reason(pool: &PgPool, id: &str) -> (bool, Option<String>) {
    sqlx::query_as(
        "SELECT ran, reason FROM heartbeat_checks WHERE hook_id = $1::uuid ORDER BY checked_at DESC LIMIT 1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn noon() -> DateTime<Utc> {
    Utc::now()
        .date_naive()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn heartbeat_tick_gates_digests_and_runs_role_turns_natively() {
    let (_pg, _url, pool) = common::start_pg().await;
    let task = "33333333-3333-4333-8333-333333333333";
    let (root, chats) = fake(task.into()).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
             INSERT INTO tasks (user_id, title, status, due_at) VALUES ('{ALICE}', 'Pay rent', 'open', now() - interval '2 days');"
        ),
    )
    .await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
         VALUES ('chat-model', 'custom-openai', 'chat-model', $1, $2::jsonb, true, true, true)",
    )
    .bind(format!("{root}/v1"))
    .bind(json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
                 "dataPolicy": {"hosting": "cloud"}}).to_string())
    .execute(&pool)
    .await
    .unwrap();
    setting(&pool, "heartbeat.enabled", "true", "boolean").await;
    setting(&pool, "heartbeat.quietHoursStart", "0", "number").await;
    setting(&pool, "heartbeat.quietHoursEnd", "0", "number").await;
    let st = state(&pool);
    let base = noon();
    let mut k = 0;
    // Each tick a second later, so the latest decision sorts last.
    let mut at = || {
        k += 1;
        base + chrono::Duration::seconds(k)
    };

    // A: the plain heartbeat surfaces the due task once, as a digest.
    let plain = hook(&pool, ALICE, &json!({})).await;
    let now = at();
    let turns = heartbeat::maybe_run(&st, now, &NoProbes).await.unwrap();
    assert!(turns.is_empty(), "a plain heartbeat starts no turn");
    let body: String = one(
        &pool,
        &format!(
            "SELECT body FROM notifications WHERE user_id = '{ALICE}' AND type = 'heartbeat_digest'"
        ),
    )
    .await;
    assert!(
        body.starts_with("Due tasks (1):\n- Pay rent (due "),
        "{body}"
    );
    let cfg: Value = serde_json::from_str(
        &one::<String>(
            &pool,
            &format!("SELECT trigger_config::text FROM hooks WHERE id = '{plain}'"),
        )
        .await,
    )
    .unwrap();
    assert_eq!(cfg["heartbeatRunsToday"], json!(1));
    assert_eq!(
        cfg["heartbeatDayKey"],
        json!(now.format("%Y-%m-%d").to_string())
    );
    assert_eq!(cfg["heartbeatSeen"]["tasks"].as_array().unwrap().len(), 1);
    assert!(
        cfg.get("heartbeatInFlightToken").is_none(),
        "lease given back: {cfg}"
    );
    assert_eq!(last_reason(&pool, &plain).await, (true, None));
    let next: i64 = one(&pool, &format!(
        "SELECT floor(extract(epoch FROM next_run_at) * 1000)::bigint FROM hooks WHERE id = '{plain}'")).await;
    assert_eq!(
        next,
        (now + chrono::Duration::minutes(60)).timestamp_millis(),
        "slot moved on by the interval"
    );
    due_again(&pool, &plain).await;
    heartbeat::maybe_run(&st, at(), &NoProbes).await.unwrap();
    assert_eq!(
        last_reason(&pool, &plain).await,
        (false, Some("nothing_pending".into()))
    );
    let digests: i64 = one(
        &pool,
        "SELECT count(*) FROM notifications WHERE type = 'heartbeat_digest'",
    )
    .await;
    assert_eq!(digests, 1);

    // B: a role heartbeat without the board grant skips and tells Bob once.
    exec(
        &pool,
        &format!(
            "INSERT INTO tasks (id, user_id, title, status, assignee_kind, assignee_ref)
         VALUES ('{task}', '{BOB}', 'Summarise the paper', 'open', 'role', 'research');"
        ),
    )
    .await;
    let role = hook(&pool, BOB, &json!({"role": "research"})).await;
    for _ in 0..2 {
        due_again(&pool, &role).await;
        heartbeat::maybe_run(&st, at(), &NoProbes).await.unwrap();
        assert_eq!(
            last_reason(&pool, &role).await,
            (false, Some("tasks_permission_required".into()))
        );
    }
    let notices: i64 = one(&pool, &format!(
        "SELECT count(*) FROM notifications WHERE user_id = '{BOB}' AND type = 'heartbeat_permission_required'")).await;
    assert_eq!(notices, 1);
    let ready: Option<i32> = one(&pool, &format!(
        "SELECT ready_tasks FROM heartbeat_checks WHERE hook_id = '{role}' ORDER BY checked_at DESC LIMIT 1")).await;
    assert_eq!(ready, Some(1));
    assert!(
        chats.lock().unwrap().is_empty(),
        "no model call without the grant"
    );

    // C: with tasks → write allowed, the role worker runs on the agent host.
    exec(&pool, &format!(
        "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES ('{BOB}', 'tasks', 'write', 'ALLOW');")).await;
    due_again(&pool, &role).await;
    let turns = heartbeat::maybe_run(&st, at(), &NoProbes).await.unwrap();
    assert_eq!(turns.len(), 1);
    for t in turns {
        tokio::time::timeout(std::time::Duration::from_mins(1), t)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(last_reason(&pool, &role).await, (true, None));
    let (status, trigger_type): (String, String) = sqlx::query_as(
        "SELECT status::text, trigger_type FROM hook_executions WHERE hook_id = $1::uuid ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&role)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), trigger_type.as_str()),
        ("success", "heartbeat")
    );
    let holder: Option<String> = one(
        &pool,
        &format!("SELECT checked_out_by FROM tasks WHERE id = '{task}'"),
    )
    .await;
    assert!(
        holder
            .as_deref()
            .is_some_and(|h| h.starts_with("research@")),
        "{holder:?}"
    );
    let cfg: Value = serde_json::from_str(
        &one::<String>(
            &pool,
            &format!("SELECT trigger_config::text FROM hooks WHERE id = '{role}'"),
        )
        .await,
    )
    .unwrap();
    assert!(
        cfg.get("heartbeatInFlightToken").is_none(),
        "lease given back: {cfg}"
    );
    assert_eq!(cfg["heartbeatPermissionNotified"], json!(false));
    {
        let calls = chats.lock().unwrap();
        let first = &calls[0];
        let tools: Vec<&str> = first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(tools.contains(&"tasks__checkout_task"), "{tools:?}");
        let user = first["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
        assert!(
            user.contains("Role heartbeat: you are the `research` agent"),
            "{user}"
        );
        assert!(user.contains(task), "{user}");
    }
    let session: String = one(
        &pool,
        &format!("SELECT session_id::text FROM hooks WHERE id = '{role}'"),
    )
    .await;
    let channel: String = one(
        &pool,
        &format!("SELECT channel_type FROM sessions WHERE id = '{session}'"),
    )
    .await;
    assert_eq!(channel, "heartbeat");

    // D: quiet hours skip before any probe.
    setting(&pool, "heartbeat.quietHoursStart", "10", "number").await;
    setting(&pool, "heartbeat.quietHoursEnd", "14", "number").await;
    let quiet = state(&pool);
    due_again(&pool, &plain).await;
    heartbeat::maybe_run(&quiet, at(), &NoProbes).await.unwrap();
    assert_eq!(
        last_reason(&pool, &plain).await,
        (false, Some("quiet_hours".into()))
    );
}
