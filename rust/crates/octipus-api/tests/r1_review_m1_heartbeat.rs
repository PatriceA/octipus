//! Review M1 (D14): the cron owner's tick runs Node's `maybeRunHeartbeats`
//! natively ([`octipus_api::cron::heartbeat`]). A plain heartbeat with a due
//! task writes one `heartbeat_digest` and remembers what it surfaced; a role
//! heartbeat without the board grant skips and tells the owner once; with it,
//! the role's worker runs on the agent host (fake OpenAI-compatible model)
//! with the `tasks` tool, its run is logged and the lease is given back;
//! quiet hours skip. Probes are faked. Needs Docker; the container is
//! removed on drop.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use octipus_api::cron::heartbeat::{self, BoxFut, Probes};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, Tasks, router};
use octipus_tools::{ToolContext, ToolGroup, call};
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
/// A model whose first answer calls `tool` with `args`, then says it is done.
async fn fake(tool: &'static str, args: Value) -> (String, Arc<Mutex<Vec<Value>>>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let rec = Arc::clone(&seen);
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let (rec, args) = (Arc::clone(&rec), args.clone());
            async move {
                let first = {
                    let mut r = rec.lock().unwrap();
                    r.push(body.clone());
                    r.len() == 1
                };
                let calls = first.then(|| json!([{"id": "t1", "type": "function", "function": {
                    "name": tool, "arguments": args.to_string()}}]));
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
        AppState::new(None, None)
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
    let (root, chats) = fake("tasks__checkout_task", json!({"id": task})).await;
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

/// A model, Bob with board writes, and a heartbeat that is on all day.
async fn bob_with_a_model(pool: &PgPool, root: &str) {
    exec(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{BOB}', 'bob', false);
             INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES ('{BOB}', 'tasks', 'write', 'ALLOW');"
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
    .execute(pool)
    .await
    .unwrap();
    setting(pool, "heartbeat.enabled", "true", "boolean").await;
    setting(pool, "heartbeat.quietHoursStart", "0", "number").await;
    setting(pool, "heartbeat.quietHoursEnd", "0", "number").await;
}

async fn tick(st: &Arc<AppState>) {
    for turn in heartbeat::maybe_run(st, noon(), &NoProbes).await.unwrap() {
        tokio::time::timeout(std::time::Duration::from_mins(1), turn)
            .await
            .unwrap()
            .unwrap();
    }
}

/// Under the personal heartbeat (no `pm` hook) a task the run split into
/// steps stays with `pm` to be judged; it is not handed back as unfinished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_split_into_steps_stays_with_pm() {
    let (_pg, _url, pool) = common::start_pg().await;
    let parent = "44444444-4444-4444-8444-444444444444";
    let step = json!({"title": "Draft it", "parentId": parent, "assigneeKind": "role", "assigneeRef": "writing"});
    let (root, _) = fake("tasks__create_task", step).await;
    bob_with_a_model(&pool, &root).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO tasks (id, user_id, title, assignee_kind, assignee_ref)
               VALUES ('{parent}', '{BOB}', 'Ship the newsletter', 'role', 'pm');"
        ),
    )
    .await;
    let st = state(&pool);
    hook(&pool, BOB, &json!({})).await;
    tick(&st).await;
    let (status, assignee): (String, Option<String>) = sqlx::query_as(
        "SELECT status::text, assignee_ref FROM tasks WHERE id = $1::uuid AND checked_out_by IS NULL",
    )
    .bind(parent)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), assignee.as_deref()), ("open", Some("pm")));
    let steps: i64 = one(
        &pool,
        &format!("SELECT count(*) FROM tasks WHERE parent_id = '{parent}'"),
    )
    .await;
    assert_eq!(steps, 1);
}

/// The `pm` role triages: a few to-dos a heartbeat, a parent whose steps are
/// finished marked for judging, and the roles to hand steps to. A step it
/// makes belongs to the parent's workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pm_heartbeat_triages_a_few_tasks_at_a_time() {
    let (_pg, _url, pool) = common::start_pg().await;
    let parent = "44444444-4444-4444-8444-444444444444";
    let (root, chats) = fake("tasks__checkout_task", json!({"id": parent})).await;
    bob_with_a_model(&pool, &root).await;
    let workspace = "55555555-5555-4555-8555-555555555555";
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir) VALUES ('{workspace}', '{BOB}', 'w', 'W', 'w');
             INSERT INTO tasks (id, user_id, workspace_id, title, assignee_kind, assignee_ref, priority)
               VALUES ('{parent}', '{BOB}', '{workspace}', 'Ship the newsletter', 'role', 'pm', 3);
             INSERT INTO tasks (user_id, title, status, parent_id) VALUES ('{BOB}', 'Draft it', 'done', '{parent}');
             INSERT INTO tasks (user_id, title, assignee_kind, assignee_ref)
               SELECT '{BOB}', 'Item ' || n, 'role', 'pm' FROM generate_series(1, 3) n;"
        ),
    )
    .await;
    let st = state(&pool);
    hook(&pool, BOB, &json!({"role": "pm"})).await;
    tick(&st).await;
    let asked = {
        let calls = chats.lock().unwrap();
        calls[0]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(asked.contains("assigned to you for triage"), "{asked}");
    assert!(
        asked.contains(&format!(
            "- {parent} — Ship the newsletter (its sub-tasks are finished)"
        )),
        "{asked}"
    );
    assert_eq!(asked.matches("— Item ").count(), 2, "{asked}");
    assert!(asked.contains("(1 more;"), "{asked}");
    assert!(
        asked.contains("- research") && !asked.contains("\n- pm"),
        "{asked}"
    );

    let tasks: Arc<dyn ToolGroup> = Arc::new(Tasks::new(pool.clone()));
    let args = json!({"title": "Send it", "parentId": parent, "assigneeKind": "role", "assigneeRef": "writing"});
    let ctx = ToolContext {
        user_id: BOB.into(),
        role: "pm".into(),
        ..ToolContext::default()
    };
    tokio::task::spawn_blocking(move || {
        call(
            tasks.as_ref(),
            "create_task",
            args.as_object().unwrap(),
            &ctx,
        )
    })
    .await
    .unwrap()
    .unwrap();
    let placed: String = one(
        &pool,
        "SELECT workspace_id::text FROM tasks WHERE title = 'Send it'",
    )
    .await;
    assert_eq!(placed, workspace);
}

/// A role's pipeline for a task runs in the task's workspace: its stages see
/// that workspace's notes, not another's, and run on the model it sets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_roles_pipeline_runs_in_the_workspace_of_its_task() {
    let (_pg, _url, pool) = common::start_pg().await;
    let (mine, other) = (
        "55555555-5555-4555-8555-555555555551",
        "55555555-5555-4555-8555-555555555552",
    );
    let (root, seen) = fake("notes__list_notes", json!({})).await;
    bob_with_a_model(&pool, &root).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{other}', '{BOB}', 'other', 'Other', 'other', true, 'personal'),
               ('{mine}', '{BOB}', 'mine', 'Mine', 'mine', false, 'personal');
             INSERT INTO notes (user_id, workspace_id, slug, title, body, body_sha256) VALUES
               ('{BOB}', '{mine}', 'here', 'Kept here', 'x', 'x'),
               ('{BOB}', '{other}', 'there', 'Kept there', 'x', 'x');
             INSERT INTO roles (role, tool_ids, default_topic, system_prompt_template, read_only) VALUES
               ('reader', '[\"notes\"]', 'research', 'You read.', true)
             ON CONFLICT (role) DO UPDATE SET tool_ids = EXCLUDED.tool_ids;
             INSERT INTO pipeline_templates (user_id, name, is_preset, steps) VALUES
               ('{BOB}', 'reading', false, '[{{\"name\": \"Read\", \"topic\": \"reader\", \"promptTemplate\": \"read it\", \"readOnly\": true}}]');
             INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools)
               SELECT 'ws-model', provider, 'ws-model', endpoint, metadata, true, true FROM model_config WHERE name = 'chat-model';
             INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) VALUES ('{mine}', 'role', 'reader', 'primary', 'ws-model');
             INSERT INTO tasks (user_id, workspace_id, title, assignee_kind, assignee_ref)
               VALUES ('{BOB}', '{mine}', 'Read the notes', 'role', 'coding');"
        ),
    )
    .await;
    let st = state(&pool);
    hook(
        &pool,
        BOB,
        &json!({"role": "coding", "pipelineTemplate": "reading"}),
    )
    .await;
    tick(&st).await;
    let ran: String = one(
        &pool,
        "SELECT concat_ws(' ', p.workspace_id, s.workspace_id, s.channel_type) FROM pipelines p JOIN sessions s ON s.id = p.session_id",
    )
    .await;
    assert_eq!(ran, format!("{mine} {mine} heartbeat"));
    let asked = seen.lock().unwrap();
    assert!(asked.iter().all(|r| r["model"] == "ws-model"), "{asked:?}");
    let answers: Vec<String> = asked
        .iter()
        .flat_map(|r| r["messages"].as_array().unwrap())
        .filter(|m| m["role"] == "tool")
        .map(Value::to_string)
        .collect();
    assert!(!answers.is_empty(), "no stage called the tool");
    for answer in answers {
        assert!(answer.contains("Kept here"), "{answer}");
        assert!(!answer.contains("Kept there"), "{answer}");
    }
}

/// A run whose last row cannot be written leaves no run and no session behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_roles_pipeline_that_does_not_start_leaves_no_session() {
    let (_pg, _url, pool) = common::start_pg().await;
    let (root, _seen) = fake("notes__list_notes", json!({})).await;
    bob_with_a_model(&pool, &root).await;
    let mine = "55555555-5555-4555-8555-555555555551";
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{mine}', '{BOB}', 'mine', 'Mine', 'mine', 'personal');
             INSERT INTO pipeline_templates (user_id, name, is_preset, steps) VALUES
               ('{BOB}', 'reading', false, '[{{\"name\": \"Read\", \"topic\": \"research\", \"promptTemplate\": \"read it\"}}]');
             INSERT INTO tasks (user_id, workspace_id, title, assignee_kind, assignee_ref)
               VALUES ('{BOB}', '{mine}', 'Read the notes', 'role', 'coding');
             ALTER TABLE pipeline_checkpoints ADD CONSTRAINT no_run_starts CHECK (false);"
        ),
    )
    .await;
    let st = state(&pool);
    hook(
        &pool,
        BOB,
        &json!({"role": "coding", "pipelineTemplate": "reading"}),
    )
    .await;
    tick(&st).await;
    let handed_back: String = one(&pool, "SELECT assignee_kind::text FROM tasks").await;
    assert_eq!(handed_back, "user");
    let left: i64 = one(
        &pool,
        &format!("SELECT count(*) FROM sessions WHERE workspace_id = '{mine}'"),
    )
    .await;
    assert_eq!(left, 0);
    let runs: i64 = one(&pool, "SELECT count(*) FROM pipelines").await;
    assert_eq!(runs, 0);
}
