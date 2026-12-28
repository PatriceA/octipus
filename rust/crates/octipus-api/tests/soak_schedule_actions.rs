//! Phase 6 soak (2e2e9836): every action Node's `executeAction` runs on a
//! `schedule` hook runs natively in Rust, so `OCTIPUS_CRON_OWNER=rust` starts
//! on a real database. Each test seeds due schedule hooks, fires them with
//! [`cron::tick`] and checks the rows Node writes: `hook_executions`,
//! `hooks` (`last_error`, `session_id`, counters), `notifications`,
//! `sessions`, `agents` and `cost_log`. Model calls go to a fake
//! OpenAI-compatible server. Needs Docker; the container is removed on drop.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::response::IntoResponse;
use chrono::Utc;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, cron, router, schedule_actions};
use octipus_core::config::Env;
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-1111111110a1";
const BOB: &str = "22222222-2222-4222-8222-2222222220b2";
const DAILY: &str = r#"{"cronExpression":"30 9 * * *","timezone":"UTC"}"#;

/// Answers every chat call with "done"; records the request bodies.
async fn fake_model() -> (String, Arc<Mutex<Vec<Value>>>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let rec = Arc::clone(&seen);
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let rec = Arc::clone(&rec);
            async move {
                rec.lock().unwrap().push(body.clone());
                // `SLOW` holds the answer; `WRITE` is answered by a file.
                let last = body["messages"]
                    .as_array()
                    .and_then(|m| m.last())
                    .map(Value::to_string)
                    .unwrap_or_default();
                if last.contains("SLOW") {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                let (mut delta, mut finish) = (json!({"role": "assistant", "content": "done"}), "stop");
                if last.contains("WRITE") {
                    delta["tool_calls"] = json!([{"index": 0, "id": "w", "type": "function", "function": {
                        "name": "filesystem__write_file",
                        "arguments": json!({"path": "made.txt", "content": "x"}).to_string()}}]);
                    finish = "tool_calls";
                }
                let usage = json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12});
                if body["stream"] == json!(true) {
                    let chunk = |delta: Value, fin: Value| json!({"id": "c", "object": "chat.completion.chunk", "created": 0,
                        "model": body["model"], "choices": [{"index": 0, "delta": delta, "finish_reason": fin}]});
                    let mut tail = chunk(json!({}), Value::Null);
                    tail["choices"] = json!([]);
                    tail["usage"] = usage;
                    let text: String = [
                        chunk(delta, Value::Null),
                        chunk(json!({}), json!(finish)),
                        tail,
                    ]
                    .iter()
                    .map(|c| format!("data: {c}\n\n"))
                    .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
                    .collect();
                    ([("content-type", "text/event-stream")], text).into_response()
                } else {
                    axum::Json(json!({"id": "c", "object": "chat.completion", "created": 0, "model": body["model"],
                        "choices": [{"index": 0, "message": delta, "finish_reason": finish}],
                        "usage": usage}))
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

async fn users(pool: &PgPool) {
    exec(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin, is_active) VALUES
               ('{ALICE}', 'alice', false, true), ('{BOB}', 'bob', false, true);"
        ),
    )
    .await;
}

/// The install the actions run on, bound for the cron tick.
fn bound_state(pool: &PgPool) -> Arc<AppState> {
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
    let _ = router(Arc::clone(&state));
    schedule_actions::bind(&state);
    state
}

/// A due schedule hook of `user`.
async fn hook(pool: &PgPool, user: &str, name: &str, action: &str, config: &Value) -> String {
    sqlx::query_scalar(
        "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         VALUES ($1::uuid, $2, 'schedule', $3::jsonb, $4::action_type, $5::jsonb, true, now() - interval '1 minute')
         RETURNING id::text",
    )
    .bind(user)
    .bind(name)
    .bind(DAILY)
    .bind(action)
    .bind(config.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Claim and fire everything due, waiting for every run.
async fn fire(pool: &PgPool) {
    let env = Arc::new(Env::new());
    for run in cron::tick(pool, &env, Utc::now()).await.unwrap() {
        tokio::time::timeout(Duration::from_mins(2), run)
            .await
            .unwrap()
            .unwrap();
    }
}

/// `(status, error, result)` of the hook's only execution.
async fn execution(pool: &PgPool, id: &str) -> (String, Option<String>, Value) {
    let (status, error, result): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status::text, error, result::text FROM hook_executions WHERE hook_id = $1::uuid",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let result = result.map_or(Value::Null, |r| serde_json::from_str(&r).unwrap());
    (status, error, result)
}

/// The hook's `last_error` and its `schedule_failed` notification bodies.
async fn failure(pool: &PgPool, id: &str) -> (Option<String>, Vec<String>) {
    let last: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM hooks WHERE id = $1::uuid")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    let notes: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM notifications WHERE type = 'schedule_failed' AND metadata->>'hookId' = $1",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    (last, notes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_schedule_action_passes_the_cron_preflight() {
    let (_pg, _url, pool) = common::start_pg().await;
    users(&pool).await;
    hook(&pool, ALICE, "n", "notify", &json!({"notifyOwner": true})).await;
    hook(
        &pool,
        ALICE,
        "s",
        "spawn_agent",
        &json!({"agentPrompt": "x", "orchestrated": true}),
    )
    .await;
    hook(
        &pool,
        ALICE,
        "d",
        "spawn_agent",
        &json!({"agentPrompt": "x"}),
    )
    .await;
    hook(
        &pool,
        ALICE,
        "t",
        "execute_tool",
        &json!({"toolId": "tasks", "toolAction": "list_tasks"}),
    )
    .await;
    hook(
        &pool,
        ALICE,
        "m",
        "webhook",
        &json!({"module": "mail", "webhookUrl": "https://example.com"}),
    )
    .await;
    hook(
        &pool,
        ALICE,
        "w",
        "n8n_workflow",
        &json!({"workflowId": "1"}),
    )
    .await;
    assert_eq!(cron::non_native_hooks(&pool).await.unwrap(), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_hooks_deliver_and_record_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    users(&pool).await;
    let no_link = hook(
        &pool,
        ALICE,
        "no-link",
        "notify",
        &json!({"notifyOwner": true}),
    )
    .await;
    let foreign = hook(
        &pool,
        ALICE,
        "foreign",
        "notify",
        &json!({"notifyChannels": ["telegram:999"]}),
    )
    .await;
    let none = hook(
        &pool,
        ALICE,
        "none",
        "notify",
        &json!({"notifyChannels": [], "notifyMessage": "hi"}),
    )
    .await;
    exec(
        &pool,
        &format!(
            "INSERT INTO channel_identities (user_id, channel_type, external_id, external_handle, verified_at)
             VALUES ('{BOB}', 'telegram', '42', 'bob_h', now());"
        ),
    )
    .await;
    let owner = hook(
        &pool,
        BOB,
        "owner",
        "notify",
        &json!({"notifyOwner": true, "notifyMessage": "{{schedule.hookName}} ran"}),
    )
    .await;
    let web = hook(
        &pool,
        BOB,
        "web",
        "notify",
        &json!({"notifyChannels": [format!("webchat:{BOB}"), format!("webchat:{ALICE}")]}),
    )
    .await;
    fire(&pool).await;

    let not_allowed = "is not linked to you and not an approved shared destination; ask an admin to add it under Admin → Notification destinations";
    let no_link_err = "No channels linked to your account. Link a channel in Settings → Channels.";
    assert_eq!(
        execution(&pool, &no_link).await,
        ("error".into(), Some(no_link_err.into()), Value::Null)
    );
    assert_eq!(
        failure(&pool, &no_link).await,
        (Some(no_link_err.into()), vec![no_link_err.to_owned()])
    );

    let foreign_err = format!("telegram:999 {not_allowed}");
    assert_eq!(
        execution(&pool, &foreign).await,
        (
            "error".into(),
            Some(foreign_err.clone()),
            json!({"skipped": ["telegram:999"]})
        )
    );
    let none_err =
        "No notification channels configured. Enable \"Notify me\" or add explicit channels.";
    assert_eq!(execution(&pool, &none).await.1.as_deref(), Some(none_err));

    // Bob's linked Telegram chat: this install has no Telegram adapter.
    let owner_err = "telegram:bob_h: Channel not registered: telegram";
    assert_eq!(
        execution(&pool, &owner).await,
        (
            "error".into(),
            Some(owner_err.into()),
            json!({"results": [{"channel": "telegram:bob_h", "success": false, "error": "Channel not registered: telegram"}]})
        )
    );
    assert_eq!(failure(&pool, &owner).await.1, vec![owner_err.to_owned()]);

    // In-app: only the owner's own web chat, and only with the chat page open.
    let open = format!("No open chat page for user: {BOB}");
    let web_err = format!("webchat:{BOB}: {open}; webchat:{ALICE} {not_allowed}");
    assert_eq!(
        execution(&pool, &web).await,
        (
            "error".into(),
            Some(web_err),
            json!({"results": [{"channel": format!("webchat:{BOB}"), "success": false, "error": open}],
                   "skipped": [format!("webchat:{ALICE}")]})
        )
    );
    let counts: Vec<i32> =
        sqlx::query_scalar("SELECT execution_count FROM hooks ORDER BY created_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(counts, [1; 5], "every run reserved once");
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_deliveries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        queued, 0,
        "an unregistered platform is not queued for retry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_agent_hooks_run_root_and_direct_turns() {
    let (_pg, _url, pool) = common::start_pg().await;
    users(&pool).await;
    let (root, chats) = fake_model().await;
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
    let _state = bound_state(&pool);
    let orch = hook(
        &pool,
        ALICE,
        "orch",
        "spawn_agent",
        &json!({"agentPrompt": "Summarise for {{schedule.hookName}}", "orchestrated": true, "notifyRoot": true}),
    )
    .await;
    let direct = hook(
        &pool,
        ALICE,
        "direct",
        "spawn_agent",
        &json!({"agentPrompt": "You are the {{schedule.hookName}} worker"}),
    )
    .await;
    let ro = hook(
        &pool,
        ALICE,
        "ro",
        "spawn_agent",
        &json!({"agentPrompt": "x", "readOnly": true}),
    )
    .await;
    fire(&pool).await;

    // Orchestrated: a root turn in the hook's own (minted, persisted) session.
    let (status, error, result) = execution(&pool, &orch).await;
    assert_eq!((status.as_str(), error), ("success", None), "{result}");
    assert_eq!(result["response"], json!("done"));
    assert_eq!(result["orchestrated"], json!(true));
    assert_eq!(result["outcome"], json!("success"));
    let session: String =
        sqlx::query_scalar("SELECT session_id::text FROM hooks WHERE id = $1::uuid")
            .bind(&orch)
            .fetch_one(&pool)
            .await
            .unwrap();
    let (channel, owner): (String, String) =
        sqlx::query_as("SELECT channel_type, user_id::text FROM sessions WHERE id = $1::uuid")
            .bind(&session)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((channel.as_str(), owner.as_str()), ("hook", ALICE));
    let costs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM cost_log WHERE session_id = $1::uuid")
            .bind(&session)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(costs >= 1, "the root turn's model call is costed");
    assert_eq!(failure(&pool, &orch).await, (None, vec![]));

    // Direct: a General worker whose system prompt is the rendered prompt.
    let (status, error, result) = execution(&pool, &direct).await;
    assert_eq!((status.as_str(), error), ("success", None), "{result}");
    let agent = result["agentId"].as_str().unwrap().to_owned();
    let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
    loop {
        let s: Option<String> = sqlx::query_scalar("SELECT status::text FROM agents WHERE id = $1")
            .bind(&agent)
            .fetch_optional(&pool)
            .await
            .unwrap();
        if s.as_deref() == Some("completed") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "direct worker status {s:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Its session holds what it was asked and answered, so a reply there
    // continues from the run; the session is named after the routine.
    let stored = async || -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT m.role::text, m.content, s.title FROM messages m
               JOIN sessions s ON s.id = m.session_id JOIN hooks h ON h.session_id = s.id
              WHERE h.id = $1::uuid ORDER BY m.created_at",
        )
        .bind(&direct)
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let mut rows = stored().await;
    while rows.len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "{rows:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        rows = stored().await;
    }
    let title = "Routine: direct".to_owned();
    assert_eq!(
        rows,
        [
            (
                "user".into(),
                "You are the direct worker".into(),
                title.clone()
            ),
            ("assistant".into(), "done".into(), title),
        ]
    );
    {
        let bodies = chats.lock().unwrap();
        let text: Vec<String> = bodies.iter().map(Value::to_string).collect();
        assert!(
            text.iter().any(|b| b.contains("Summarise for orch")),
            "{text:?}"
        );
        assert!(
            text.iter().any(|b| b.contains("You are the direct worker")),
            "{text:?}"
        );
    }

    // A direct read-only spawn is refused before any session is minted.
    let ro_err = "A read-only hook runs through the root agent: set \"orchestrated\": true (Route through rootAgent).";
    assert_eq!(execution(&pool, &ro).await.1.as_deref(), Some(ro_err));
    let minted: Option<String> =
        sqlx::query_scalar("SELECT session_id::text FROM hooks WHERE id = $1::uuid")
            .bind(&ro)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(minted, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_tool_and_module_automations_run_natively() {
    let (_pg, _url, pool) = common::start_pg().await;
    users(&pool).await;
    exec(
        &pool,
        &format!("INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES ('{ALICE}', 'tasks', 'write', 'ALLOW');"),
    )
    .await;
    let _state = bound_state(&pool);
    let ok = hook(
        &pool,
        ALICE,
        "tool-ok",
        "execute_tool",
        &json!({"toolId": "tasks", "toolAction": "create_task", "toolParams": {"title": "From {{schedule.hookName}}"}}),
    )
    .await;
    let missing = hook(
        &pool,
        ALICE,
        "missing",
        "execute_tool",
        &json!({"toolId": "tasks"}),
    )
    .await;
    let unknown = hook(
        &pool,
        ALICE,
        "unknown",
        "execute_tool",
        &json!({"toolId": "nope", "toolAction": "x"}),
    )
    .await;
    let unknown_fn = hook(
        &pool,
        ALICE,
        "unknown-fn",
        "execute_tool",
        &json!({"toolId": "tasks", "toolAction": "nope"}),
    )
    .await;
    let off_tool = hook(
        &pool,
        ALICE,
        "off-tool",
        "execute_tool",
        &json!({"toolId": "mail", "toolAction": "list"}),
    )
    .await;
    let off_module = hook(
        &pool,
        ALICE,
        "off-module",
        "webhook",
        &json!({"module": "mail", "webhookUrl": "https://example.com"}),
    )
    .await;
    fire(&pool).await;

    let (status, error, _) = execution(&pool, &ok).await;
    assert_eq!((status.as_str(), error), ("success", None));
    let title: String = sqlx::query_scalar("SELECT title FROM tasks WHERE user_id = $1::uuid")
        .bind(ALICE)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(title, "From tool-ok");
    for (id, want) in [
        (&missing, "Tool ID and action required".to_owned()),
        (&unknown, "Tool not found: nope".to_owned()),
        (&unknown_fn, "Tool not found: tasks.nope".to_owned()),
        (
            &off_tool,
            "The Mail (IMAP, POP3, SMTP) module is switched off on this install, so its tools are not available. Do not retry; an admin turns it on in Settings → Modules.".to_owned(),
        ),
        (
            &off_module,
            "The Mail (IMAP, POP3, SMTP) module is switched off on this install, so this automation does not run.".to_owned(),
        ),
    ] {
        let (status, error, _) = execution(&pool, id).await;
        assert_eq!((status.as_str(), error.as_deref()), ("error", Some(want.as_str())));
        assert_eq!(failure(&pool, id).await.0.as_deref(), Some(want.as_str()));
    }
}

/// The default chat model on a fake provider, which records its requests.
async fn chat_model(pool: &PgPool) -> Arc<Mutex<Vec<Value>>> {
    let (url, chats) = fake_model().await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
         VALUES ('chat-model', 'custom-openai', 'chat-model', $1, $2::jsonb, true, true, true)",
    )
    .bind(format!("{url}/v1"))
    .bind(json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
                 "dataPolicy": {"hosting": "cloud"}}).to_string())
    .execute(pool)
    .await
    .unwrap();
    chats
}

/// `projectPath`: the folder becomes the session's project before the turn,
/// for a root and a direct worker; an environment that covers the path bounds
/// it instead. A refused folder fails the run with the reason and starts no
/// agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_agent_hooks_run_in_their_project_folder() {
    let (_pg, _url, pool) = common::start_pg().await;
    users(&pool).await;
    let chats = chat_model(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let at = |name: &str| base.join(name).to_string_lossy().into_owned();
    for folder in ["root", "allowed/repo", "granted/repo", "outside"] {
        std::fs::create_dir_all(base.join(folder)).unwrap();
    }
    let environment = json!([{
        "id": "e", "name": "e", "userId": ALICE, "workspaceId": null, "backend": "host",
        "hostIdentity": true, "roots": [at("granted")], "enabled": true, "revision": 1,
    }]);
    for (key, value, kind) in [
        ("workspace.rootPath", at("root"), "string"),
        (
            "workspace.additionalPaths",
            json!([at("allowed")]).to_string(),
            "json",
        ),
        (
            "security.executionEnvironments",
            environment.to_string(),
            "json",
        ),
    ] {
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, 'test')",
        )
        .bind(key)
        .bind(value)
        .bind(kind)
        .execute(&pool)
        .await
        .unwrap();
    }
    let _state = bound_state(&pool);
    let spawn = async |name: &str, folder: &Value, orchestrated: bool| {
        let config =
            json!({"agentPrompt": "x", "orchestrated": orchestrated, "projectPath": folder});
        let id = hook(&pool, ALICE, name, "spawn_agent", &config).await;
        fire(&pool).await;
        let (status, error, _) = execution(&pool, &id).await;
        let context: Option<String> = sqlx::query_scalar(
            "SELECT s.context::text FROM hooks h JOIN sessions s ON s.id = h.session_id WHERE h.id = $1::uuid",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let context: Value = context.map_or(Value::Null, |c| serde_json::from_str(&c).unwrap());
        (status, error, context)
    };

    for (name, folder, orchestrated) in [
        ("orchestrated", at("allowed/repo"), true),
        ("direct", at("allowed/repo"), false),
        ("environment", at("granted/repo"), true),
    ] {
        let (status, error, context) = spawn(name, &json!(folder), orchestrated).await;
        assert_eq!((status.as_str(), error), ("success", None), "{name}");
        assert_eq!(context["projectPath"], json!(folder), "{name}");
        assert_eq!(context["devMode"], json!(true), "{name}");
        assert_eq!(context["projectName"], json!("repo"), "{name}");
    }
    let prompt = chats.lock().unwrap()[0].to_string();
    assert!(
        prompt.contains(&format!("WORKSPACE: Root is {}", at("allowed/repo"))),
        "{prompt}"
    );
    // The direct worker's last write may still follow its first model call.
    idle(&pool).await;

    let agents = async || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM agents")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = agents().await;
    for (name, folder, why) in [
        (
            "outside",
            json!(at("outside")),
            "is outside this workspace's files",
        ),
        ("gone", json!(at("allowed/gone")), "does not exist"),
        ("gone-env", json!(at("granted/gone")), "does not exist"),
        ("relative", json!("repo"), "must be an absolute folder path"),
        ("number", json!(1), "must be an absolute folder path"),
    ] {
        let (status, error, context) = spawn(name, &folder, true).await;
        assert_eq!(status, "error", "{name}");
        assert!(
            error.as_deref().is_some_and(|e| e.contains(why)),
            "{name}: {error:?}"
        );
        assert_eq!(context.get("projectPath"), None, "{name}");
    }
    assert_eq!(agents().await, before, "a refused folder starts no agent");
    // An empty field is no project.
    let (status, error, context) = spawn("empty", &json!(""), true).await;
    assert_eq!((status.as_str(), error), ("success", None));
    assert_eq!(context.get("projectPath"), None);
}

/// Two folders a hook may use, and one chat session of Alice.
async fn two_folders(pool: &PgPool, base: &std::path::Path) -> (String, [String; 2]) {
    let at = |name: &str| base.join(name).to_string_lossy().into_owned();
    for folder in ["root", "allowed/one", "allowed/two"] {
        std::fs::create_dir_all(base.join(folder)).unwrap();
    }
    for (key, value, kind) in [
        ("workspace.rootPath", at("root"), "string"),
        (
            "workspace.additionalPaths",
            json!([at("allowed")]).to_string(),
            "json",
        ),
    ] {
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, 'test')",
        )
        .bind(key)
        .bind(value)
        .bind(kind)
        .execute(pool)
        .await
        .unwrap();
    }
    exec(
        pool,
        &format!(
            "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES
               ('{ALICE}', 'filesystem', 'write', 'ALLOW');"
        ),
    )
    .await;
    let session = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, channel_type, channel_id) VALUES ($1::uuid, 'webchat', 'c') RETURNING id::text",
    )
    .bind(ALICE)
    .fetch_one(pool)
    .await
    .unwrap();
    (session, [at("allowed/one"), at("allowed/two")])
}

/// A due hook of Alice that works in `folder`, in the given session.
async fn folder_hook(
    pool: &PgPool,
    session: &str,
    prompt: &str,
    folder: &str,
    orchestrated: bool,
) -> String {
    let config =
        json!({"agentPrompt": prompt, "orchestrated": orchestrated, "projectPath": folder});
    let id = hook(pool, ALICE, prompt, "spawn_agent", &config).await;
    sqlx::query("UPDATE hooks SET session_id = $2::uuid WHERE id = $1::uuid")
        .bind(&id)
        .bind(session)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// Wait until `done` holds, for a minute at most.
async fn until(mut done: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_mins(1), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

/// Wait until no agent runs.
async fn idle(pool: &PgPool) {
    until(async || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM agents WHERE status::text = 'running'")
            .fetch_one(pool)
            .await
            .unwrap()
            == 0
    })
    .await;
}

/// Runs queued in one session each take their own folder when they start:
/// one that waits does not move the turn before it, and a direct worker
/// waits for its place too. The worker really works there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_runs_each_work_in_their_own_folder() {
    let (_pg, _url, pool) = common::start_pg().await;
    users(&pool).await;
    let chats = chat_model(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (session, [one, two]) = two_folders(&pool, &base).await;
    // An agent's end reaches its row well after its turn is over.
    exec(
        &pool,
        "CREATE FUNCTION late_end() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN PERFORM pg_sleep(1); RETURN NEW; END $$;
         CREATE TRIGGER late_end BEFORE UPDATE ON agents FOR EACH ROW
           WHEN (OLD.status = 'running' AND NEW.status <> 'running')
           EXECUTE FUNCTION late_end();",
    )
    .await;
    let _state = bound_state(&pool);
    let env = Arc::new(Env::new());

    // Both are admitted in the same tick; whichever runs first is slow.
    let first = folder_hook(&pool, &session, "SLOW run A", &one, true).await;
    let second = folder_hook(&pool, &session, "SLOW run B", &two, true).await;
    let mut runs = cron::tick(&pool, &env, Utc::now()).await.unwrap();
    until(async || !chats.lock().unwrap().is_empty()).await;
    // A direct run of a third hook arrives while a turn is at work.
    let direct = folder_hook(&pool, &session, "WRITE run C", &one, false).await;
    runs.extend(cron::tick(&pool, &env, Utc::now()).await.unwrap());
    for run in runs {
        tokio::time::timeout(Duration::from_mins(2), run)
            .await
            .unwrap()
            .unwrap();
    }
    for id in [&first, &second, &direct] {
        let (status, error, _) = execution(&pool, id).await;
        assert_eq!((status.as_str(), error), ("success", None));
    }
    for (run, folder) in [("SLOW run A", &one), ("SLOW run B", &two)] {
        let seen = chats.lock().unwrap().clone();
        let request = seen
            .iter()
            .find(|c| {
                c["messages"]
                    .as_array()
                    .and_then(|m| m.last())
                    .is_some_and(|m| m.to_string().contains(run))
            })
            .unwrap()
            .to_string();
        assert!(
            request.contains(&format!("WORKSPACE: Root is {folder}")),
            "{run}: {request}"
        );
    }
    until(async || base.join("allowed/one/made.txt").exists()).await;
    assert!(!base.join("allowed/two/made.txt").exists());
    idle(&pool).await;
}

/// A running pipeline keeps the session's folder; runs that overlap in the
/// same folder do not get in each other's way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_pipeline_keeps_the_sessions_folder() {
    let (_pg, _url, pool) = common::start_pg().await;
    users(&pool).await;
    chat_model(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (session, [one, two]) = two_folders(&pool, &base).await;
    let _state = bound_state(&pool);

    let overlapping = [
        folder_hook(&pool, &session, "overlap A", &one, false).await,
        folder_hook(&pool, &session, "overlap B", &one, false).await,
        folder_hook(&pool, &session, "overlap C", &one, true).await,
    ];
    fire(&pool).await;
    for id in &overlapping {
        let (status, error, _) = execution(&pool, id).await;
        assert_eq!((status.as_str(), error), ("success", None));
    }
    idle(&pool).await;

    sqlx::query(
        "INSERT INTO pipelines (root_agent_id, session_id, user_id, title, type, status)
         VALUES ('r', $1::uuid, $2::uuid, 't', 'test', 'running')",
    )
    .bind(&session)
    .bind(ALICE)
    .execute(&pool)
    .await
    .unwrap();
    let resumable = "INSERT INTO pipeline_checkpoints (pipeline_id, node_key, state) SELECT id, 'a', '{}' FROM pipelines";
    for (i, orchestrated) in [true, false].into_iter().enumerate() {
        exec(&pool, "DELETE FROM pipeline_checkpoints").await;
        for (status, checkpoint, folder, want) in [
            ("running", false, &two, "error"),
            ("awaiting_approval", false, &two, "error"),
            ("paused", false, &two, "error"),
            // Nothing to resume from: the folder is free.
            ("failed", false, &two, "success"),
            ("running", false, &two, "success"),
            ("stopped", true, &one, "error"),
            ("failed", true, &one, "error"),
        ] {
            if checkpoint {
                exec(&pool, "DELETE FROM pipeline_checkpoints").await;
                exec(&pool, resumable).await;
            }
            exec(&pool, &format!("UPDATE pipelines SET status = '{status}'")).await;
            let name = format!("{status} {checkpoint} {want} {i}");
            let id = folder_hook(&pool, &session, &name, folder, orchestrated).await;
            exec(
                &pool,
                &format!(
                    "UPDATE hooks SET max_executions = 1, cooldown_ms = 3600000 WHERE id = '{id}'"
                ),
            )
            .await;
            fire(&pool).await;
            let (got, error, _) = execution(&pool, &id).await;
            assert_eq!(got, want, "{name}: {error:?}");
            // A run its session was too busy for is not counted.
            let (runs, last): (i32, bool) = sqlx::query_as(
                "SELECT execution_count, last_executed_at IS NOT NULL FROM hooks WHERE id = $1::uuid",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                (runs, last),
                (i32::from(want == "success"), want == "success"),
                "{name}"
            );
            if want == "error" {
                assert!(
                    error.is_some_and(|e| e.contains("still working in another folder")),
                    "{name}"
                );
            }
            idle(&pool).await;
        }
        // Back to the first folder for the next round, and a refused folder
        // is a failed run that counts.
        exec(&pool, "UPDATE pipelines SET status = 'completed'").await;
        let id = folder_hook(&pool, &session, &format!("back {i}"), &one, orchestrated).await;
        fire(&pool).await;
        assert_eq!(execution(&pool, &id).await.0, "success");
        idle(&pool).await;
        let gone = format!("{one}/gone");
        let id = folder_hook(&pool, &session, &format!("gone {i}"), &gone, orchestrated).await;
        fire(&pool).await;
        assert_eq!(execution(&pool, &id).await.0, "error");
        let runs: i32 = sqlx::query_scalar("SELECT execution_count FROM hooks WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(runs, 1);
    }
    // Another spelling of the folder the session has is the same folder.
    let alias = format!(
        "{}/alias",
        std::path::Path::new(&one).parent().unwrap().display()
    );
    std::os::unix::fs::symlink(&one, &alias).unwrap();
    sqlx::query("UPDATE sessions SET context = context || jsonb_build_object('projectPath', $2::text) WHERE id = $1::uuid")
        .bind(&session)
        .bind(&alias)
        .execute(&pool)
        .await
        .unwrap();
    exec(&pool, "UPDATE pipelines SET status = 'paused'").await;
    let id = folder_hook(&pool, &session, "alias", &one, true).await;
    fire(&pool).await;
    let (status, error, _) = execution(&pool, &id).await;
    assert_eq!((status.as_str(), error), ("success", None));
    idle(&pool).await;
    exec(&pool, "UPDATE pipelines SET status = 'completed'").await;
    let id = folder_hook(&pool, &session, "after", &two, true).await;
    fire(&pool).await;
    let (status, error, _) = execution(&pool, &id).await;
    assert_eq!((status.as_str(), error), ("success", None));
}

/// A routine works in its owner's default workspace, on the models set there,
/// as a turn and as a direct worker. A model named in the routine wins, and
/// one the workspace sets but nobody can use fails the run with its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_routine_runs_on_the_models_of_its_workspace() {
    const HOME: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
    let (_pg, _url, pool) = common::start_pg().await;
    users(&pool).await;
    let chats = chat_model(&pool).await;
    let root = tempfile::tempdir().unwrap();
    exec(
        &pool,
        &format!(
            "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.rootPath', '{}', 'string', 'test');
             INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools)
               SELECT 'ws-model', provider, 'ws-model', endpoint, metadata, true, true FROM model_config WHERE name = 'chat-model';
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('{HOME}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) VALUES ('{HOME}', 'role', 'general', 'primary', 'ws-model');",
            root.path().display()
        ),
    )
    .await;
    let _state = bound_state(&pool);
    let run = async |name: &str, more: Value| {
        let mut config = json!({"agentPrompt": format!("ROUTINE-{name}")});
        config
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let id = hook(&pool, ALICE, name, "spawn_agent", &config).await;
        fire(&pool).await;
        idle(&pool).await;
        execution(&pool, &id).await
    };
    for (name, more, model) in [
        ("TURN", json!({"orchestrated": true}), "ws-model"),
        ("DIRECT", json!({}), "ws-model"),
        (
            "BACKGROUND",
            json!({"agentTopic": "background"}),
            "ws-model",
        ),
        ("NAMED", json!({"agentModel": "chat-model"}), "chat-model"),
    ] {
        let (status, error, _) = run(name, more).await;
        assert_eq!((status.as_str(), error), ("success", None), "{name}");
        let asked = async || {
            let seen = chats.lock().unwrap();
            let found = seen.iter().find(|c| {
                c["messages"]
                    .to_string()
                    .contains(&format!("ROUTINE-{name}"))
            });
            found.map(|c| c["model"].clone())
        };
        until(async || asked().await.is_some()).await;
        assert_eq!(asked().await, Some(json!(model)), "{name}");
    }
    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'ws-model'",
    )
    .await;
    for (name, orchestrated) in [("OFF-TURN", true), ("OFF-DIRECT", false)] {
        let (status, error, result) = run(name, json!({"orchestrated": orchestrated})).await;
        assert_eq!(status, "error", "{name}: {result}");
        assert!(
            error.as_deref().is_some_and(|e| e.contains(
                "uses the model 'ws-model' for the role 'general', but it is turned off"
            )),
            "{name}: {error:?}"
        );
    }
    assert!(
        !json!(*chats.lock().unwrap())
            .to_string()
            .contains("ROUTINE-OFF")
    );
}
