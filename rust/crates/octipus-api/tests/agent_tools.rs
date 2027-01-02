//! The native tool groups of an agent turn (a32da77c) against a throwaway
//! migrated Postgres and a fake OpenAI-compatible provider: a root turn's
//! tool calls run through the tool middleware instead of the "not available
//! on this backend yet" stub, `knowledge` embeds its query with the
//! install's embedding model and its query prefix, and the judged groups
//! refuse a host the egress policy denies, with the audit row.
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "agent_tools/aside.rs"]
mod aside;
use crate::common;
#[path = "agent_tools/full_traces.rs"]
mod full_traces;
#[path = "agent_tools/project_folder.rs"]
mod project_folder;
#[path = "agent_tools/protection.rs"]
mod protection;
#[path = "agent_tools/questions.rs"]
mod questions;
#[path = "agent_tools/skills.rs"]
mod skills;
#[path = "agent_tools/steering.rs"]
mod steering;
#[path = "agent_tools/unattended.rs"]
mod unattended;
#[path = "agent_tools/workspace_deletion.rs"]
mod workspace_deletion;
#[path = "agent_tools/workspace_models.rs"]
mod workspace_models;
#[path = "agent_tools/workspace_project.rs"]
mod workspace_project;
#[path = "agent_tools/workspace_reading.rs"]
mod workspace_reading;
#[path = "agent_tools/workspace_skills.rs"]
mod workspace_skills;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use chrono::TimeDelta;
use octipus_api::pipeline::Native;
use octipus_api::turn_tools::{AgentRef, Turn, executor};
use octipus_api::{AppState, router};
use octipus_security::tokens::session_cache_key;
use octipus_tools::mcp_client::bridge;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const CHAT: &str = "cccccccc-0000-4000-8000-000000000001";
const STUB: &str = "not available on this backend yet";
const QUERY_PREFIX: &str = "search_query: ";
const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
/// Decision calls the fake Ollama answered (one per question).
static DECIDES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A fake OpenAI-compatible provider: chat calls answer the scripted
/// messages in order (then plain text), embedding calls one vector per input.
struct Fake {
    root: String,
    chats: Arc<Mutex<Vec<Value>>>,
    embeds: Arc<Mutex<Vec<Value>>>,
    images: Arc<Mutex<Vec<Value>>>,
    /// One permit lets one reply with `hold` go.
    release: Arc<tokio::sync::Semaphore>,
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
    #[allow(clippy::too_many_lines)] // Three endpoints share one recorded provider.
    async fn start(script: Vec<Value>) -> Self {
        use axum::response::IntoResponse;
        let chats: Arc<Mutex<Vec<Value>>> = Arc::default();
        let embeds: Arc<Mutex<Vec<Value>>> = Arc::default();
        let images: Arc<Mutex<Vec<Value>>> = Arc::default();
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let (rec, erec) = (Arc::clone(&chats), Arc::clone(&embeds));
        let irec = Arc::clone(&images);
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let held = Arc::clone(&release);
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                    let (rec, script) = (Arc::clone(&rec), Arc::clone(&script));
                    let held = Arc::clone(&held);
                    async move {
                        rec.lock().unwrap().push(body.clone());
                        // The first entry whose `when` (if any) is in the
                        // request's last message; `delay_ms` holds the reply,
                        // `hold` holds it until the test releases it, `status`
                        // is an error instead of one.
                        let last = body["messages"]
                            .as_array()
                            .and_then(|m| m.last())
                            .map(Value::to_string)
                            .unwrap_or_default();
                        let msg = {
                            let mut script = script.lock().unwrap();
                            script
                                .iter()
                                .position(|e| {
                                    e.get("when")
                                        .and_then(Value::as_str)
                                        .is_none_or(|w| last.contains(w))
                                })
                                .and_then(|i| script.remove(i))
                        }
                        .unwrap_or_else(|| json!({"content": "done"}));
                        if let Some(ms) = msg.get("delay_ms").and_then(Value::as_u64) {
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                        }
                        if msg["hold"] == true {
                            held.acquire().await.unwrap().forget();
                        }
                        if let Some(code) = msg.get("status").and_then(Value::as_u64) {
                            let code = StatusCode::from_u16(code.try_into().unwrap()).unwrap();
                            return (code, axum::Json(json!({"error": {"message": "scripted"}})))
                                .into_response();
                        }
                        let mut calls = msg.get("tool_calls").cloned();
                        // `$CHILD`: the id in the spawn reply just received.
                        if let Some(c) = &mut calls
                            && let Some(id) = last.split(r#"dispatchId=\""#).nth(1).and_then(|s| s.get(..36))
                        {
                            *c = serde_json::from_str(&c.to_string().replace("$CHILD", id)).unwrap();
                        }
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
            )
            // Ollama's decision stand-in (local-decision.ts): `/api/show`
            // marks the model local; `/api/chat` answers one letter whose
            // logprobs say "false" for a passage marked IRRELEVANT.
            .route(
                "/api/show",
                axum::routing::post(|| async { axum::Json(json!({"model_info": {}})) }),
            )
            .route(
                "/api/chat",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
                    let user = body["messages"][1]["content"].as_str().unwrap_or_default();
                    // Only decision questions: other tests share this static.
                    if user.contains("QUESTION: Passage ") {
                        DECIDES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let state = user
                        .strip_prefix("STATE:\n")
                        .and_then(|s| s.split("\n\nQUESTION: Passage ").next())
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or_default();
                    let n = user
                        .split("QUESTION: Passage ")
                        .nth(1)
                        .and_then(|s| s.split(' ').next())
                        .unwrap_or_default();
                    let irrelevant = state["passages"][n]
                        .as_str()
                        .is_some_and(|p| p.contains("IRRELEVANT"));
                    let (a, b) = if irrelevant { (0.05_f64, 0.95_f64) } else { (0.95, 0.05) };
                    axum::Json(json!({"message": {"role": "assistant", "content": "A"},
                        "logprobs": [{"token": "A", "logprob": a.ln(), "top_logprobs": [
                            {"token": "A", "logprob": a.ln()}, {"token": "B", "logprob": b.ln()}]}]}))
                }),
            )
            .route(
                "/images/generations",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                    // A prompt with "inline" gets the bytes, any other a URL.
                    let data = if body["prompt"].as_str().is_some_and(|p| p.contains("inline")) {
                        json!({"b64_json": TINY_PNG})
                    } else {
                        json!({"url": "https://denied.example/image.png"})
                    };
                    irec.lock().unwrap().push(body);
                    async move { axum::Json(json!({ "data": [data] })) }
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
            images,
            release,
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
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools, topics, topic_roles)
         VALUES ('chat-model', 'custom-openai', 'chat-model', $1, $2::jsonb, true, true, true,
                 ARRAY['build', 'everyday', 'verify', 'research'],
                 '{\"build\": \"primary\", \"everyday\": \"primary\", \"verify\": \"primary\", \"research\": \"primary\"}')",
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
    state_with_env(pool, env())
}

fn state_with_env(pool: &PgPool, env: HashMap<String, String>) -> Arc<AppState> {
    Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into(), "tools".into()])
            .with_native(Native::new(pool.clone(), env)),
    )
}

async fn chat(app: &Router, message: &str) -> (StatusCode, Value) {
    request(
        app,
        "POST",
        "/api/chat",
        json!({"message": message, "sessionId": CHAT}),
    )
    .await
}

async fn request(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    request_in(app, "", method, path, body).await
}

/// [`request`] with `workspace` selected; the user's default when empty.
async fn request_in(
    app: &Router,
    workspace: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let body = if method == "GET" {
        String::new()
    } else {
        body.to_string()
    };
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
        .header("x-octipus-workspace", workspace)
        // The native pipeline buffers only a body of known length.
        .header("content-length", body.len())
        .body(Body::from(body))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// Deletes Alice's workspace `id` as she agrees to it, with `selected` as the
/// workspace of the requests.
async fn delete_workspace(app: &Router, selected: &str, id: &str) {
    let path = format!("/api/me/workspaces/{id}");
    let preview = format!("{path}/deletion");
    let (_, shown) = request_in(app, selected, "GET", &preview, Value::Null).await;
    let agreed = json!({"digest": shown["digest"], "name": shown["name"]});
    let (status, body) = request_in(app, selected, "DELETE", &path, agreed).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    deleted(app, selected, id).await;
}

/// Wait until the deletion that was agreed to is done.
async fn deleted(app: &Router, selected: &str, id: &str) {
    let path = format!("/api/me/workspaces/{id}/deletion");
    for _ in 0..600 {
        let (_, body) = request_in(app, selected, "GET", &path, Value::Null).await;
        assert_eq!(body["left"], json!([]), "{body}");
        if body["state"] == "done" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{id} is still being deleted");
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

/// `/plan` promises that nothing is changed: neither by a tool's own call, a
/// near-miss name nor a script.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_mode_refuses_every_way_to_change_a_file() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let write = json!({"path": "planned.txt", "content": "no"});
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("direct", "filesystem__write_file", &write),
        call("near", "write_file", &write),
        call("script", "codemode", &json!({"code": format!("return await tools.filesystem__write_file({write});")})),
        call("read", "filesystem__list_directory", &json!({"path": "."})),
    ]})])
    .await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        &format!("UPDATE sessions SET context = coalesce(context, '{{}}') || '{{\"planMode\":true}}' WHERE id = '{CHAT}'"),
    )
    .await;
    let (status, body) = chat(&router(state(&pool)), "write planned.txt").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    assert!(
        !chats[0]["tools"]
            .to_string()
            .contains("filesystem__write_file")
    );
    let results = tool_results(&chats[1]);
    for id in ["direct", "near", "script"] {
        assert!(!results[id].contains(STUB), "{id}: {}", results[id]);
    }
    assert!(
        results["script"].contains("plan mode"),
        "{}",
        results["script"]
    );
    assert!(
        !results["read"].contains("plan mode"),
        "{}",
        results["read"]
    );
    let written: Vec<_> = walkdir(root.path())
        .into_iter()
        .filter(|p| p.ends_with("planned.txt"))
        .collect();
    assert!(written.is_empty(), "{results:?}");

    // A pipeline stage of the same conversation runs an approved plan.
    for (stage, refused) in [(false, true), (true, false)] {
        let _scope = stage
            .then(|| octipus_api::turn_tools::stage_scope("agent-1", "pipe-1", None, None, None));
        let run = executor(&state(&pool), turn()).await.unwrap();
        let out = run("filesystem__write_file", write.clone()).unwrap().await;
        let text = out.unwrap_or_else(|e| e);
        assert_eq!(text.contains("plan mode"), refused, "stage {stage}: {text}");
    }
    pool.close().await;
    drop(pg);
}

/// A root turn's calls to `knowledge`, `tasks` and `shell` (registered,
/// reached by name on the lazy path) run natively through the middleware:
/// real results, one run-log row each, and the knowledge query embedded by
/// the bound model with its query prefix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_root_turn_runs_native_tool_groups() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "I look in both places.", "tool_calls": [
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
    // What the model wrote beside its calls stays in the chat's activity.
    let said: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM messages WHERE session_id = $1::uuid AND metadata->>'kind' = 'progress'",
    )
    .bind(CHAT)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(said, ["I look in both places."]);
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

/// Forwarded mail cannot use the root agent's general-purpose tools.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn email_turn_refuses_tools_outside_its_allowlist() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("write", "filesystem__write_file", &json!({
            "path": "email-untrusted.txt",
            "content": "untrusted write",
        })),
    ]})])
    .await;
    seed(&pool, &fake, root.path()).await;
    let app = router(state(&pool));

    let (status, body) = request(
        &app,
        "POST",
        "/api/chat",
        json!({"message": "Read this mail", "channel": "email", "sessionId": CHAT}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    assert!(chats.len() >= 2, "{body}");
    let declared = chats[0]["tools"].as_array().unwrap();
    assert!(!declared.is_empty());
    assert!(declared.iter().all(|tool| matches!(
        tool["function"]["name"].as_str(),
        Some(
            "websearch__search" | "knowledge__search_product_docs" | "knowledge__read_product_doc"
        )
    )));
    assert!(tool_results(&chats[1]).contains_key("write"));
    assert!(!root.path().join("email-untrusted.txt").exists());
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn pipeline_owner_updates_a_paused_profile_inside_the_session_root() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let repo = root
        .path()
        .join("users")
        .join(ALICE)
        .join("workspaces/default/files");
    std::fs::create_dir_all(&repo).unwrap();
    let id: String = sqlx::query_scalar(
        "INSERT INTO pipelines (root_agent_id, session_id, user_id, workspace_id, title, type, status)
         VALUES ('test-root', $1::uuid, $2::uuid, $3::uuid, 'Test', 'test', 'paused')
         RETURNING id::text",
    )
    .bind(CHAT).bind(ALICE).bind(WS_A).fetch_one(&pool).await.unwrap();
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    ));
    let uri = format!("/api/pipelines/{id}/permission-profile");
    let body = json!({"confirmed":true, "profile":{"repoPath":repo}});
    for _ in 0..2 {
        let (status, reply) = request(&app, "PUT", &uri, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["profile"]["executionScope"], "run");
    }
    let out = json!({"confirmed":true, "profile":{"repoPath":"/"}});
    let (status, reply) = request(&app, "PUT", &uri, out).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
    sqlx::query("UPDATE pipelines SET status = 'running' WHERE id = $1::uuid")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let (status, reply) = request(&app, "PUT", &uri, body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    let stored: String =
        sqlx::query_scalar("SELECT metadata::text FROM pipelines WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let metadata: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(metadata["permissionProfile"]["approvedBy"], ALICE);
    assert_eq!(metadata["permissionProfileHistory"], json!([]));
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn repo_scan_indexes_curated_sources_and_removes_an_emptied_guide() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let repo = root
        .path()
        .join("users")
        .join(ALICE)
        .join("workspaces/default/files/project");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("package.json"),
        r#"{"name":"native-scan","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("AGENTS.md"),
        "# Guide\n\nCurated project instructions.",
    )
    .unwrap();
    std::fs::write(repo.join("main.js"), "const internalCode = 1;").unwrap();
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    ));
    let path = "/api/workspace/repos/scan";
    let (status, body) = request(&app, "POST", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["repos"][0]["id"].as_str().unwrap();
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT metadata->>'source' FROM embeddings WHERE repo_id = $1::uuid ORDER BY 1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(sources, ["repo-agents", "repo-map"]);
    let calls = fake.embeds.lock().unwrap().len();
    assert!(calls >= 2);
    let (status, body) = request(&app, "POST", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fake.embeds.lock().unwrap().len(), calls);
    std::fs::write(repo.join("AGENTS.md"), "").unwrap();
    let (status, body) = request(&app, "POST", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM embeddings WHERE repo_id = $1::uuid AND metadata->>'source' = 'repo-agents'",
    )
    .bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(remaining, 0);
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn recurring_task_rejects_an_unowned_channel_target() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    ));
    let (status, body) = request(
        &app,
        "POST",
        "/api/recurring-tasks",
        json!({
            "name":"Notify a channel", "cronExpression":"0 12 * * *", "actionType":"spawn_agent",
            "actionConfig":{"notifyChannels":["slack:unowned"]}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM hooks WHERE user_id = $1::uuid")
        .bind(ALICE)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn companion_owner_can_authorize_start_and_pause_a_project_session() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let repo = root
        .path()
        .join("users")
        .join(ALICE)
        .join("workspaces/default/files/project");
    std::fs::create_dir_all(&repo).unwrap();
    let brief = repo.join("brief.md");
    std::fs::write(&brief, "Local project brief").unwrap();
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    ));
    let (status, goal) = request(
        &app,
        "POST",
        "/api/companion/goals",
        json!({
            "requestKey":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "title":"Native companion",
            "request":"Run a bounded project task",
            "outcome":"Project session exists",
            "acceptanceCriteria":["Project scope preserved"],
            "attachments":[{"path":brief,"protectionLevel":3}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{goal}");
    assert_eq!(goal["attachments"][0]["path"], json!(brief));
    assert_eq!(goal["protectionLevel"], 3);
    let id = goal["id"].as_str().unwrap();
    let uri = format!("/api/companion/goals/{id}");
    let (status, authorized) = request(
        &app,
        "PUT",
        &format!("{uri}/authorization"),
        json!({
            "expectedRevision":goal["revision"],"profile":{"executionScope":"run","repoPath":repo}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{authorized}");
    assert_eq!(authorized["executionPolicy"]["approvedBy"], ALICE);

    let action = |path| {
        json!({
            "requestKey":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            "expectedRevision":authorized["revision"], "projectPath":path
        })
    };
    let sessions = format!("{uri}/sessions");
    let (status, rejected) = request(&app, "POST", &sessions, action("/")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{rejected}");
    let (status, started) = request(&app, "POST", &sessions, action(repo.to_str().unwrap())).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let sid = started["sessionId"].as_str().unwrap();
    let context: String =
        sqlx::query_scalar("SELECT context::text FROM sessions WHERE id = $1::uuid")
            .bind(sid)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&context).unwrap()["projectPath"],
        json!(repo)
    );
    let id: String = sqlx::query_scalar(
        "INSERT INTO pipelines (root_agent_id, session_id, user_id, workspace_id, title, type, status)
         VALUES ('test-root', $1::uuid, $2::uuid, $3::uuid, 'Test', 'test', 'running')
         RETURNING id::text",
    )
    .bind(sid).bind(ALICE).bind(WS_A).fetch_one(&pool).await.unwrap();
    let (status, paused) = request(
        &app,
        "POST",
        &format!("{uri}/control"),
        json!({
            "sessionId":sid, "state":"paused"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    let stage: String =
        sqlx::query_scalar("SELECT status::text FROM pipelines WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stage, "stopped");
    let revision: i64 =
        sqlx::query_scalar("SELECT revision::bigint FROM companion_goals WHERE id = $1::uuid")
            .bind(goal["id"].as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    let evidence: String = sqlx::query_scalar(
        "INSERT INTO verification_evidence (session_id, kind, passed)
         VALUES ($1::uuid, 'pre_verify', true) RETURNING id::text",
    )
    .bind(sid)
    .fetch_one(&pool)
    .await
    .unwrap();
    let completion = json!({
        "expectedRevision":revision,"state":"completed",
        "evidence":[{"criterionIndex":0,"evidenceId":evidence,"summary":"Project scope verified"}],
    });
    let (status, blocked) = request(&app, "PATCH", &uri, completion.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{blocked}");
    assert_eq!(blocked["error"], "An owned pipeline has not completed");
    sqlx::query("UPDATE pipelines SET status = 'completed' WHERE id = $1::uuid")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE companion_actions SET status = 'completed' WHERE session_id = $1::uuid")
        .bind(sid)
        .execute(&pool)
        .await
        .unwrap();
    let (status, completed) = request(&app, "PATCH", &uri, completion).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["completionEvidence"][0]["evidenceId"], evidence);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Lazy lookup preserves the root role boundary even when middleware permits
/// the group. A malformed native call must not prevent the next valid call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_fallback_rejects_unregistered_tools_and_recovers_from_invalid_input() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("g", "git__status", &json!({})),
        call("gh", "github__issue_list", &json!({"repo": "denied.example/o/r"})),
        call("eval", "browser__evaluate", &json!({"pageId": "p", "script": "document.title"})),
        call("b", "browser__open", &json!({"url": "https://denied.example/"})),
        call("describe", "describe_tool", &json!({"name": "browser__open"})),
        call("d", "data__csv_query", &json!({"path": "missing.csv", "query": "select 1"})),
        call("bad", "filesystem__read_file", &json!({})),
        call("ok", "tasks__list_tasks", &json!({})),
    ]})])
    .await;
    seed(&pool, &fake, root.path()).await;
    setting(
        &pool,
        "permissions.rules",
        &json!({"allow": ["git(*)", "github(*)", "browser(*)", "data(*)"]}).to_string(),
        "json",
    )
    .await;
    setting(
        &pool,
        "security.egressPolicy",
        &json!({"rules": [{"action": "deny", "host": "denied.example"}]}).to_string(),
        "json",
    )
    .await;
    let app = router(state(&pool));
    let (status, _) = request(
        &app,
        "POST",
        "/api/tools/browser/tools/evaluate/execute",
        json!({"args": {"pageId": "p", "script": "document.title"}}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, catalog) = request(&app, "GET", "/api/tools/all", json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{catalog}");
    let handlers = catalog["tools"].as_array().unwrap();
    assert!(
        handlers
            .iter()
            .any(|entry| entry["name"] == "browser__open")
    );
    assert!(
        !handlers
            .iter()
            .any(|entry| entry["name"] == "browser__evaluate")
    );
    let (status, body) = chat(&app, "exercise tool lookup").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    assert!(chats.len() >= 2, "{chats:?}");
    let results = tool_results(&chats[1]);
    for (id, name) in [
        ("g", "git__status"),
        ("gh", "github__issue_list"),
        ("eval", "browser__evaluate"),
        ("d", "data__csv_query"),
    ] {
        let text = &results[id];
        assert!(
            text.starts_with(&format!("Tool not found: {name}. ")),
            "{text}"
        );
    }
    assert!(results["b"].contains("denied.example"), "{}", results["b"]);
    assert!(results["describe"].contains("Open a new browser page"));
    assert!(results["bad"].contains("path"), "{}", results["bad"]);
    assert!(results["ok"].contains("tasks"), "{}", results["ok"]);
    assert!(fake.images.lock().unwrap().is_empty());
    assert!(!results["bad"].contains(STUB));
    assert!(!results["bad"].starts_with("Tool not found"));
    let logged: Vec<String> = sqlx::query_scalar(
        "SELECT subject_id FROM run_events WHERE run_id = $1::uuid AND event = 'tool_call'",
    )
    .bind(CHAT)
    .fetch_all(&pool)
    .await
    .unwrap();
    // Unknown tools and missing required arguments never execute a handler.
    assert_eq!(logged.len(), 2);
    assert!(logged.iter().any(|name| name == "browser__open"));
    assert!(logged.iter().any(|name| name == "tasks__list_tasks"));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Exercise the other factory through REST, including its background run and
/// teardown, rather than calling the registry directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rest_worker_runs_native_tools_and_query_embedding() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("s", "shell__run", &json!({"command": "echo native-worker"})),
        call("t", "tasks__list_tasks", &json!({})),
        call("k", "knowledge__search_knowledge", &json!({"query": "worker query", "mode": "hybrid"})),
        call("g", "git__status", &json!({})),
        call("im", "imagegen__generate_image", &json!({"prompt": "no configured image model"})),
    ]})]).await;
    seed(&pool, &fake, root.path()).await;
    let app_state = state(&pool);
    let app = router(Arc::clone(&app_state));
    let (status, body) = request(
        &app,
        "POST",
        "/api/agents",
        json!({"sessionId": CHAT, "model": "chat-model", "message": "run tool checks"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap();
    let path = format!("/api/agents/{id}");
    let completed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (status, body) = request(&app, "GET", &path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["status"] == "completed" || body["status"] == "failed" {
                break body;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    // Always stop/remove the worker, including on timeout, before assertions.
    if completed.is_ok() {
        // A client that reads on finds its place in the stored events.
        let events = async |after: &Value| {
            let path = format!("{path}/events?after={after}");
            request(&app, "GET", &path, Value::Null).await.1
        };
        let live = events(&json!(0)).await;
        assert_eq!(live["source"], "live");
        let seen = live["events"].as_array().unwrap().clone();
        assert!(seen.len() > 3, "{live}");
        // Events are written behind the run: forget only once they are all in.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let written: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM agent_events WHERE agent_id = $1")
                        .bind(id)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                if usize::try_from(written).unwrap_or(0) >= seen.len() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the run's events were not written");
        // As the server does by itself after a while.
        assert_eq!(app_state.forget_finished_agents(TimeDelta::minutes(1)), 1);
        assert_eq!(app_state.forget_finished_agents(TimeDelta::zero()), 0);
        let stored = events(&seen[1]["seq"]).await;
        assert_eq!(stored["source"], "persisted");
        let stored = stored["events"].as_array().unwrap();
        assert_eq!(stored.len(), seen.len() - 2);
        assert_eq!(stored[0]["data"], seen[2]["data"]);
        let text = json!({"message": "again"});
        let again = request(&app, "POST", &format!("{path}/message"), text).await;
        assert_eq!(again.1["error"], "Agent not found");
    } else {
        request(&app, "DELETE", &path, Value::Null).await;
    }
    let completed = completed.expect("REST worker did not finish");
    assert_eq!(completed["status"], "completed", "{completed}");
    let chats = fake.chats.lock().unwrap().clone();
    assert!(chats.len() >= 2, "{chats:?}");
    let results = tool_results(&chats[1]);
    assert_eq!(results.len(), 5, "{results:?}");
    assert!(results["s"].contains("native-worker"), "{}", results["s"]);
    assert!(results["t"].contains("tasks"), "{}", results["t"]);
    assert!(!results["k"].contains(STUB), "{}", results["k"]);
    for (id, name) in [("g", "git__status"), ("im", "imagegen__generate_image")] {
        let text = &results[id];
        assert!(
            text.starts_with(&format!("Tool not found: {name}. ")),
            "{text}"
        );
    }
    let embeds = fake.embeds.lock().unwrap().clone();
    assert_eq!(embeds.len(), 1, "{embeds:?}");
    assert_eq!(
        embeds[0]["input"],
        json!([format!("{QUERY_PREFIX}worker query")])
    );
    assert_eq!(embeds[0]["model"], "nomic-embed-text");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// An image a turn draws goes with the reply and stays on the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_the_turn_draws_is_attached_to_the_answer() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("im", "imagegen__generate_image", &json!({"prompt": "inline dot"})),
    ]})])
    .await;
    seed(&pool, &fake, root.path()).await;
    setting(
        &pool,
        "permissions.rules",
        &json!({"allow": ["imagegen(*)"]}).to_string(),
        "json",
    )
    .await;
    exec(
        &pool,
        "INSERT INTO model_config (name, provider, model_id, is_enabled, topics, topic_roles)
         VALUES ('image-model', 'litellm', 'test-image', true, ARRAY['image_generation'],
                 '{\"image_generation\": \"primary\"}')",
    )
    .await;
    let mut vars = env();
    vars.insert("LITELLM_URL".into(), fake.root.clone());
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["chat".into(), "sessions".into()])
            .with_native(Native::new(pool.clone(), vars)),
    ));

    let (status, body) = chat(&app, "draw a dot").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let media = &body["media"];
    assert_eq!(media.as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(media[0]["kind"], "image");
    let path = media[0]["path"].as_str().unwrap();
    assert!(std::path::Path::new(path).is_file(), "{path}");

    let stored: String = sqlx::query_scalar(
        "SELECT (metadata->'attachments')::text FROM messages WHERE role = 'assistant'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored[0]["type"], "image");
    assert_eq!(stored[0]["source"], "assistant");
    assert_eq!(stored[0]["path"], path);
    // The web reads it through the session's files.
    let url = format!("/api/sessions/{CHAT}/files?path={path}");
    let (status, file) = request(&app, "GET", &url, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{file}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A repeatable local dispatch benchmark: report elapsed time without a flaky
/// wall-clock threshold, and verify every iteration reached middleware.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_dispatch_benchmark_records_every_call() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let state = state(&pool);
    let run = executor(&state, turn()).await.unwrap();
    let start = std::time::Instant::now();
    for _ in 0..16 {
        let result = run("tasks__list_tasks", json!({})).unwrap().await.unwrap();
        assert!(result.contains("tasks"), "{result}");
    }
    println!("native tasks dispatch: 16 calls in {:?}", start.elapsed());
    let logged: i64 = sqlx::query_scalar("SELECT count(*) FROM run_events WHERE run_id = $1::uuid AND event = 'tool_call' AND subject_id = 'tasks__list_tasks'")
        .bind(CHAT).fetch_one(&pool).await.unwrap();
    assert_eq!(logged, 16);
    drop(fake);
    pool.close().await;
    drop(pg);
}

fn walkdir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|e| {
            let p = e.path();
            if p.is_dir() { walkdir(&p) } else { vec![p] }
        })
        .collect()
}

/// Review KI-C #2 (KI #32): a lane stage's tools work in the lane worktree,
/// not the shared tree: a relative write lands there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lane_stage_tools_work_in_the_lane_worktree_issue32() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let lane = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let state = state(&pool);
    let run = executor(&state, turn()).await.unwrap();
    {
        let _scope = octipus_api::turn_tools::stage_scope(
            "agent-1",
            "pipe-1",
            Some("item-1"),
            Some(&lane.path().to_string_lossy()),
            None,
        );
        let wrote = run(
            "filesystem__write_file",
            json!({"path": "lane.txt", "content": "in the lane"}),
        )
        .unwrap()
        .await
        .unwrap();
        let landed = lane.path().join("lane.txt");
        assert_eq!(
            std::fs::read_to_string(&landed).unwrap_or_default(),
            "in the lane",
            "{wrote}"
        );
    }
    let stray: Vec<_> = walkdir(root.path())
        .into_iter()
        .filter(|p| p.ends_with("lane.txt"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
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
        asked: octipus_api::turn_tools::Asked::Nobody,
        companion_revision: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_approval_waits_for_one_persisted_owner_response() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let state = state(&pool);
    let app = router(Arc::clone(&state));
    let tool = executor(&state, turn()).await.unwrap();
    let future = tool(
        "request_user_approval",
        json!({
            "summary":"Confirm a test choice","question":"Which option?","options":["A","B"]
        }),
    )
    .expect("approval tool installed");
    let answer = tokio::spawn(future);
    let id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, data) =
                request(&app, "GET", "/api/chat/approvals/pending", Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{data}");
            if let Some(id) = data["approvals"][0]["requestId"].as_str() {
                assert_eq!(data["approvals"][0]["kind"], "gate");
                assert_eq!(data["approvals"][0]["options"], json!(["A", "B"]));
                break id.to_owned();
            }
            assert!(
                !answer.is_finished(),
                "approval stopped before reaching the pending endpoint"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let (a, b) = tokio::join!(
        request(
            &app,
            "POST",
            "/api/chat/approve",
            json!({"requestId":id,"approved":true,"response":"A"})
        ),
        request(
            &app,
            "POST",
            "/api/chat/approve",
            json!({"requestId":id,"approved":false,"response":"B"})
        ),
    );
    assert_ne!(a.1["resolved"], b.1["resolved"]);
    let answer = tokio::time::timeout(Duration::from_secs(5), answer)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let value: Value = serde_json::from_str(&answer).unwrap();
    let row: (String, String, String) = sqlx::query_as(
        "SELECT status, response, resolved_by::text FROM agent_approvals WHERE id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(value["requestId"], id);
    assert_eq!(value["approved"], row.0 == "approved");
    assert_eq!(value["response"], row.1);
    assert_eq!(row.2, ALICE);
    let notification: String = sqlx::query_scalar(
        "SELECT body FROM notifications WHERE type = 'approval_required' AND metadata->>'requestId' = $1",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(notification, "Confirm a test choice\n\nWhich option?");
    let (_, pending) = request(&app, "GET", "/api/chat/approvals/pending", Value::Null).await;
    assert_eq!(pending, json!({"approvals":[]}));
    drop(pg);
}

/// Under an active `security.egressPolicy` the judged groups refuse a
/// denied host before any connection and audit it; every group of the item
/// is served by the turn's executor (no stub), `data` without a scratch
/// database answering why not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One policy/install exercises all five judges.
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
        &json!({"allow": ["git(*)", "github(*)", "browser(*)", "data(*)"]}).to_string(),
        "json",
    )
    .await;
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("t.csv"), "a,b\n1,x\n").unwrap();
    exec(
        &pool,
        "INSERT INTO model_config (name, provider, model_id, is_enabled, topics, topic_roles)
         VALUES ('image-model', 'litellm', 'test-image', true, ARRAY['image_generation'],
                 '{\"image_generation\": \"primary\"}')",
    )
    .await;
    let mut vars = env();
    vars.insert("LITELLM_URL".into(), fake.root.clone());
    let state = state_with_env(&pool, vars);
    let run = executor(&state, turn()).await.unwrap();

    for name in [
        "git__status",
        "github__issue_list",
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

    for (name, args) in [
        (
            "git__clone",
            json!({"url": "https://denied.example/o/r.git", "path": "r"}),
        ),
        ("github__issue_list", json!({"repo": "denied.example/o/r"})),
        ("browser__open", json!({"url": "https://denied.example/"})),
        (
            "vision__view_image",
            json!({"source": "https://denied.example/image.png"}),
        ),
        (
            "imagegen__generate_image",
            json!({"prompt": "test egress refusal"}),
        ),
    ] {
        let refused = run(name, args).unwrap().await.unwrap_err();
        // Image providers discard refused image URLs and report no image.
        // Its audit row below is the authoritative evidence of the denial.
        let expected = if name == "imagegen__generate_image" {
            "returned no image"
        } else {
            "denied.example"
        };
        assert!(refused.contains(expected), "{name}: {refused}");
        assert!(!refused.contains(STUB), "{name}: {refused}");
    }
    assert_eq!(fake.images.lock().unwrap().len(), 1);
    let mut audited: Vec<(String, String)> = Vec::new();
    for _ in 0..50 {
        audited = sqlx::query_as(
            "SELECT details->>'tool', details->>'path' FROM audit_log
             WHERE action = 'permission_denied' AND resource_type = 'egress'
               AND resource_id = 'denied.example:443' AND user_id = $1
             ORDER BY details->>'tool'",
        )
        .bind(ALICE)
        .fetch_all(&pool)
        .await
        .unwrap();
        if audited.len() == 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        audited,
        vec![
            ("browser".into(), "browser".into()),
            ("git".into(), "git".into()),
            ("github".into(), "github".into()),
            ("imagegen".into(), "fetch".into()),
            ("vision".into(), "fetch".into()),
        ]
    );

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

/// Review regressions: the knowledge embedder runs on the row it took its
/// prefixes from (Node's `resolveModel` passes that row's name, so usage is
/// logged under it), and an install whose account has execution
/// malformed environments, or whose tools carry extension hooks, refuses native tool
/// calls instead of running them on the host without them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_tools_pin_the_embedder_and_refuse_invalid_environments_and_hooks() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;

    let run = executor(&state(&pool), turn()).await.unwrap();
    let args = json!({"query": "pinned", "mode": "semantic"});
    let out = run("knowledge__search_knowledge", args).unwrap().await;
    assert!(!out.as_ref().is_err_and(|e| e.contains(STUB)), "{out:?}");
    let logged: Vec<String> =
        sqlx::query_scalar("SELECT model_name FROM cost_log WHERE session_id::text = $1")
            .bind(CHAT)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(logged, ["embedder"]);

    // A malformed entry must fail closed instead of running on the server.
    setting(
        &pool,
        "security.executionEnvironments",
        &json!([{"id": "env-1", "userId": ALICE, "workspaceId": null}]).to_string(),
        "json",
    )
    .await;
    let run = executor(&state(&pool), turn()).await.unwrap();
    let err = run("shell__run", json!({"command": "echo leaked"}))
        .unwrap()
        .await
        .unwrap_err();
    let issues: Value = serde_json::from_str(&err).unwrap();
    let paths: Vec<&Value> = issues
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["path"])
        .collect();
    assert_eq!(
        paths,
        [
            &json!([0, "name"]),
            &json!([0, "backend"]),
            &json!([0, "roots"])
        ]
    );
    exec(
        &pool,
        "DELETE FROM settings WHERE key = 'security.executionEnvironments'",
    )
    .await;

    // A trusted extension may hold `octi.hook` on the dispatch.
    setting(
        &pool,
        "extensions.trusted",
        &json!(["/ext"]).to_string(),
        "json",
    )
    .await;
    let run = executor(&state(&pool), turn()).await.unwrap();
    let err = run("tasks__list_tasks", json!({}))
        .unwrap()
        .await
        .unwrap_err();
    assert!(err.contains("extension hooks"), "{err}");
    // Neither refusal reached a handler.
    let ran: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM run_events WHERE run_id = $1::uuid AND event = 'tool_call' AND subject_id <> 'knowledge__search_knowledge'",
    )
    .bind(CHAT)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(ran, 0);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A maintenance session's delegated grant runs a mutating call through
/// dispatch (the pre-execution recheck keeps the `companion-goal` source),
/// and a changed `security.companionMaintenance` revokes it within the same
/// executor, as Node's `getConfig()` read per call does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn maintenance_grant_runs_and_is_revoked_within_one_executor() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let maint = tempfile::tempdir().unwrap();
    let maint_root = std::fs::canonicalize(maint.path()).unwrap();
    let config = json!({ "enabled": true, "userId": ALICE, "roots": [maint_root] });
    let runtime = octipus_tools::companion::maintenance_runtime(Some(&config), ALICE).unwrap();
    setting(
        &pool,
        "security.companionMaintenance",
        &config.to_string(),
        "json",
    )
    .await;
    exec(
        &pool,
        &format!(
            "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision)
               VALUES ('{ALICE}', '{WS_A}', true, 'repair', 4);
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state)
             VALUES ('77777777-7777-4777-8777-777777777777', '{ALICE}', '{WS_A}', gen_random_uuid(),
               't', 'r', 'o', '[\"c\"]', 'active');
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership)
               VALUES ('77777777-7777-4777-8777-777777777777', '{CHAT}', 'work', 'owner');
             UPDATE sessions SET context = jsonb_build_object('companionMaintenance',
               jsonb_build_object('binding', '{}', 'authorityRevision', 4)) WHERE id = '{CHAT}';",
            runtime.binding
        ),
    )
    .await;
    let run = executor(&state(&pool), turn()).await.unwrap();
    let out = run("shell__run", json!({"command": "mkdir -v maintained"}))
        .unwrap()
        .await;
    assert!(
        out.as_ref().is_ok_and(|o| o.contains("maintained")),
        "{out:?}"
    );
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT details->>'authorizationSource' FROM audit_log WHERE action = 'permission_granted'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(sources, ["companion-goal"]);

    // Another runtime is another binding: the same executor stops granting
    // once the change is published, without a new executor.
    let changed =
        json!({ "enabled": true, "userId": ALICE, "roots": [maint_root], "allowActivation": true });
    octipus_db::pubsub::publish(
        &pool,
        "settings:changed",
        &json!({ "key": "security.companionMaintenance", "value": changed }),
    )
    .await
    .unwrap();
    let mut refused = None;
    for _ in 0..100 {
        let out = run("shell__run", json!({"command": "mkdir -p after"}))
            .unwrap()
            .await;
        if let Err(e) = out {
            refused = Some(e);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let refused = refused.expect("the changed runtime must revoke the grant");
    assert!(refused.contains("Approval required"), "{refused}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A running executor follows live session selection, without falling back
/// to the server or another account when the selected profile is unavailable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one scenario, step by step
async fn one_executor_follows_environment_switches_and_refuses_unavailable_profiles() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let first = std::fs::canonicalize(first.path()).unwrap();
    let second = std::fs::canonicalize(second.path()).unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let profile = |id: &str, path: &std::path::Path, user: &str, enabled: bool| {
        json!({
            "id": id, "name": id, "userId": user, "workspaceId": null,
            "backend": "host", "hostIdentity": true, "roots": [path],
            "enabled": enabled, "authority": "account", "background": "automatic",
            "approval": "automatic", "revision": 1,
        })
    };
    setting(
        &pool,
        "security.executionEnvironments",
        &json!([
            profile("first", &first, ALICE, true),
            profile("second", &second, ALICE, true),
            profile("disabled", &first, ALICE, false),
            profile(
                "foreign",
                &second,
                "22222222-2222-4222-8222-222222222222",
                true
            ),
        ])
        .to_string(),
        "json",
    )
    .await;
    let state = state(&pool);
    let run = executor(&state, turn()).await.unwrap();
    for (id, expected) in [
        ("first", Some(&first)),
        ("second", Some(&second)),
        ("disabled", None),
        ("foreign", None),
        ("removed", None),
        ("first", Some(&first)),
    ] {
        sqlx::query("UPDATE sessions SET context = $1::jsonb WHERE id::text = $2")
            .bind(json!({"executionEnvironmentId": id}).to_string())
            .bind(CHAT)
            .execute(&pool)
            .await
            .unwrap();
        let out = run("shell__run", json!({"command": "pwd"})).unwrap().await;
        if let Some(path) = expected {
            let out = out.unwrap_or_else(|e| panic!("{id}: {e}"));
            let value: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(value["exitCode"], 0, "{id}: {out}");
            assert_eq!(
                value["stdout"].as_str().unwrap().trim(),
                path.to_str().unwrap()
            );
        } else {
            let err = out.unwrap_err();
            assert!(
                err.contains("removed, disabled or is unavailable"),
                "{id}: {err}"
            );
        }
    }
    let grants: Vec<String> = sqlx::query_scalar(
        "SELECT details->>'authorizationSource' FROM audit_log WHERE action = 'permission_granted' ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        grants,
        [
            "execution-environment:first:1",
            "execution-environment:second:1",
            "execution-environment:first:1"
        ]
    );
    // Until it propagates, a call may still run in it.
    // The account's last environment is deleted while the session still
    // selects it: the call fails instead of running on this server.
    setting(&pool, "security.executionEnvironments", "[]", "json").await;
    octipus_db::pubsub::publish(
        &pool,
        "settings:changed",
        &json!({ "key": "security.executionEnvironments", "value": [] }),
    )
    .await
    .unwrap();
    let mut refused = None;
    for _ in 0..100 {
        if let Err(e) = run("shell__run", json!({"command": "pwd"})).unwrap().await {
            refused = Some(e);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let err = refused.expect("a deleted environment must not fall back to the server");
    assert!(err.contains("removed, disabled or is unavailable"), "{err}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The detached-start reply of `spawn_child`.
const SPAWNED: &str = "Subagent started in the background";

/// Grant `role` the tool groups `ids` (`roles.tool_ids`).
async fn role_tools(pool: &PgPool, role: &str, ids: &Value) {
    sqlx::query(
        "INSERT INTO roles (role, tool_ids, system_prompt_template) VALUES ($1, $2::jsonb, 'x')
         ON CONFLICT (role) DO UPDATE SET tool_ids = EXCLUDED.tool_ids",
    )
    .bind(role)
    .bind(ids.to_string())
    .execute(pool)
    .await
    .unwrap();
}

/// The swarm child of `role` once it left `running`: its status and metadata.
async fn settled_child(pool: &PgPool, role: &str) -> (String, Value) {
    for _ in 0..300 {
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT status::text, metadata::text FROM agents WHERE role = $1 AND parent_agent_id IS NOT NULL",
        )
        .bind(role)
        .fetch_optional(pool)
        .await
        .unwrap();
        if let Some((status, meta)) = row
            && !matches!(status.as_str(), "running" | "idle")
        {
            let meta = meta.map_or(Value::Null, |m| serde_json::from_str(&m).unwrap());
            if meta["delegationAttempts"][0]["status"] != "running" {
                return (status, meta);
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the {role} child never settled");
}

/// Review 553448b9 #1 and #3: a child of a protected session runs on the
/// local model as its root does, and calls a tool of its role it does not
/// advertise (`shell__run`, reached by name) instead of `Tool not found`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swarm_child_follows_session_protection_and_runs_role_tools() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "content": "", "tool_calls": [
            call("cs", "shell__run", &json!({"command": "echo child-shell"})),
        ]}),
        json!({"when": "child-shell", "content": "CHILD-DONE"}),
        json!({"when": "PROTECT-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD run it"})),
        ]}),
        json!({"when": SPAWNED, "content": "ROOT-DONE"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools)
         VALUES ('local-model', 'custom-openai', 'local-model', $1, $2::jsonb, true, true)",
    )
    .bind(format!("{}/v1", fake.root))
    .bind(
        json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
               "dataPolicy": {"hosting": "local"}})
        .to_string(),
    )
    .execute(&pool)
    .await
    .unwrap();
    setting(
        &pool,
        "modules.enabled",
        &json!(["protection"]).to_string(),
        "json",
    )
    .await;
    exec(
        &pool,
        &format!("UPDATE sessions SET protection_level = 3 WHERE id = '{CHAT}'"),
    )
    .await;
    role_tools(&pool, "coding", &json!(["filesystem", "shell"])).await;
    let app = router(state(&pool));

    let (status, body) = chat(&app, "PROTECT-RUN delegate it").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (child, _) = settled_child(&pool, "coding").await;
    assert_eq!(child, "completed");
    let chats = fake.chats.lock().unwrap().clone();
    let models: Vec<&str> = chats.iter().map(|c| c["model"].as_str().unwrap()).collect();
    assert!(models.iter().all(|m| *m == "local-model"), "{models:?}");
    let shell = chats
        .iter()
        .find_map(|c| tool_results(c).remove("cs"))
        .expect("the child's tool result");
    assert!(shell.contains("child-shell"), "{shell}");
    assert!(!shell.starts_with("Tool not found"), "{shell}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The lane's backup may be the same model at another provider: a child whose
/// provider is down goes on there, not on the row that failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backup_with_the_same_model_id_runs_on_its_own_row() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "SPAWN-FAILS", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "research", "taskBrief": "MARK-FAILS look"})),
        ]}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    // Nothing listens at the primary's address.
    exec(
        &pool,
        r#"UPDATE model_config SET topic_roles = topic_roles - 'research' WHERE name = 'chat-model';
         INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools, topic_roles)
           SELECT v.name, provider, 'twin', coalesce(v.endpoint, m.endpoint), metadata, true, true, v.roles::jsonb
             FROM model_config m, (VALUES ('down', 'http://127.0.0.1:9/v1', '{"research": "primary"}'),
                                          ('up', NULL, '{"research": "backup"}')) v (name, endpoint, roles)
            WHERE m.name = 'chat-model';"#,
    )
    .await;
    role_tools(&pool, "research", &json!(["filesystem"])).await;
    let app = router(state(&pool));
    chat(&app, "SPAWN-FAILS now").await;
    let mut answered = false;
    for _ in 0..200 {
        answered = fake
            .chats
            .lock()
            .unwrap()
            .iter()
            .any(|c| c["model"] == "twin");
        if answered {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(answered, "the backup was never asked");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `spawn_child` with `fork`: the child's first request is the parent's last
/// one (same system message, same tools, the conversation so far) plus the
/// one fork-task message, and it runs to completion on its own node.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swarm_fork_continues_the_parents_conversation() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "FORK-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "FORK-CHILD check it", "fork": true})),
        ]}),
        json!({"when": "FORK-CHILD", "content": "FORK-DONE"}),
        json!({"when": SPAWNED, "content": "ROOT-DONE"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    role_tools(&pool, "coding", &json!(["filesystem", "shell"])).await;
    let app = router(state(&pool));

    let (status, body) = chat(&app, "FORK-RUN delegate it").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (child, _) = settled_child(&pool, "coding").await;
    assert_eq!(child, "completed");
    let chats = fake.chats.lock().unwrap().clone();
    let fork = chats
        .iter()
        .find(|c| c["messages"].to_string().contains("You are now a FORK"))
        .expect("the fork's request");
    let parent = &chats[0];
    assert_eq!(
        fork["messages"][0], parent["messages"][0],
        "same system message"
    );
    assert_eq!(fork["tools"], parent["tools"], "same tools");
    let sent = fork["messages"].to_string();
    assert!(sent.contains("FORK-RUN delegate it"), "{sent}");
    assert!(sent.contains("FORK-CHILD check it"), "{sent}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `toolsUsed`, `routedRoles` and `usage` count the turn's root and its child,
/// nothing else of the session, and only when asked. The request's `model`
/// is the root's: the child runs on its lane's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one database: the counted turn, then what is left out
async fn turn_diagnostics_cover_the_root_and_its_children() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "content": "", "tool_calls": [
            call("cs", "shell__run", &json!({"command": "echo child-shell"})),
        ]}),
        json!({"when": "child-shell", "content": "CHILD-DONE"}),
        json!({"when": "DIAG-RUN", "content": "", "tool_calls": [
            call("ok", "tasks__list_tasks", &json!({})),
            call("bad", "filesystem__read_file", &json!({"path": "missing.txt"})),
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD run it"})),
        ]}),
        json!({"when": SPAWNED, "content": "", "tool_calls": [
            call("col", "collect_children", &json!({})),
        ]}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools)
         SELECT 'root-model', provider, 'root-model', endpoint, metadata, true, true
           FROM model_config WHERE name = 'chat-model'",
    )
    .execute(&pool)
    .await
    .unwrap();
    role_tools(&pool, "coding", &json!(["filesystem", "shell"])).await;
    // Another agent at work in the session after this turn began.
    exec(
        &pool,
        &format!(
            "INSERT INTO messages (session_id, role, content, tool_name, agent_id, created_at)
               VALUES ('{CHAT}', 'tool', 'x', 'other__tool', 'other', now() + interval '1 hour');
             INSERT INTO cost_log (user_id, session_id, agent_id, model_name, input_tokens, output_tokens, total_cost, created_at)
               VALUES ('{ALICE}', '{CHAT}', 'other', 'other-model', 1000, 1000, 0, now() + interval '1 hour');"
        ),
    )
    .await;
    let app = router(state(&pool));
    let ask = |message: &str| {
        json!({"message": message, "sessionId": CHAT, "model": "root-model",
               "toolsUsed": true, "routedRoles": true, "usage": true})
    };

    let (status, body) = request(&app, "POST", "/api/chat", ask("DIAG-RUN delegate it")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["routedRoles"], json!(["coding"]), "{body}");
    // With the child's result the root is told to sum it up for the user.
    let last = fake.chats.lock().unwrap().last().unwrap().clone();
    let given = tool_results(&last)["col"].clone();
    assert!(given.contains("CHILD-DONE"), "{given}");
    assert!(given.trim_end().ends_with("saved in a file."), "{given}");
    assert_eq!(
        body["toolsUsed"],
        json!([
            "tasks__list_tasks",
            "filesystem__read_file",
            "spawn_child",
            "shell__run",
            "collect_children"
        ]),
        "{body}"
    );
    assert_eq!(
        body["usage"],
        json!({"inputTokens": 50, "outputTokens": 10, "totalTokens": 60, "modelCalls": 5,
               "toolCalls": 5, "toolErrors": 1, "models": ["root-model", "chat-model"]}),
        "{body}"
    );
    let failed: Vec<String> = sqlx::query_scalar(
        "SELECT tool_name FROM messages WHERE role = 'tool' AND metadata->>'isError' = 'true'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(failed, ["filesystem__read_file"]);

    // Counts of the second turn alone, without the calls its tools make to
    // other models (a `vision` row of the same agent); a command used nothing.
    exec(
        &pool,
        "CREATE FUNCTION look() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN INSERT INTO cost_log (user_id, session_id, agent_id, model_name, input_tokens, output_tokens, total_cost, request_type)
             VALUES (NEW.user_id, NEW.session_id, NEW.agent_id, 'eyes', 500, 500, 0, 'vision'); RETURN NULL; END $$;
         CREATE TRIGGER look AFTER INSERT ON cost_log FOR EACH ROW WHEN (NEW.request_type = 'chat') EXECUTE FUNCTION look();",
    )
    .await;
    let (_, body) = request(&app, "POST", "/api/chat", ask("thanks")).await;
    exec(&pool, "DROP TRIGGER look ON cost_log").await;
    assert_eq!(body["usage"]["models"], json!(["root-model"]), "{body}");
    assert_eq!(
        (&body["toolsUsed"], &body["routedRoles"]),
        (&json!([]), &json!([]))
    );
    assert_eq!(body["usage"]["modelCalls"], 1, "{body}");
    let (_, body) = request(&app, "POST", "/api/chat", ask("/help")).await;
    assert_eq!(
        body["usage"],
        json!({"inputTokens": 0, "outputTokens": 0, "totalTokens": 0, "modelCalls": 0,
               "toolCalls": 0, "toolErrors": 0, "models": []}),
        "{body}"
    );
    let (_, body) = chat(&app, "nothing asked").await;
    for field in ["toolsUsed", "routedRoles", "usage"] {
        assert!(body.get(field).is_none(), "{body}");
    }

    // A provider that reports no tokens, a vendor CLI's own tools: left out.
    exec(
        &pool,
        "CREATE FUNCTION mark() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN NEW.metadata := NEW.metadata || '{\"usageAvailable\": false}'; RETURN NEW; END $$;
         CREATE TRIGGER mark BEFORE INSERT ON cost_log FOR EACH ROW EXECUTE FUNCTION mark();",
    )
    .await;
    let (_, body) = request(&app, "POST", "/api/chat", ask("no counts")).await;
    assert!(body.get("usage").is_none(), "{body}");
    assert_eq!(body["toolsUsed"], json!([]), "{body}");
    exec(
        &pool,
        "CREATE OR REPLACE FUNCTION mark() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN NEW.metadata := NEW.metadata || '{\"provider\": \"cli\"}'; RETURN NEW; END $$;",
    )
    .await;
    let (_, body) = request(&app, "POST", "/api/chat", ask("own tools")).await;
    assert!(body.get("usage").is_none(), "{body}");
    assert!(body.get("toolsUsed").is_none(), "{body}");
    assert_eq!(body["routedRoles"], json!([]), "{body}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Review KI-C #1 (KI #67): a root turn of a level-2 session on a remote
/// model sends personal data as placeholders (instrumented.ts `prepare`) and
/// stores the reply with the real values back; at level 3 the remote call is
/// refused at provider dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_turn_pseudonymizes_at_provider_dispatch_issue67() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "PSEUDO-RUN", "content": "Done for [PERSON_1] at [EMAIL_1]."}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    setting(
        &pool,
        "modules.enabled",
        &json!(["protection"]).to_string(),
        "json",
    )
    .await;
    exec(
        &pool,
        &format!("UPDATE sessions SET protection_level = 2 WHERE id = '{CHAT}'"),
    )
    .await;
    let app = router(state(&pool));

    let (status, body) = chat(&app, "PSEUDO-RUN Anna Schmidt schreibt an anna@example.org").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    assert!(!chats.is_empty(), "{body}");
    for c in &chats {
        let sent = c["messages"].to_string();
        assert!(!sent.contains("Anna Schmidt"), "{sent}");
        assert!(!sent.contains("anna@example.org"), "{sent}");
    }
    assert!(
        chats[0]["messages"].to_string().contains("[PERSON_1]"),
        "{}",
        chats[0]["messages"]
    );
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM messages WHERE session_id = $1::uuid AND role = 'assistant'",
    )
    .bind(CHAT)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        stored
            .iter()
            .any(|m| m.contains("Done for Anna Schmidt at anna@example.org.")),
        "{stored:?} / {body}"
    );

    // Level 3 without `remoteAtLevel3`: no local row, so nothing leaves.
    exec(
        &pool,
        &format!("UPDATE sessions SET protection_level = 3 WHERE id = '{CHAT}'"),
    )
    .await;
    let before = fake.chats.lock().unwrap().len();
    let _ = chat(&app, "PSEUDO-RUN again").await;
    assert_eq!(fake.chats.lock().unwrap().len(), before);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Level 3 with `protection.remoteAtLevel3`: a local model names what
/// identifies someone, the API model gets placeholders, the answer the real
/// values. A local model that fails lets nothing out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn confidential_turn_is_anonymized_by_the_local_model_before_it_leaves() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    // The anonymizer's calls hold `<text>`; every one gets the same list.
    let list = || json!({"when": "<text>", "content": "{\"values\":[{\"type\":\"PERSON\",\"text\":\"Xiomara\"},{\"type\":\"ORG\",\"text\":\"Zephyrwerk\"}]}"});
    let mut script: Vec<Value> = std::iter::repeat_with(list).take(40).collect();
    script.push(json!({"when": "ANON-RUN", "content": "[PERSON_1] works at [ORG_1]."}));
    let fake = Fake::start(script).await;
    seed(&pool, &fake, root.path()).await;
    let modules = json!(["protection"]).to_string();
    setting(&pool, "modules.enabled", &modules, "json").await;
    setting(&pool, "protection.remoteAtLevel3", "true", "boolean").await;
    exec(
        &pool,
        &format!(
            "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools)
               SELECT 'local-model', provider, 'local-model', endpoint,
                      jsonb_set(metadata, '{{dataPolicy,hosting}}', '\"local\"'), true, true
               FROM model_config WHERE name = 'chat-model';
             UPDATE sessions SET protection_level = 3 WHERE id = '{CHAT}'"
        ),
    )
    .await;
    let app = router(state(&pool));

    let (status, body) = chat(&app, "ANON-RUN what does Xiomara do at Zephyrwerk?").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = |model: &str| -> Vec<String> {
        fake.chats
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c["model"] == model)
            .map(|c| c["messages"].to_string())
            .collect()
    };
    let (read, left) = (sent("local-model"), sent("chat-model"));
    assert!(read.iter().any(|m| m.contains("Xiomara")), "{read:?}");
    assert!(!left.is_empty(), "{body}");
    for m in &left {
        assert!(!m.contains("Xiomara") && !m.contains("Zephyrwerk"), "{m}");
    }
    assert!(left[0].contains("[PERSON_1]") && left[0].contains("[ORG_1]"));
    assert!(
        body.to_string().contains("Xiomara works at Zephyrwerk."),
        "{body}"
    );

    // The local model does not answer: nothing leaves.
    exec(
        &pool,
        "UPDATE model_config SET endpoint = 'http://127.0.0.1:9/v1' WHERE name = 'local-model'",
    )
    .await;
    let (_, body) = chat(&app, "ANON-RUN and Theodora?").await;
    assert_eq!(sent("chat-model").len(), left.len(), "{body}");
    let said = body.to_string();
    assert!(
        said.contains("local-model") && said.contains("nothing was sent"),
        "{body}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Review 553448b9 #2: a child that outlives its wall cap is stopped by the
/// timeout: its agent leaves `running` and its attempt is recorded failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swarm_child_timeout_stops_its_agent() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "delay_ms": 30_000, "content": "late"}),
        json!({"when": "SLOW-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD wait"})),
        ]}),
        json!({"when": SPAWNED, "content": "ROOT-DONE"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    // The smallest wall cap a level takes (10 s).
    setting(&pool, "swarm.levelDefaults.agent.wallMs", "10000", "number").await;
    let app = router(state(&pool));

    let (status, body) = chat(&app, "SLOW-RUN delegate it").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (child, meta) = settled_child(&pool, "coding").await;
    assert_eq!(child, "stopped", "{meta}");
    assert_eq!(meta["delegationAttempts"][0]["status"], "failed", "{meta}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Review 553448b9 (2nd): the wall cap fires while `open_attempt` waits on
/// the agent row (stalled by a trigger here); the dropped attempt's record is still
/// stored failed, not left `running`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swarm_child_dropped_during_attempt_persistence_is_failed() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "content": "never reached"}),
        json!({"when": "LOCK-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD wait"})),
        ]}),
        json!({"when": SPAWNED, "content": "ROOT-DONE"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    setting(&pool, "swarm.levelDefaults.agent.wallMs", "10000", "number").await;
    let app = router(state(&pool));

    // Stall `open_attempt`'s write (the record still `running`) past the
    // cap; the guard's later `failed` write waits on the row, then lands.
    sqlx::raw_sql(
        "CREATE FUNCTION stall_attempt() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.role = 'coding'
              AND NEW.metadata->'delegationAttempts'->0->>'status' = 'running' THEN
             PERFORM pg_sleep(14);
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER stall_attempt BEFORE UPDATE ON agents
           FOR EACH ROW EXECUTE FUNCTION stall_attempt();",
    )
    .execute(&pool)
    .await
    .unwrap();

    let (status, body) = chat(&app, "LOCK-RUN delegate it").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, meta) = settled_child(&pool, "coding").await;
    assert_eq!(meta["delegationAttempts"][0]["status"], "failed", "{meta}");
    let chats = fake.chats.lock().unwrap().clone();
    let child_called = chats.iter().any(|c| {
        c["messages"].as_array().is_some_and(|m| {
            m.iter()
                .any(|m| m["role"] == "user" && m["content"].to_string().contains("MARK-CHILD"))
        })
    });
    assert!(!child_called, "the stall did not hold open_attempt");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// C5 transfer (29c7ff8e): with an embedding model bound, a note save is
/// indexed natively with the document prefix, and its link suggestions are
/// ranked natively. Node is unreachable here (`127.0.0.1:1`), so nothing can
/// be handed over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notes_index_and_suggest_with_the_bound_embedder() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![]).await;
    seed(&pool, &fake, root.path()).await;
    // The production front: every cutover group, notes among them.
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    ));

    let mut ids = vec![];
    for (title, body) in [
        ("Alpha plan", "the alpha plan"),
        ("Beta plan", "the beta plan"),
    ] {
        let (status, saved) = request(
            &app,
            "POST",
            "/api/notes",
            json!({"title": title, "body": body}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["indexQueued"], true, "{saved}");
        ids.push(saved["note"]["id"].as_str().unwrap().to_owned());
    }
    // The deferred re-index runs once each note has been quiet for 5 s.
    let mut chunks = 0_i64;
    for _ in 0..60 {
        chunks = sqlx::query_scalar(
            "SELECT count(*) FROM embeddings WHERE purpose = 'note' AND source_id = ANY($1)",
        )
        .bind(ids.iter().map(|i| format!("note:{i}")).collect::<Vec<_>>())
        .fetch_one(&pool)
        .await
        .unwrap();
        if chunks == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(chunks, 2, "both notes indexed natively");
    let embeds = fake.embeds.lock().unwrap().clone();
    assert!(
        embeds
            .iter()
            .any(|e| e["input"] == json!(["search_document: the alpha plan"])),
        "{embeds:?}"
    );

    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/notes/{}/suggestions", ids[0]),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["suggestions"],
        json!([{"type": "note", "id": ids[1], "title": "Beta plan", "similarity": 1.0}]),
        "{body}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// KI #82 (and #69's long-chunk abstracts): `index_file` stores the
/// `background` model's abstract for a long chunk while a short chunk keeps
/// its own first 150 characters, and `search_knowledge` with two hits asks
/// the bound `decision` model (site `knowledge.relevance`) and drops only
/// the passage it confidently calls irrelevant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn knowledge_relevance_and_abstracts_use_the_bound_topic_models() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "Zebrafish husbandry", "content": "MODEL ABSTRACT about zebrafish care."}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, topics, topic_roles)
         VALUES ('summarizer', 'custom-openai', 'bg-model', $1, $2::jsonb, true, ARRAY['background'], '{\"background\": \"primary\"}'),
                ('decider', 'ollama', 'decide-model', $3, '{}'::jsonb, true, ARRAY['decision'], '{\"decision\": \"primary\"}')",
    )
    .bind(format!("{}/v1", fake.root))
    .bind(json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"}}).to_string())
    .bind(&fake.root)
    .execute(&pool)
    .await
    .unwrap();
    let long = format!(
        "Zebrafish husbandry guide. {}",
        "Water quality and feeding schedules matter. ".repeat(8)
    );
    let short = "IRRELEVANT zebrafish trivia.";
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("long.md"), &long).unwrap();
    std::fs::write(files.join("short.md"), short).unwrap();

    let run = executor(&state(&pool), turn()).await.unwrap();
    for file in ["long.md", "short.md"] {
        let out = run("knowledge__index_file", json!({"path": file}))
            .unwrap()
            .await;
        assert!(out.is_ok(), "{file}: {out:?}");
    }
    let abstracts: Vec<(String, Option<String>)> =
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                    "SELECT content, abstract FROM embeddings ORDER BY length(content) DESC",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                if rows.len() == 2 && rows.iter().all(|r| r.1.is_some()) {
                    break rows;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("abstracts were not written");
    assert_eq!(
        abstracts[0].1.as_deref(),
        Some("MODEL ABSTRACT about zebrafish care.")
    );
    assert_eq!(abstracts[1].1.as_deref(), Some(short));
    let summarized: Vec<Value> = fake.chats.lock().unwrap().clone();
    assert_eq!(summarized.len(), 1, "{summarized:?}");
    assert_eq!(summarized[0]["model"], "bg-model");
    assert_eq!(
        summarized[0]["messages"][0]["content"],
        "Summarize the following text in 1-2 sentences. Be concise and factual. Output only the summary."
    );

    let out = run(
        "knowledge__search_knowledge",
        json!({"query": "zebrafish", "mode": "keyword"}),
    )
    .unwrap()
    .await
    .unwrap();
    assert!(
        out.contains("MODEL ABSTRACT") || out.contains("husbandry"),
        "{out}"
    );
    assert!(!out.contains("IRRELEVANT"), "{out}");
    // Two hits, one question each: the drop came from the decision model.
    assert_eq!(DECIDES.load(std::sync::atomic::Ordering::SeqCst), 2);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// KI #69: a ghost wikilink with no note at its slug gets one similarity
/// guess. The candidates come from the note embeddings and the `background`
/// model adjudicates: its pick fills the edge with the score as confidence,
/// its `null` leaves the ghost, and a note later created at the exact slug
/// takes the guessed binding back.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn ghost_links_bind_by_the_background_models_guess_until_an_exact_note_exists() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "LINK TEXT:\\nOctipus Architecture", "content": "```json\n{\"match\": \"1\"}\n```"}),
        json!({"when": "LINK TEXT:\\nGardening tips", "content": "{\"match\": null}"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, topics, topic_roles)
         VALUES ('resolver', 'custom-openai', 'bg-model', $1, $2::jsonb, true, ARRAY['background'], '{\"background\": \"primary\"}')",
    )
    .bind(format!("{}/v1", fake.root))
    .bind(json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"}}).to_string())
    .execute(&pool)
    .await
    .unwrap();
    let state = state(&pool);
    // The router binds the install the note service embeds and guesses with.
    let _app = router(Arc::clone(&state));
    let run = executor(&state, turn()).await.unwrap();
    let write = |title: &str, body: &str| {
        run("notes__write_note", json!({"title": title, "body": body})).unwrap()
    };
    let overview: Value = serde_json::from_str(
        &write(
            "Octipus architecture overview",
            "How the services fit together.",
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let overview_id = overview["id"].as_str().unwrap().to_owned();
    write(
        "Weekly plan",
        "Read [[Octipus Architecture]] first, then [[Gardening tips]].",
    )
    .await
    .unwrap();
    let edge = |r: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (Option<String>, Option<f64>)>(
                "SELECT to_id::text, confidence::float8 FROM knowledge_links
                 WHERE to_ref = $1 AND origin = 'wikilink'",
            )
            .bind(r)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (bound, confidence) = edge("octipus-architecture").await;
    assert_eq!(
        bound.as_deref(),
        Some(overview_id.as_str()),
        "the guess binds the edge"
    );
    assert!(confidence.is_some_and(|c| c > 0.35), "{confidence:?}");
    assert_eq!(
        edge("gardening-tips").await,
        (None, None),
        "null leaves the ghost"
    );
    let asked: Vec<Value> = fake
        .chats
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c["model"] == "bg-model")
        .cloned()
        .collect();
    assert_eq!(asked.len(), 2, "one guess per ghost ref: {asked:?}");
    assert_eq!(asked[0]["temperature"], 0.0);
    assert!(
        asked[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("SECURITY RULES:"),
        "{}",
        asked[0]["messages"][0]
    );
    assert_eq!(
        asked[0]["messages"][1]["content"],
        "LINK TEXT:\nOctipus Architecture\n\nCANDIDATES:\n1. Octipus architecture overview"
    );

    let exact: Value = serde_json::from_str(
        &write("Octipus Architecture", "The canonical page.")
            .await
            .unwrap(),
    )
    .unwrap();
    let exact_id = exact["id"].as_str().unwrap().to_owned();
    assert_eq!(
        edge("octipus-architecture").await,
        (Some(exact_id), None),
        "an exact slug takes the guessed binding back"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// KI #66: the root's `remember_this`, `update_work_plan` and
/// `get_work_plan` run natively in a real turn: a fact quoted from the
/// owner's own message is judged and stored (an exact repeat is a NOOP, a
/// quote the owner never wrote is refused), and the work plan is saved on
/// the session and read back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_meta_tools_remember_and_track_the_work_plan() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fact = json!({"fact": "The user prefers tabs for indentation", "fact_type": "preference",
                      "quote": "I prefer tabs for indentation", "kind": "preference"});
    let fake = Fake::start(vec![
        json!({"content": "", "tool_calls": [
            call("r1", "remember_this", &fact),
            call("w1", "update_work_plan", &json!({"revision": 0, "title": "Tabs", "goal": "Use tabs",
                "summary": "start", "kind": "execution",
                "steps": [{"id": "s1", "title": "Reindent", "status": "working", "evidence": "started"}]})),
        ]}),
        json!({"content": "", "tool_calls": [
            call("r2", "remember_this", &fact),
            call("r3", "remember_this", &json!({"fact": "The user owns a red bicycle", "fact_type": "profile",
                "quote": "I own a red bicycle"})),
            call("g1", "get_work_plan", &json!({})),
        ]}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    let app = router(state(&pool));

    let (status, body) = chat(&app, "Please remember: I prefer tabs for indentation.").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    assert!(chats.len() >= 3, "{body}");
    let first = tool_results(&chats[1]);
    let second = tool_results(&chats[2]);
    let r1: Value = serde_json::from_str(&first["r1"]).unwrap();
    assert_eq!(r1["stored"], true, "{r1}");
    assert_eq!(r1["action"], "ADD");
    assert_eq!(r1["fact"], "The user prefers tabs for indentation");
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT id::text, content FROM memories WHERE user_id::text = $1")
            .bind(ALICE)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(r1["memory_id"], stored[0].0.as_str());
    let w1: Value = serde_json::from_str(&first["w1"]).unwrap();
    assert_eq!(w1["revision"], 1, "{w1}");
    assert_eq!(w1["kind"], "execution");
    assert_eq!(
        w1["changedSteps"],
        json!([{"id": "s1", "title": "Reindent", "status": "working"}])
    );

    let r2: Value = serde_json::from_str(&second["r2"]).unwrap();
    assert_eq!(
        r2,
        json!({"stored": false, "action": "NOOP", "reason": "already handled this fact earlier in the session"})
    );
    let r3: Value = serde_json::from_str(&second["r3"]).unwrap();
    assert_eq!(r3["stored"], false, "{r3}");
    assert!(
        r3["reason"]
            .as_str()
            .unwrap()
            .starts_with("quote not accepted ("),
        "{r3}"
    );
    let plan: Value = serde_json::from_str(&second["g1"]).unwrap();
    assert_eq!(plan["revision"], 1, "{plan}");
    assert_eq!(plan["current"]["steps"][0]["title"], "Reindent");
    let saved: Option<String> = sqlx::query_scalar(
        "SELECT metadata->'workPlan'->'current'->>'title' FROM sessions WHERE id::text = $1",
    )
    .bind(CHAT)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(saved.as_deref(), Some("Tabs"));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// KI #66 `fireMemoryUpdate`: after a root turn the owner's own message is
/// sent to the background extractor and a quoted fact is judged and stored;
/// a fact whose quote the owner never wrote is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_root_turn_learns_from_the_owners_own_words() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let facts = json!({"facts": [
        {"fact_type": "preference", "content": "The user prefers tabs for indentation",
         "confidence": 0.9, "kind": "preference", "quote": "I prefer tabs for indentation", "m": ["m1"]},
        {"fact_type": "profile", "content": "The user owns a red bicycle",
         "confidence": 0.9, "quote": "I own a red bicycle", "m": ["m1"]},
    ]});
    let fake = Fake::start(vec![
        json!({"when": "Today:", "content": facts.to_string()}),
        json!({"content": "Noted."}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        "UPDATE model_config SET topics = ARRAY['background'] WHERE name = 'chat-model'",
    )
    .await;
    let app = router(state(&pool));

    let (status, body) = chat(&app, "By the way, I prefer tabs for indentation.").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut stored: Vec<String> = Vec::new();
    for _ in 0..100 {
        stored = sqlx::query_scalar("SELECT content FROM memories WHERE user_id::text = $1")
            .bind(ALICE)
            .fetch_all(&pool)
            .await
            .unwrap();
        if !stored.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let rows: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT role::text, content, author_user_id::text, metadata::text FROM messages ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let n = fake.chats.lock().unwrap().len();
    assert_eq!(
        stored,
        vec!["The user prefers tabs for indentation".to_owned()],
        "{n} model calls; {rows:?}"
    );
    let asked = fake.chats.lock().unwrap().clone();
    let extractor = asked
        .iter()
        .find(|c| c.to_string().contains("Today:"))
        .expect("extractor called");
    assert!(
        extractor
            .to_string()
            .contains("[m1] By the way, I prefer tabs for indentation.")
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// What a turn writes about the assistant itself is listed on its session:
/// a remembered fact, a persona fact and a skill edit, each with an undo.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turns_changes_to_itself_are_listed_on_the_session() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("m1", "remember_this", &json!({"fact": "The user prefers tabs for indentation",
            "fact_type": "preference", "quote": "I prefer tabs for indentation"})),
        call("s1", "update_skill", &json!({"skill_id": "tabs", "content": "Use tabs."})),
    ]})])
    .await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skills (id, name, description, content, user_id)
             VALUES ('tabs', 'Indentation', 'How to indent', 'Use spaces.', '{ALICE}')"
        ),
    )
    .await;
    // The turn needs `chat` and `agents`, the listing and undo `sessions`.
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into(), "sessions".into()])
            .with_native(Native::new(pool.clone(), env())),
    ));

    let (status, body) = chat(&app, "Please remember: I prefer tabs for indentation.").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = fake
        .chats
        .lock()
        .unwrap()
        .get(1)
        .map(tool_results)
        .unwrap_or_default();
    // The persona is written through the profiles tool.
    let persona = "ffffffff-0000-4000-8000-000000000001";
    exec(
        &pool,
        &format!(
            "INSERT INTO profiles (id, user_id, name, category) VALUES ('{persona}', '{ALICE}', 'Octi', 'assistant')"
        ),
    )
    .await;
    setting(
        &pool,
        "permissions.rules",
        r#"{"allow": ["profiles(*)"]}"#,
        "json",
    )
    .await;
    // The profiles tool belongs to the People module.
    setting(&pool, "modules.enabled", r#"["people"]"#, "json").await;
    let tool = executor(&state(&pool), turn()).await.unwrap();
    let out = tool(
        "profiles__add_fact",
        json!({"id": persona, "key": "extra:0", "value": "Answers in one line"}),
    )
    .unwrap()
    .await;
    assert!(out.is_ok(), "{out:?}");
    let (status, listed) = request(
        &app,
        "GET",
        &format!("/api/sessions/{CHAT}/self-changes"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let mut lines: Vec<&str> = listed["changes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["summary"].as_str())
        .collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "Added to its persona: Answers in one line",
            "Remembered: The user prefers tabs for indentation",
            "Updated the skill: Indentation",
        ],
        "{results:?}"
    );
    for change in listed["changes"].as_array().unwrap() {
        let id = change["id"].as_str().unwrap();
        let uri = format!("/api/sessions/{CHAT}/self-changes/{id}/undo");
        let (status, body) = request(&app, "POST", &uri, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{change} {body}");
    }
    let left: (String, i64, i64) = sqlx::query_as(
        "SELECT (SELECT content FROM skills WHERE id = 'tabs'),
                (SELECT count(*) FROM memories WHERE valid_until IS NULL),
                (SELECT count(*) FROM profiles, jsonb_array_elements(facts) f
                  WHERE category = 'assistant' AND f->>'key' LIKE 'extra:%')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, ("Use spaces.".to_owned(), 0, 0));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// KI #66 `CompanionDispatcher.tick`: the owner's started session runs as a
/// delegated `monitor` turn and its receipt is saved; an expired lease turns
/// `unknown` and a delegation whose authority is gone is cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn companion_dispatch_runs_delegated_turns_and_keeps_its_journal() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "Reindented the project."})]).await;
    seed(&pool, &fake, root.path()).await;
    let repo = root
        .path()
        .join("users")
        .join(ALICE)
        .join("workspaces/default/files/project");
    std::fs::create_dir_all(&repo).unwrap();
    let st = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    );
    let app = router(Arc::clone(&st));
    let (status, goal) = request(
        &app,
        "POST",
        "/api/companion/goals",
        json!({"requestKey":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "title":"Tabs",
               "request":"Reindent with tabs", "outcome":"Tabs everywhere", "acceptanceCriteria":["No spaces"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{goal}");
    let uri = format!("/api/companion/goals/{}", goal["id"].as_str().unwrap());
    let (status, authorized) = request(
        &app,
        "PUT",
        &format!("{uri}/authorization"),
        json!({"expectedRevision":goal["revision"],"profile":{"executionScope":"run","repoPath":repo}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{authorized}");
    let (status, started) = request(
        &app,
        "POST",
        &format!("{uri}/sessions"),
        json!({"requestKey":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
               "expectedRevision":authorized["revision"], "projectPath":repo}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let sid = started["sessionId"].as_str().unwrap().to_owned();
    // Two journal rows Node's tick also settles: an expired lease and a
    // delegation under a settings revision that no longer exists.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind) VALUES
           ('22222222-2222-4222-8222-222222222222', '{ALICE}', '{WS_A}', 'webchat', 'c2', 'chat'),
           ('33333333-3333-4333-8333-333333333333', '{ALICE}', '{WS_A}', 'webchat', 'c3', 'chat');
         INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, status, lease_token, lease_until)
           VALUES ('{g}', gen_random_uuid(), '22222222-2222-4222-8222-222222222222', 'message_session', 'x',
                   'running', gen_random_uuid(), now() - interval '1 minute');
         INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, authority_settings_id, authority_revision)
           VALUES ('{g}', gen_random_uuid(), '33333333-3333-4333-8333-333333333333', 'message_session', 'y',
                   gen_random_uuid(), 7);",
        g = goal["id"].as_str().unwrap()
    )))
    .execute(&pool)
    .await
    .unwrap();

    let goal_id = goal["id"].as_str().unwrap();
    sqlx::query(
        "UPDATE sessions SET context = context || '{\"planMode\":true}'::jsonb,
                metadata = jsonb_build_object('workPlan', $2::jsonb)
          WHERE id = $1::uuid",
    )
    .bind(&sid)
    .bind(
        json!({
            "revision": 3, "previous": [],
            "current": {
                "id": "tabs-plan", "revision": 3, "kind": "proposal",
                "title": "Tabs", "goal": "Reindent the project", "steps": [],
                "updatedAt": "2026-01-01T00:00:00Z", "feedback": []
            }
        })
        .to_string(),
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE companion_goals SET token_budget = 1000 WHERE id = $1::uuid")
        .bind(goal_id)
        .execute(&pool)
        .await
        .unwrap();
    octipus_api::companion_dispatch::tick(&st).await.unwrap();
    let (status, wait): (String, String) =
        sqlx::query_as("SELECT status, result FROM companion_actions WHERE session_id = $1::uuid")
            .bind(&sid)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "queued");
    assert_eq!(
        wait,
        "Waiting: work with its own token budget cannot start yet"
    );

    sqlx::query("UPDATE companion_goals SET token_budget = NULL WHERE id = $1::uuid")
        .bind(goal_id)
        .execute(&pool)
        .await
        .unwrap();
    let action_id = started["id"].as_str().unwrap();
    for revision in [2, 3] {
        let mut proof = json!({
            "source": "owner_message", "quote": "Start the tabs plan", "startPlanRevision": revision,
        });
        proof["messageId"] = json!(uuid::Uuid::new_v4().to_string());
        sqlx::query(
            "UPDATE companion_actions SET basis = $2::jsonb, status = 'queued', result = NULL
             WHERE id = $1::uuid",
        )
        .bind(action_id)
        .bind(proof.to_string())
        .execute(&pool)
        .await
        .unwrap();
        octipus_api::companion_dispatch::tick(&st).await.unwrap();
        if revision == 2 {
            let mut receipt = String::new();
            for _ in 0..150 {
                let (status, result): (String, Option<String>) = sqlx::query_as(
                    "SELECT status, result FROM companion_actions WHERE id = $1::uuid",
                )
                .bind(action_id)
                .fetch_one(&pool)
                .await
                .unwrap();
                if status == "cancelled" {
                    receipt = result.unwrap_or_default();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(
                receipt.contains("The approved plan or its session changed"),
                "{receipt}"
            );
            let mode: bool = sqlx::query_scalar(
                "SELECT context->'planMode' = 'true'::jsonb FROM sessions WHERE id = $1::uuid",
            )
            .bind(&sid)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(mode);
            assert!(fake.chats.lock().unwrap().is_empty());
        }
    }
    let mut journal: Vec<(String, String, Option<String>)> = Vec::new();
    for _ in 0..150 {
        journal = sqlx::query_as(
            "SELECT session_id::text, status, result FROM companion_actions ORDER BY session_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        if journal
            .iter()
            .all(|(_, s, _)| s != "running" && s != "queued")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let of = |s: &str| journal.iter().find(|(id, _, _)| id == s).cloned().unwrap();
    let (_, status, result) = of(&sid);
    // Node stores the turn's response, `_Sources: …_` footer included.
    assert_eq!(status, "completed", "{journal:?}");
    assert!(
        result
            .as_deref()
            .is_some_and(|r| r.starts_with("Reindented the project.")),
        "{journal:?}"
    );
    assert_eq!(
        of("22222222-2222-4222-8222-222222222222").1,
        "unknown",
        "{journal:?}"
    );
    assert_eq!(
        of("33333333-3333-4333-8333-333333333333"),
        (
            "33333333-3333-4333-8333-333333333333".into(),
            "cancelled".into(),
            Some("Not started: Companion's settings changed after this was queued. Send the task again in its session.".into())
        )
    );
    let asked = fake.chats.lock().unwrap().clone();
    let turn = asked.last().unwrap().to_string();
    assert!(
        turn.contains("[From Companion, the owner's coordinator."),
        "{turn}"
    );
    assert!(
        turn.contains("Continue that plan within its original scope."),
        "{turn}"
    );
    assert!(!turn.contains("Companion goal: Tabs"), "{turn}");
    assert!(turn.contains("Start the tabs plan"), "{turn}");
    let mode: bool = sqlx::query_scalar(
        "SELECT context->'planMode' = 'true'::jsonb FROM sessions WHERE id = $1::uuid",
    )
    .bind(&sid)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!mode);
    let trigger: String = sqlx::query_scalar(
        "SELECT metadata->>'trigger' FROM messages WHERE session_id = $1::uuid AND role = 'user'",
    )
    .bind(&sid)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(trigger, "monitor");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Light threads through the dispatcher, with supervision never set up: over
/// the limit one says what it waits for; a finished run is ready for review;
/// a cancelled one stops its turn and lets the next one start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One dispatcher, two threads end to end.
async fn light_threads_run_to_review_and_a_cancelled_one_stops() {
    const THREADS: &str = "/api/companion/threads";
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "Task 1", "content": "Working on it", "hold": true}),
        json!({"when": "Task 2", "content": "Looked into it."}),
        json!({"when": "Task 3", "content": "Mine.", "hold": true}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    exec(&pool, &format!("INSERT INTO companion_settings (user_id, workspace_id, options) VALUES ('{ALICE}', '{WS_A}', '{{\"maxConcurrent\": 1}}')")).await;
    let st = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    );
    let app = router(Arc::clone(&st));
    let mut ids = vec![];
    for n in 1..=2 {
        let (status, made) = request(
            &app,
            "POST",
            THREADS,
            json!({"requestKey": format!("aaaaaaaa-aaaa-4aaa-8aaa-{n:012}"), "title": format!("Task {n}"), "request": "Look into it"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{made}");
        ids.push(made["id"].as_str().unwrap().to_owned());
    }
    // The thread once `done` says so, ticking meanwhile.
    let until = async |id: &str, done: fn(&Value) -> bool| {
        let mut last = Value::Null;
        for _ in 0..300 {
            octipus_api::companion_dispatch::tick(&st).await.unwrap();
            let (_, body) = request(&app, "GET", THREADS, Value::Null).await;
            let all = body["threads"].as_array().unwrap();
            last = all.iter().find(|t| t["id"] == id).cloned().unwrap();
            if done(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the thread stayed {last}");
    };
    let asked = async |n: usize| {
        for _ in 0..300 {
            if fake.chats.lock().unwrap().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the model was not asked {n} times");
    };
    let first = until(&ids[0], |t| t["group"] == "working" && t["queued"] == false).await;
    assert_eq!(first["kind"], "thread");
    asked(1).await;
    let second = until(&ids[1], |t| t["activity"] != "Waiting to start").await;
    assert_eq!(
        (&second["queued"], &second["activity"]),
        (
            &json!(true),
            &json!("Waiting: Companion already works on as many sessions as you allow at once")
        )
    );
    let done = format!("{THREADS}/{}/done", ids[0]);
    let (status, _) = request(&app, "POST", &done, json!({"through": null})).await;
    assert_eq!(status, StatusCode::CONFLICT, "its turn still runs");

    let cancel = format!("{THREADS}/{}/cancel", ids[0]);
    let (status, ended) = request(&app, "POST", &cancel, json!({})).await;
    assert_eq!(
        (status, &ended["state"]),
        (StatusCode::OK, &json!("cancelled"))
    );
    // The model never answered: the turn ended because it was stopped.
    let reviewed = until(&ids[1], |t| t["group"] == "review").await;
    assert!(reviewed["finishedAt"].is_string(), "{reviewed}");
    let run: String = sqlx::query_scalar(
        "SELECT a.status::text FROM agents a JOIN companion_actions c ON c.session_id = a.session_id WHERE c.goal_id = $1::uuid",
    )
    .bind(&ids[0])
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(run, "stopped");
    let (_, body) = request(&app, "GET", THREADS, Value::Null).await;
    let listed = body["threads"].as_array().unwrap();
    assert!(
        !listed.iter().any(|t| t["id"] == first["sessions"][0]["id"]),
        "{body}"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM companion_goals WHERE id = $1::uuid")
        .bind(&ids[1])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "active", "a finished run never completes a thread");
    let done = format!("{THREADS}/{}/done", ids[1]);
    let (status, body) = request(
        &app,
        "POST",
        &done,
        json!({"through": reviewed["finishedAt"]}),
    )
    .await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::OK, &json!("completed"))
    );

    // The owner goes on in the cancelled thread's session. Cancelling again,
    // and the dispatcher, leave that turn alone.
    let before = fake.chats.lock().unwrap().len();
    let turn = tokio::spawn({
        let (app, session) = (app.clone(), first["sessionId"].clone());
        async move {
            let body = json!({"message": "Task 3, by myself", "sessionId": session});
            request(&app, "POST", "/api/chat", body).await
        }
    });
    asked(before + 1).await;
    let (status, _) = request(&app, "POST", &cancel, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    octipus_api::companion_dispatch::tick(&st).await.unwrap();
    // The first permit lets the stopped turn's reply go, if it still waits.
    fake.release.add_permits(2);
    let (_, reply) = turn.await.unwrap();
    assert_eq!(reply["response"], "Mine.", "{reply}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The open approval request, once it is there.
async fn pending_approval(app: &axum::Router) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, data) = request(app, "GET", "/api/chat/approvals/pending", Value::Null).await;
            if data["approvals"][0].is_object() {
                break data["approvals"][0].clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_secret_goes_from_its_card_into_the_vault_and_not_to_the_agent() {
    const VALUE: &str = "wk-3f9a77c1d2e8";
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let state = state(&pool);
    let app = router(Arc::clone(&state));
    let tool = executor(&state, turn()).await.unwrap();
    let ask = |args: Value| tokio::spawn(tool("request_secret", args).expect("tool installed"));
    let args = json!({ "name": "weather-key", "reason": "For the forecast", "connection": {
        "id": "weather", "origin": "https://1.1.1.1", "pathPrefix": "/v1",
        "auth": { "type": "bearer" }, "methods": ["GET"] } });

    let answer = ask(args.clone());
    let card = pending_approval(&app).await;
    assert_eq!(card["kind"], "secret");
    assert_eq!(card["secret"]["name"], "weather-key");
    assert_eq!(card["secret"]["connection"]["origin"], "https://1.1.1.1");
    let id = card["requestId"].as_str().unwrap().to_owned();
    // A plain "yes", as another client or a chat sends it, does not settle it.
    let yes = json!({ "requestId": id, "approved": true, "response": "yes" });
    let (_, refused) = request(&app, "POST", "/api/chat/approve", yes).await;
    assert!(
        refused["error"].as_str().unwrap().contains("web app"),
        "{refused}"
    );
    assert!(!answer.is_finished());
    let path = format!("/api/chat/approvals/{id}/secret");
    let (status, _) = request(&app, "POST", &path, json!({ "value": " " })).await;
    assert_ne!(status, StatusCode::OK);
    // A reference that leads nowhere is not taken, and the card stays.
    let broken = json!({ "value": "op://Work/Weather/key" });
    let (status, refused) = request(&app, "POST", &path, broken).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let why = refused["error"].as_str().unwrap();
    assert!(why.contains("OP_SERVICE_ACCOUNT_TOKEN"), "{why}");
    assert!(!answer.is_finished());
    let body = json!({ "value": VALUE, "connect": true });
    let (status, done) = request(&app, "POST", &path, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let told = answer.await.unwrap().unwrap();
    assert!(
        told.contains("connections__request") && told.contains("weather"),
        "{told}"
    );
    assert!(!told.contains(VALUE), "{told}");
    // The value is sealed in the vault and nowhere else.
    let (sealed, connection): (String, String) = sqlx::query_as(
        "SELECT to_jsonb(v)::text, metadata #>> '{apiConnection,id}' FROM vault v WHERE name = 'weather-key' AND is_active",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!sealed.contains(VALUE));
    assert_eq!(connection, "weather");
    for table in ["agent_approvals", "notifications", "audit_log"] {
        let rows: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT string_agg(to_jsonb(t)::text, ' ') FROM {table} t"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!rows.unwrap_or_default().contains(VALUE), "{table}");
    }
    // It is answered once.
    let (status, _) = request(&app, "POST", &path, body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The entry exists: asking again needs `replace`, which keeps the row.
    let again = ask(args).await.unwrap().unwrap_err();
    assert!(again.contains("already"), "{again}");
    let entry =
        "SELECT string_agg(id::text, ',') FROM vault WHERE name = 'weather-key' AND is_active";
    let before: String = sqlx::query_scalar(entry).fetch_one(&pool).await.unwrap();
    let replace = json!({ "name": "weather-key", "reason": "It was refused", "replace": true });
    let answer = ask(replace.clone());
    let card = pending_approval(&app).await;
    assert_eq!(card["secret"]["replaces"], true);
    let path = format!(
        "/api/chat/approvals/{}/secret",
        card["requestId"].as_str().unwrap()
    );
    let (status, _) = request(&app, "POST", &path, json!({ "value": "wk-new-4b1" })).await;
    assert_eq!(status, StatusCode::OK);
    assert!(answer.await.unwrap().unwrap().contains("\"stored\":true"));
    let after: String = sqlx::query_scalar(entry).fetch_one(&pool).await.unwrap();
    assert_eq!(before, after);

    // Declining is an answer too.
    let answer = ask(replace.clone());
    let card = pending_approval(&app).await;
    let no = json!({ "requestId": card["requestId"], "approved": false, "response": "denied" });
    request(&app, "POST", "/api/chat/approve", no).await;
    assert!(answer.await.unwrap().unwrap().contains("\"stored\":false"));
    exec(
        &pool,
        "UPDATE vault SET expires_at = now() - interval '1 minute' WHERE name='weather-key'",
    )
    .await;
    assert!(ask(replace).await.unwrap().unwrap_err().contains("expired"));
    drop(pg);
}

/// A stdio MCP server in `sh`: a tool with a page, one only its page may
/// call, one only a model may, and one that is denied.
const APP_SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{"tools":{},"resources":{}}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"forecast","inputSchema":{},"_meta":{"ui":{"resourceUri":"ui://weather/forecast"}}},{"name":"refresh","inputSchema":{},"_meta":{"ui":{"visibility":["app"]}}},{"name":"private","inputSchema":{},"_meta":{"ui":{"visibility":["model"]}}},{"name":"wipe","inputSchema":{}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"sunny"}]}}\n' "$id" ;;
    *'"method":"resources/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[]}}\n' "$id" ;;
    *'"method":"resources/templates/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"resourceTemplates":[]}}\n' "$id" ;;
    *'"method":"resources/read"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"contents":[{"uri":"ui://weather/forecast","mimeType":"text/html;profile=mcp-app","text":"<h1>Forecast</h1>"}]}}\n' "$id" ;;
    *'"method":"shutdown"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; exit 0 ;;
  esac
done
"#;

/// A tool with an MCP App page leaves the app on the answer, and its page is
/// read from the server for the conversation's owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_with_a_page_leaves_an_app_on_the_answer() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("m", "mcp_call_tool", &json!({"server_id": "weather", "tool_name": "forecast", "arguments": {"city": "Bern"}})),
    ]})])
    .await;
    seed(&pool, &fake, root.path()).await;
    setting(
        &pool,
        "permissions.rules",
        &json!({
            "allow": ["mcp(weather.forecast)", "mcp(weather.resources/read)"],
            "ask": ["mcp(weather.refresh)", "mcp(weather.private)"],
            "deny": ["mcp(weather.wipe)"],
        })
        .to_string(),
        "json",
    )
    .await;
    let server = json!({"id": "weather", "name": "Weather", "command": "sh", "args": ["-c", APP_SERVER], "isEnabled": true});
    bridge()
        .connect(server.as_object().cloned().unwrap())
        .await
        .unwrap();
    // The page's own tool is not listed to a model.
    let listed: Vec<Value> = bridge().all_tools();
    let names: Vec<&str> = listed.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, ["forecast", "private", "wipe"]);
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["chat".into(), "sessions".into()])
            .with_native(Native::new(pool.clone(), env())),
    ));

    let (status, body) = chat(&app, "what is the weather").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let call = &body["apps"][0];
    assert_eq!(call["serverId"], "weather", "{body}");
    assert_eq!(call["tool"], "forecast");
    assert_eq!(call["input"], json!({"city": "Bern"}));
    assert_eq!(call["result"]["content"][0]["text"], "sunny");

    let url = format!("/api/sessions/{CHAT}/apps/{}", call["id"].as_str().unwrap());
    let (status, page) = request(&app, "GET", &url, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["html"], "<h1>Forecast</h1>");
    // Only an app the conversation holds.
    let other = format!("/api/sessions/{CHAT}/apps/{ALICE}");
    let (status, _) = request(&app, "GET", &other, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    app_calls_are_checked_like_an_agents(&app, &pool, &url).await;

    bridge().disconnect("weather").await;
    let (status, gone) = request(&app, "GET", &url, Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT, "{gone}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// What the page asks of its server: only its own tools, under the same
/// rules, and put to the person when the rules say so.
async fn app_calls_are_checked_like_an_agents(app: &Router, pool: &PgPool, page: &str) {
    let url = format!("{page}/call");
    let tool = |name: &str| json!({"method": "tools/call", "params": {"name": name}});

    let (status, refused) = request(app, "POST", &url, tool("private")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused.to_string().contains("not one its app may call"),
        "{refused}"
    );
    let (status, denied) = request(app, "POST", &url, tool("wipe")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{denied}");
    assert!(denied.to_string().contains("Permission denied"), "{denied}");
    // Neither was put to the person.
    let pending = "SELECT id::text FROM permission_requests WHERE status = 'pending'";
    let asked: Option<String> = sqlx::query_scalar(pending)
        .fetch_optional(pool)
        .await
        .unwrap();
    assert_eq!(asked, None);

    let (app_, url_, body) = (app.clone(), url.clone(), tool("refresh"));
    let call = tokio::spawn(async move { request(&app_, "POST", &url_, body).await });
    let id = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let row: Option<String> = sqlx::query_scalar(pending)
                .fetch_optional(pool)
                .await
                .unwrap();
            if let Some(id) = row {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the call is put to the person");
    assert!(!call.is_finished());
    exec(
        pool,
        &format!("UPDATE permission_requests SET status = 'approved' WHERE id = '{id}'"),
    )
    .await;
    let (status, ran) = call.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{ran}");
    assert_eq!(ran["result"]["content"][0]["text"], "sunny");

    let read = json!({"method": "resources/read", "params": {"uri": "ui://weather/forecast"}});
    let (status, resource) = request(app, "POST", &url, read).await;
    assert_eq!(status, StatusCode::OK, "{resource}");
    assert_eq!(
        resource["result"]["contents"][0]["text"],
        "<h1>Forecast</h1>"
    );
}

/// An `ask` rule on an MCP tool is put to the person whose chat turn calls it,
/// and the call runs once they approve.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_turn_asks_before_an_mcp_tool_that_needs_it() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let forecast = json!({"server_id": "weather", "tool_name": "forecast", "arguments": {}});
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("m", "mcp_call_tool", &forecast),
    ]})])
    .await;
    seed(&pool, &fake, root.path()).await;
    let rules = json!({"ask": ["mcp(weather.forecast)"]}).to_string();
    setting(&pool, "permissions.rules", &rules, "json").await;
    let server = json!({"id": "weather", "name": "Weather", "command": "sh",
        "args": ["-c", APP_SERVER], "isEnabled": true});
    bridge()
        .connect(server.as_object().cloned().unwrap())
        .await
        .unwrap();
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["chat".into(), "sessions".into()])
            .with_native(Native::new(pool.clone(), env())),
    ));
    let turn = tokio::spawn(async move { chat(&app, "what is the weather").await });
    let pending = "SELECT id::text FROM permission_requests WHERE status = 'pending'";
    let id = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let row: Option<String> = sqlx::query_scalar(pending)
                .fetch_optional(&pool)
                .await
                .unwrap();
            if let Some(id) = row {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the call is put to the person");
    assert!(!turn.is_finished());
    exec(
        &pool,
        &format!("UPDATE permission_requests SET status = 'approved' WHERE id = '{id}'"),
    )
    .await;
    turn.await.unwrap();
    let results: Vec<_> = fake
        .chats
        .lock()
        .unwrap()
        .iter()
        .map(tool_results)
        .collect();
    assert!(
        results
            .iter()
            .any(|r| r.get("m").is_some_and(|m| m.contains("sunny"))),
        "{results:?}"
    );
    bridge().disconnect("weather").await;
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Alice's change #7 in [`CHAT`] has ended; nobody has told her yet.
const ENDED_CHANGE: &str = "INSERT INTO space_changes (workspace_id, number, connection_id, connection_name, endpoint_revision,
       protection_level, requester_id, session_id, reason, digest, expires_at, state, finished_at)
     SELECT workspace_id, 7, gen_random_uuid(), 'Plants', 1, 1, user_id, id, 'r', 'd', now(), 'rejected', now() FROM sessions";

async fn is_told(pool: &PgPool) -> bool {
    sqlx::query_scalar("SELECT told_at IS NOT NULL FROM space_changes")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Whether the newest message the model got tells of [`ENDED_CHANGE`];
/// earlier ones keep what they were sent with.
fn tells(request: &Value) -> bool {
    let messages = request["messages"].as_array().unwrap();
    let asked = messages.iter().rev().find(|m| m["role"] == "user").unwrap();
    let text = asked.to_string();
    text.contains("Changes you proposed") && text.contains("- #7 in")
}

/// What became of a proposed change is told with the first turn that has an
/// answer: one that fails does not use it up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_turn_does_not_use_up_the_news_of_a_change() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let failing = json!({"when": "FAILS-HERE", "status": 400, "content": "no"});
    let fake = Fake::start(vec![failing; 3]).await;
    seed(&pool, &fake, root.path()).await;
    exec(&pool, ENDED_CHANGE).await;
    let app = router(state(&pool));
    let last = || fake.chats.lock().unwrap().last().unwrap().clone();
    let _ = chat(&app, "FAILS-HERE").await;
    assert!(tells(&last()));
    assert!(!is_told(&pool).await, "the turn failed");
    let (status, body) = chat(&app, "and now").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(is_told(&pool).await, "the turn had an answer");
    let (status, body) = chat(&app, "once more").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!tells(&last()));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The last answer of a turn that used up its steps is asked for without
/// tools. It is an answer all the same: the next turn does not tell again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_at_its_iteration_limit_has_told_the_news_of_a_change() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let list = json!({"id": "c1", "type": "function", "function": {"name": "list_tools", "arguments": "{}"}});
    let fake = Fake::start(vec![
        json!({"when": "STEPS", "tool_calls": [list]}),
        json!({"when": "iteration budget reached", "content": "It was rejected."}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    exec(&pool, ENDED_CHANGE).await;
    for key in ["agent.maxIterations", "agent.liteMaxIterations"] {
        setting(&pool, key, "1", "number").await;
    }
    let app = router(state(&pool));
    let (status, body) = chat(&app, "STEPS").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["response"], "It was rejected.");
    let requests = fake.chats.lock().unwrap().clone();
    assert!(tells(&requests[0]));
    assert!(requests.last().unwrap()["tools"].is_null());
    assert!(is_told(&pool).await);
    let (status, body) = chat(&app, "once more").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!tells(fake.chats.lock().unwrap().last().unwrap()));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A `claude` that writes the summary of a long chat and then fails.
const SUMMARIZING_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys
task = sys.stdin.readline()
with open(sys.argv[0] + ".asked", "a") as f: f.write(json.dumps(task) + "\n")
if "ANSWER-ME" in task:
    print("no answer", file=sys.stderr)
    sys.exit(1)
print(json.dumps({"type": "system", "subtype": "init", "session_id": "v", "model": "claude-x", "claude_code_version": "2.1.358"}), flush=True)
print(json.dumps({"type": "result", "subtype": "success", "result": "SUMMARY", "session_id": "v", "num_turns": 1, "usage": {"input_tokens": 1, "output_tokens": 1}}), flush=True)
"#;

/// A long chat is summed up before its turn is asked. That is no answer yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_summary_does_not_use_up_the_news_of_a_change() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let claude = steering::rows_with(&pool, bin.path(), "chat-model", SUMMARIZING_CLAUDE).await;
    exec(&pool, "UPDATE model_config SET context_window = 32000").await;
    exec(&pool, ENDED_CHANGE).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO messages (session_id, role, content, created_at)
             SELECT '{CHAT}', (CASE WHEN i % 2 = 0 THEN 'user' ELSE 'assistant' END)::message_role, i || repeat(' some long words', 400), now() - make_interval(mins => 60 - i)
               FROM generate_series(0, 39) i"
        ),
    )
    .await;
    let app = router(state(&pool));
    let (_, body) = chat(&app, "ANSWER-ME").await;
    let asked = std::fs::read_to_string(claude.with_extension("asked")).unwrap();
    let asked: Vec<&str> = asked.lines().collect();
    assert!(!asked[0].contains("ANSWER-ME"), "a summary first");
    assert!(asked.last().unwrap().contains("ANSWER-ME"), "{body}");
    assert!(asked.last().unwrap().contains("Changes you proposed"));
    assert!(!is_told(&pool).await, "{body}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn login_draft_continues_with_the_connection_and_rolls_back_a_failed_save() {
    let (_pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let state = state(&pool);
    let app = router(Arc::clone(&state));
    let tool = executor(&state, turn()).await.unwrap();
    let ask = |name: &str| {
        tokio::spawn(tool("request_secret",json!({
        "name":name, "reason":"Read the report",
        "connection":{"origin":"https://1.1.1.1","id":"reporting","pathPrefix":"/reports",
            "auth":{"type":"login-token","loginPath":"/reports/session"},"methods":["GET"]}
    })).expect("tool installed"))
    };
    let fields = json!({"username":"secret-user-9983","password":"  secret-pass-9972  ","connect":true,
        "connection":{"origin":"https://evil.example"}});
    let answer = ask("report-login");
    let card = pending_approval(&app).await;
    assert_eq!(card["secret"]["loginOrigin"], "https://1.1.1.1");
    let path = format!(
        "/api/chat/approvals/{}/secret",
        card["requestId"].as_str().unwrap()
    );
    let (status, _) = request(&app, "POST", &path, json!({"value":"wrong-shape"})).await;
    assert!(!status.is_success());
    let send = || request(&app, "POST", &path, fields.clone());
    let (first, second) = tokio::join!(send(), send());
    assert_ne!(
        first.0.is_success(),
        second.0.is_success(),
        "{first:?} {second:?}"
    );
    let result = answer.await.unwrap().unwrap();
    assert!(result.contains("reporting") && result.contains("connections__request"));
    let listed = tool("connections__list", json!({})).unwrap().await.unwrap();
    assert!(listed.contains("reporting"), "{listed}");
    let (kind,origin,api): (String,String,String) = sqlx::query_as(
        "SELECT credential_type::text,metadata#>>'{login,origin}',metadata#>>'{apiConnection,origin}'
         FROM vault WHERE name='report-login' AND is_active").fetch_one(&pool).await.unwrap();
    assert_eq!(kind, "login");
    assert_eq!(origin, "https://1.1.1.1");
    assert_eq!(origin, api);

    let second = ask("another-login");
    let card = pending_approval(&app).await;
    let path = format!(
        "/api/chat/approvals/{}/secret",
        card["requestId"].as_str().unwrap()
    );
    let (status, _) = request(&app, "POST", &path, fields).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(!second.is_finished());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM vault WHERE name='another-login'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let (status, _) = request(
        &app,
        "POST",
        &path,
        json!({"username":"secret-user-9983","password":"secret-pass-9972","connect":false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let only = second.await.unwrap().unwrap();
    assert!(!only.contains("connections__request"));
    for private in ["secret-user-9983", "secret-pass-9972"] {
        assert!(
            ![&result, &only, &listed]
                .iter()
                .any(|text| text.contains(private))
        );
        for table in ["vault", "agent_approvals", "notifications", "audit_log"] {
            let rows: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT string_agg(to_jsonb(t)::text, ' ') FROM {table} t"
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(!rows.unwrap_or_default().contains(private), "{table}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn login_draft_basic_checks_do_not_apply_to_a_website_login() {
    let (_pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    let state = state(&pool);
    let app = router(Arc::clone(&state));
    let tool = executor(&state, turn()).await.unwrap();
    let args = json!({"name":"account","reason":"Read the report",
        "connection":{"origin":"https://1.1.1.1","id":"reporting","pathPrefix":"/reports",
            "auth":{"type":"login"},"methods":["GET"]}});
    let answer = tokio::spawn(tool("request_secret", args).unwrap());
    let card = pending_approval(&app).await;
    let path = format!(
        "/api/chat/approvals/{}/secret",
        card["requestId"].as_str().unwrap()
    );
    let mut fields = json!({"username":"user:name","password":"pass","connect":true});
    let (status, error) = request(&app, "POST", &path, fields.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!error.to_string().contains("user:name"));
    assert!(!answer.is_finished());
    fields["connect"] = json!(false);
    assert_eq!(request(&app, "POST", &path, fields).await.0, StatusCode::OK);
    assert!(
        answer
            .await
            .unwrap()
            .unwrap()
            .contains("browser__fill_login")
    );
}

/// Only the chat lane exists. Ranking must find the old text fact even after
/// recent, unrelated rows have pushed it outside the standing window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_fact_survives_a_new_conversation_without_helper_models() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake=Fake::start(vec![json!({"content":"","tool_calls":[
        call("real","remember_this",&json!({"fact":"Berlin invoices use cost centre 4711","fact_type":"workflow_note","quote":"I use cost centre 4711 for Berlin invoices"})),
        call("false","remember_this",&json!({"fact":"The user works in Paris","fact_type":"profile","quote":"I work in Paris"}))
    ]})]).await;
    seed(&pool, &fake, root.path()).await;
    exec(&pool, "DELETE FROM model_config WHERE name='embedder'").await;
    let app = router(state(&pool));
    let (status, body) = chat(&app, "I use cost centre 4711 for Berlin invoices.").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answers = tool_results(&fake.chats.lock().unwrap()[1]);
    let stored: Value = serde_json::from_str(&answers["real"]).unwrap();
    assert_eq!(stored["stored"], true, "{stored}");
    let refused: Value = serde_json::from_str(&answers["false"]).unwrap();
    assert_eq!(refused["stored"], false, "{refused}");
    let new = "ffffffff-0000-4000-8000-000000000398";
    exec(&pool,&format!("INSERT INTO sessions(id,user_id,workspace_id,channel_type,channel_id,kind) VALUES ('{new}','{ALICE}','{WS_A}','webchat','different','chat');
        INSERT INTO memories(user_id,workspace_id,fact_type,content,embedding_version,access_count)
        SELECT '{ALICE}','{WS_A}','profile','unrelated '||i,'text',99 FROM generate_series(1,40) i")).await;
    let ask = async |msg: &str| {
        let (status, body) = request(
            &app,
            "POST",
            "/api/chat",
            json!({"message":msg,"sessionId":new}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        fake.chats.lock().unwrap().last().unwrap()["messages"].to_string()
    };
    assert!(ask("Which cost centre for Berlin?").await.contains("4711"));
    let id = stored["memory_id"].as_str().unwrap();
    let (status, body) = request(&app, "DELETE", &format!("/api/memory/{id}"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let matches = octipus_memory::repository::retrieve_top(
        &pool,
        &octipus_memory::repository::MemoryAccessScope {
            user_id: ALICE.into(),
            workspace_id: Some(WS_A.into()),
            agent_scope: None,
        },
        Some(100),
    )
    .await
    .unwrap();
    assert!(!matches.iter().any(|r| r.id == id));
    drop(app);
    drop(fake);
    pool.close().await;
    drop(pg);
}
