//! The native tool groups of an agent turn (a32da77c) against a throwaway
//! migrated Postgres and a fake OpenAI-compatible provider: a root turn's
//! tool calls run through the tool middleware instead of the "not available
//! on this backend yet" stub, `knowledge` embeds its query with the
//! install's embedding model and its query prefix, and the judged groups
//! refuse a host the egress policy denies, with the audit row.
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::turn_tools::{AgentRef, Turn, executor};
use octipus_api::{AppState, router};
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const CHAT: &str = "cccccccc-0000-4000-8000-000000000001";
const STUB: &str = "not available on this backend yet";
const QUERY_PREFIX: &str = "search_query: ";

/// A fake OpenAI-compatible provider: chat calls answer the scripted
/// messages in order (then plain text), embedding calls one vector per input.
struct Fake {
    root: String,
    chats: Arc<Mutex<Vec<Value>>>,
    embeds: Arc<Mutex<Vec<Value>>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

fn sse(chunks: &[Value]) -> String {
    let mut out: String = chunks
        .iter()
        .map(|c| format!("data: {c}\n\n"))
        .collect::<Vec<_>>()
        .concat();
    out.push_str("data: [DONE]\n\n");
    out
}

impl Fake {
    async fn start(script: Vec<Value>) -> Self {
        use axum::response::IntoResponse;
        let chats: Arc<Mutex<Vec<Value>>> = Arc::default();
        let embeds: Arc<Mutex<Vec<Value>>> = Arc::default();
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let (rec, erec) = (Arc::clone(&chats), Arc::clone(&embeds));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                    let (rec, script) = (Arc::clone(&rec), Arc::clone(&script));
                    async move {
                        rec.lock().unwrap().push(body.clone());
                        let msg = script
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_else(|| json!({"content": "done"}));
                        let calls = msg.get("tool_calls").cloned();
                        let finish = if calls.is_some() { "tool_calls" } else { "stop" };
                        let usage =
                            json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12});
                        let model = body["model"].clone();
                        if body["stream"] == json!(true) {
                            let chunk = |delta: Value, finish: Value| {
                                json!({"id": "c1", "object": "chat.completion.chunk", "created": 0, "model": model,
                                       "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                            };
                            let mut delta = json!({"role": "assistant", "content": msg["content"]});
                            if let Some(c) = &calls {
                                let indexed: Vec<Value> = c
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .enumerate()
                                    .map(|(i, t)| {
                                        let mut t = t.clone();
                                        t["index"] = json!(i);
                                        t
                                    })
                                    .collect();
                                delta["tool_calls"] = json!(indexed);
                            }
                            let mut tail = chunk(json!({}), Value::Null);
                            tail["choices"] = json!([]);
                            tail["usage"] = usage;
                            let body =
                                sse(&[chunk(delta, Value::Null), chunk(json!({}), json!(finish)), tail]);
                            ([("content-type", "text/event-stream")], body).into_response()
                        } else {
                            let mut message = json!({"role": "assistant", "content": msg["content"]});
                            if let Some(c) = calls {
                                message["tool_calls"] = c;
                            }
                            axum::Json(json!({"id": "c1", "object": "chat.completion", "created": 0, "model": model,
                                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                                "usage": usage}))
                            .into_response()
                        }
                    }
                }),
            )
            .route(
                "/v1/embeddings",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                    let erec = Arc::clone(&erec);
                    async move {
                        erec.lock().unwrap().push(body.clone());
                        let n = body["input"].as_array().map_or(0, Vec::len);
                        let data: Vec<Value> = (0..n)
                            .map(|i| json!({"object": "embedding", "index": i, "embedding": [0.1, 0.2, 0.3]}))
                            .collect();
                        axum::Json(json!({"object": "list", "data": data, "model": body["model"],
                                          "usage": {"prompt_tokens": 3, "total_tokens": 3}}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        Self {
            root,
            chats,
            embeds,
            stop: Some(stop),
        }
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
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

/// Alice, her workspace and chat, her session token, the workspace root and
/// the two model rows on `fake`: the default chat model and the embedder.
async fn seed(pool: &PgPool, fake: &Fake, root: &std::path::Path) {
    exec(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind) VALUES
               ('{CHAT}', '{ALICE}', '{WS_A}', 'webchat', 'c1', 'chat');"
        ),
    )
    .await;
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": ALICE, "username": "alice", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("alice"))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
    setting(
        pool,
        "workspace.rootPath",
        &root.to_string_lossy(),
        "string",
    )
    .await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
         VALUES ('chat-model', 'custom-openai', 'chat-model', $1, $2::jsonb, true, true, true)",
    )
    .bind(format!("{}/v1", fake.root))
    .bind(
        json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
               "dataPolicy": {"hosting": "cloud"}})
        .to_string(),
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, topics, topic_roles)
         VALUES ('embedder', 'ollama', 'nomic-embed-text', $1, $2::jsonb, true, ARRAY['embedding'], '{\"embedding\": \"primary\"}')",
    )
    .bind(&fake.root)
    .bind(
        json!({"embedPrefixes": {"query": QUERY_PREFIX, "document": "search_document: "}})
            .to_string(),
    )
    .execute(pool)
    .await
    .unwrap();
}

fn env() -> HashMap<String, String> {
    HashMap::from([(
        "MASTER_KEY".to_owned(),
        "test-only-master-key-0123456789abcdef".to_owned(),
    )])
}

fn state(pool: &PgPool) -> Arc<AppState> {
    Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into()])
            .with_native(Native::new(pool.clone(), env())),
    )
}

async fn chat(app: &Router, message: &str) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/chat")
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"message": message, "sessionId": CHAT}).to_string(),
        ))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn call(id: &str, name: &str, args: &Value) -> Value {
    json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}})
}

/// The tool results the model was sent back, by call id.
fn tool_results(request: &Value) -> HashMap<String, String> {
    request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .map(|m| {
            let content = match &m["content"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (
                m["tool_call_id"].as_str().unwrap_or_default().to_owned(),
                content,
            )
        })
        .collect()
}

/// A root turn's calls to `knowledge`, `tasks` and `shell` (registered,
/// reached by name on the lazy path) run natively through the middleware:
/// real results, one run-log row each, and the knowledge query embedded by
/// the bound model with its query prefix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_root_turn_runs_native_tool_groups() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("k1", "knowledge__search_knowledge", &json!({"query": "where is the plan", "mode": "semantic"})),
        call("t1", "tasks__list_tasks", &json!({})),
        call("s1", "shell__run", &json!({"command": "echo native-shell"})),
    ]})])
    .await;
    seed(&pool, &fake, root.path()).await;
    let app = router(state(&pool));

    let (status, body) = chat(&app, "search the knowledge base and my todo list").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    assert!(chats.len() >= 2, "no second model call: {body}");
    let results = tool_results(&chats[1]);
    assert_eq!(results.len(), 3, "{results:?}");
    for (id, text) in &results {
        assert!(!text.contains(STUB), "{id} answered the stub: {text}");
        assert!(!text.starts_with("Tool not found"), "{id}: {text}");
    }
    assert!(results["s1"].contains("native-shell"), "{}", results["s1"]);
    assert!(results["t1"].contains("tasks"), "{}", results["t1"]);

    let embeds = fake.embeds.lock().unwrap().clone();
    assert_eq!(
        embeds.first().map(|e| e["input"].clone()),
        Some(json!([format!("{QUERY_PREFIX}where is the plan")])),
        "{embeds:?}"
    );
    assert_eq!(embeds[0]["model"], "nomic-embed-text");
    // One `tool:after` run-log row per dispatch.
    let logged: Vec<String> = sqlx::query_scalar(
        "SELECT subject_id FROM run_events WHERE run_id = $1::uuid AND event = 'tool_call' ORDER BY subject_id",
    )
    .bind(CHAT)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        logged,
        [
            "knowledge__search_knowledge",
            "shell__run",
            "tasks__list_tasks"
        ]
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

fn turn() -> Turn {
    Turn {
        agent: AgentRef::Fixed("agent-1".into()),
        user_id: ALICE.into(),
        session_id: CHAT.into(),
        workspace_id: Some(WS_A.into()),
        role: "general".into(),
        root: false,
        topic: Some("general".into()),
        model_name: Some("chat-model".into()),
        funding: Some("own".into()),
        trigger: "user".into(),
    }
}

/// Under an active `security.egressPolicy` the judged groups refuse a
/// denied host before any connection and audit it; every group of the item
/// is served by the turn's executor (no stub), `data` without a scratch
/// database answering why not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn judged_groups_refuse_a_denied_host_and_audit_it() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    setting(
        &pool,
        "security.egressPolicy",
        &json!({"rules": [{"action": "deny", "host": "denied.example"}]}).to_string(),
        "json",
    )
    .await;
    setting(
        &pool,
        "permissions.rules",
        &json!({"allow": ["git(*)", "github(*)", "data(*)"]}).to_string(),
        "json",
    )
    .await;
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("t.csv"), "a,b\n1,x\n").unwrap();
    let state = state(&pool);
    let run = executor(&state, turn()).await.unwrap();

    for name in [
        "git__status",
        "github__list_issues",
        "browser__navigate",
        "imagegen__generate_image",
        "vision__view_image",
        "shell__run",
        "knowledge__search_knowledge",
        "tasks__list_tasks",
        "data__csv_query",
        "filesystem__read_file",
    ] {
        assert!(
            run(name, json!({})).is_some(),
            "{name} has no native executor"
        );
    }
    assert!(run("companion__list_sessions", json!({})).is_none());

    let refused = run(
        "git__clone",
        json!({"url": "https://denied.example/o/r.git", "path": "r"}),
    )
    .unwrap()
    .await
    .unwrap_err();
    assert!(refused.contains("denied.example"), "{refused}");
    let mut audited = 0;
    for _ in 0..50 {
        audited = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action = 'permission_denied' AND resource_type = 'egress'
               AND resource_id = 'denied.example:443' AND details->>'path' = 'git' AND user_id = $1",
        )
        .bind(ALICE)
        .fetch_one(&pool)
        .await
        .unwrap();
        if audited > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(audited, 1);

    let csv = run(
        "data__csv_query",
        json!({"path": "t.csv", "query": "select * from data"}),
    )
    .unwrap()
    .await
    .unwrap();
    assert!(csv.contains(octipus_tools::data::NO_SCRATCH), "{csv}");
    drop(fake);
    pool.close().await;
    drop(pg);
}
