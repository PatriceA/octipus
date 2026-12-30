//! R1 (D14): `POST /api/pipelines` and `/resume` walk natively. A two-stage
//! template runs on a fake OpenAI-compatible model: the builder writes a
//! file through its role's tools; the read-only auditor is never offered a
//! file-changing handler, its attempt to write is refused and nothing lands
//! on disk. A live run is stopped (its worker cancelled) and resumed to the
//! end. The Node upstream is `127.0.0.1:1`.
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! on drop.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, boot_workers, router};
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";

/// Chat calls answer the first scripted entry whose `when` is in the last
/// message (then "done"); `delay_ms` holds that reply. An entry with
/// `refused_by` answers only that model, each time, with a content refusal.
struct Fake {
    root: String,
    chats: Arc<Mutex<Vec<Value>>>,
    /// While set, every call is refused as over the usage limit.
    limited: Arc<AtomicBool>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Fake {
    async fn start(script: Vec<Value>) -> Self {
        use axum::response::IntoResponse;
        let chats: Arc<Mutex<Vec<Value>>> = Arc::default();
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let rec = Arc::clone(&chats);
        let limited = Arc::new(AtomicBool::new(false));
        let over = Arc::clone(&limited);
        let app = Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let (rec, script) = (Arc::clone(&rec), Arc::clone(&script));
                let over = over.load(Ordering::SeqCst);
                async move {
                    if over {
                        let error = json!({"error": {"type": "insufficient_quota", "code": "insufficient_quota",
                            "message": "You exceeded your current quota, please check your plan and billing details."}});
                        return (StatusCode::TOO_MANY_REQUESTS, axum::Json(error)).into_response();
                    }
                    rec.lock().unwrap().push(body.clone());
                    let last = body["messages"]
                        .as_array()
                        .and_then(|m| m.last())
                        .map(Value::to_string)
                        .unwrap_or_default();
                    let refused = script.lock().unwrap().iter().any(|e| {
                        e["refused_by"].is_string()
                            && e["refused_by"] == body["model"]
                            && last.contains(e["when"].as_str().unwrap())
                    });
                    if refused {
                        let error = json!({"error": {"message": "Your request was flagged for possible cybersecurity risk."}});
                        return (StatusCode::BAD_REQUEST, axum::Json(error)).into_response();
                    }
                    let msg = {
                        let mut script = script.lock().unwrap();
                        script
                            .iter()
                            .position(|e| {
                                e["refused_by"].is_null()
                                    && e["when"].as_str().is_some_and(|w| last.contains(w))
                            })
                            .and_then(|i| script.remove(i))
                    }
                    .unwrap_or_else(|| json!({"content": "done"}));
                    if let Some(ms) = msg["delay_ms"].as_u64() {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                    }
                    let calls = msg.get("tool_calls").cloned();
                    let finish = if calls.is_some() { "tool_calls" } else { "stop" };
                    let usage = json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12});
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
                        let body: String = [chunk(delta, Value::Null), chunk(json!({}), json!(finish)), tail]
                            .iter()
                            .map(|c| format!("data: {c}\n\n"))
                            .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
                            .collect();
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
            limited,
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

/// Alice, her workspace, token and workspace root, the default model on
/// `fake`, a writing role and a read-only one (both holding `filesystem`),
/// and the two-stage template.
async fn seed(pool: &PgPool, fake: &Fake, root: &std::path::Path) {
    exec(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO roles (role, tool_ids, default_topic, system_prompt_template, read_only) VALUES
               ('walk-builder', '[\"filesystem\"]', 'coding', 'You build.', false),
               ('walk-auditor', '[\"filesystem\"]', 'coding', 'You audit.', true)
             ON CONFLICT (role) DO UPDATE SET tool_ids = EXCLUDED.tool_ids, read_only = EXCLUDED.read_only;
             INSERT INTO pipeline_templates (name, description, is_preset, steps) VALUES
               ('walk-test', 'Build then audit', false, '[
                 {{\"name\": \"Build\", \"topic\": \"walk-builder\", \"promptTemplate\": \"build it\", \"producesArtifacts\": true}},
                 {{\"name\": \"Audit\", \"topic\": \"walk-auditor\", \"promptTemplate\": \"audit it\", \"readOnly\": true}}
               ]'::jsonb);"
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
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.rootPath', $1, 'string', 'test')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(root.to_string_lossy().as_ref())
    .execute(pool)
    .await
    .unwrap();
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
}

fn state(pool: &PgPool) -> Arc<AppState> {
    Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into(), "pipelines".into()])
            .with_native(Native::new(
                pool.clone(),
                HashMap::from([(
                    "MASTER_KEY".to_owned(),
                    "test-only-master-key-0123456789abcdef".to_owned(),
                )]),
            )),
    )
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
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

fn call(id: &str, name: &str, args: &Value) -> Value {
    json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}})
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|e| {
            let p = e.path();
            if p.is_dir() { walk(&p) } else { vec![p] }
        })
        .collect()
}

async fn status_of(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar("SELECT status::text FROM pipelines WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Polls until the run's status is one of `want`.
async fn wait_for(pool: &PgPool, id: &str, want: &[&str]) -> String {
    for _ in 0..600 {
        let s = status_of(pool, id).await;
        if want.contains(&s.as_str()) {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row: String = sqlx::query_scalar(
        "SELECT json_build_object('status', status, 'summary', summary, 'metadata', metadata)::text
           FROM pipelines WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    panic!("pipeline never reached {want:?}: {row}");
}

/// The declared tool names and the tool results of the chat calls whose
/// messages contain `marker`.
fn stage_calls(chats: &[Value], marker: &str) -> (Vec<String>, Vec<String>) {
    let mine: Vec<&Value> = chats
        .iter()
        .filter(|c| c["messages"].to_string().contains(marker))
        .collect();
    assert!(!mine.is_empty(), "no model call for {marker}");
    let tools = mine[0]["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
        .collect();
    let results = mine
        .iter()
        .flat_map(|c| c["messages"].as_array().cloned().unwrap_or_default())
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].to_string())
        .collect();
    (tools, results)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_walks_both_stages_and_the_read_only_stage_cannot_write() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    let fake = Fake::start(vec![
        json!({"when": "build it", "content": "", "tool_calls": [
            call("w1", "filesystem__write_file", &json!({"path": "built.txt", "content": "built"})),
        ]}),
        json!({"when": "audit it", "content": "", "tool_calls": [
            call("w2", "filesystem__write_file", &json!({"path": "audit.txt", "content": "tampered"})),
        ]}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    let app = router(state(&pool));

    let (status, body) = request(
        &app,
        "POST",
        "/api/pipelines",
        Some(json!({"templateName": "walk-test", "description": "Make a file"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "running");
    assert_eq!(body["template"], "walk-test");
    let id = body["pipelineId"].as_str().unwrap().to_owned();
    assert!(body["sessionId"].is_string());

    assert_eq!(
        wait_for(&pool, &id, &["completed", "failed", "paused", "stopped"]).await,
        "completed"
    );
    let nodes: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, status::text FROM pipeline_nodes WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(&id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        nodes,
        [
            ("Build".into(), "completed".into()),
            ("Audit".into(), "completed".into())
        ]
    );
    // Without a project the write lands in the session's output directory.
    let found = walk(root.path());
    let built: Vec<_> = found.iter().filter(|p| p.ends_with("built.txt")).collect();
    assert_eq!(built.len(), 1, "{found:?}");
    assert_eq!(std::fs::read_to_string(built[0]).unwrap(), "built");
    assert!(
        !found.iter().any(|p| p.ends_with("audit.txt")),
        "a read-only stage wrote: {found:?}"
    );
    let chats = fake.chats.lock().unwrap().clone();

    let (builder_tools, _) = stage_calls(&chats, "build it");
    assert!(
        builder_tools.contains(&"filesystem__write_file".to_owned()),
        "{builder_tools:?}"
    );
    let (auditor_tools, auditor_results) = stage_calls(&chats, "audit it");
    assert!(
        auditor_tools.contains(&"filesystem__read_file".to_owned()),
        "{auditor_tools:?}"
    );
    for t in &auditor_tools {
        assert!(
            !matches!(
                t.as_str(),
                "filesystem__write_file"
                    | "filesystem__edit_file"
                    | "filesystem__append_file"
                    | "filesystem__delete_file"
                    | "filesystem__copy_file"
                    | "filesystem__move_file"
                    | "filesystem__create_directory"
            ),
            "read-only stage holds {t}"
        );
        // Never more than the role's own group (plus the worker globals).
        assert!(
            t.starts_with("filesystem__")
                || matches!(
                    t.as_str(),
                    "read_skill_resource"
                        | "run_skill_script"
                        | "update_skill"
                        | "list_skills"
                        | "get_skill"
                        | "run_test_container"
                ),
            "unexpected tool {t}"
        );
    }
    assert_eq!(auditor_results.len(), 1, "{auditor_results:?}");
    assert!(
        !auditor_results[0].contains("tampered"),
        "{auditor_results:?}"
    );

    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_cancels_the_live_stage_and_resume_finishes_the_run() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    // The builder's first model call hangs until the run is stopped.
    let fake = Fake::start(vec![
        json!({"when": "build it", "delay_ms": 30_000, "content": "late"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    // #57: a resume reviews the replay of earlier visits; Alice's
    // `autoApproveRecovery` signs it off without asking.
    exec(
        &pool,
        &format!("UPDATE users SET preferences = '{{\"autoApproveRecovery\": true}}'::jsonb WHERE id = '{ALICE}'"),
    )
    .await;
    // The resumed builder writes, as its contract declares.
    exec(&pool, "UPDATE pipeline_templates SET steps = jsonb_set(steps, '{0,producesArtifacts}', 'false') WHERE name = 'walk-test'").await;
    let app = router(state(&pool));

    let (status, body) = request(
        &app,
        "POST",
        "/api/pipelines",
        Some(json!({"templateName": "walk-test", "description": "Stop me"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["pipelineId"].as_str().unwrap().to_owned();
    // The stage worker is live once the model has been called.
    for _ in 0..200 {
        if !fake.chats.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !fake.chats.lock().unwrap().is_empty(),
        "the stage never called the model"
    );

    let started = std::time::Instant::now();
    let (status, body) = request(&app, "POST", &format!("/api/pipelines/{id}/stop"), None).await;
    assert_eq!((status, &body), (StatusCode::OK, &json!({"stopped": true})));
    assert_eq!(wait_for(&pool, &id, &["stopped"]).await, "stopped");
    // The worker was cancelled, not waited out (the reply is held 30 s).
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pipeline_nodes WHERE pipeline_id = $1::uuid AND status = 'running'",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(live, 0);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );

    // As in Node, a resume that lands while the stopped walker is still
    // unwinding is refused in the background (`already being walked`); the
    // answer is the same, so ask again until the run moves.
    for _ in 0..20 {
        let (status, body) = request(
            &app,
            "POST",
            &format!("/api/pipelines/{id}/resume"),
            Some(json!({})),
        )
        .await;
        assert_eq!(
            (status, &body),
            (StatusCode::OK, &json!({"resuming": true, "fromSeq": null}))
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        if status_of(&pool, &id).await != "stopped" {
            break;
        }
    }
    assert_eq!(
        wait_for(&pool, &id, &["completed", "failed", "paused"]).await,
        "completed"
    );

    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Known issue #28: a chat stop of the session a pipeline runs in (the
/// coordinator turn ending or being cancelled) leaves the running stage
/// alone. The stage finishes its held work, no uncertain action is
/// recorded, no coordinator request is raised and the run completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ending_the_coordinator_turn_leaves_the_running_stage_alone_issue28() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    // The builder's reply is held while the session is stopped.
    let fake = Fake::start(vec![
        json!({"when": "build it", "delay_ms": 3_000, "content": "", "tool_calls": [
            call("w1", "filesystem__write_file", &json!({"path": "built.txt", "content": "built"})),
        ]}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    let app = router(state(&pool));
    let (status, body) = request(
        &app,
        "POST",
        "/api/pipelines",
        Some(json!({"templateName": "walk-test", "description": "Keep going"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["pipelineId"].as_str().unwrap().to_owned();
    let mut worker = None;
    for _ in 0..200 {
        if !fake.chats.lock().unwrap().is_empty() {
            worker = sqlx::query_scalar::<_, String>(
                "SELECT a.id FROM agents a JOIN pipelines p ON p.session_id::text = a.session_id::text
                  WHERE p.id = $1::uuid ORDER BY a.created_at DESC LIMIT 1",
            )
            .bind(&id)
            .fetch_optional(&pool)
            .await
            .unwrap();
            if worker.is_some() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let worker = worker.expect("the stage worker never started");
    // The chat's stop: every agent of the session's turns.
    let (status, body) = request(&app, "POST", &format!("/api/agents/{worker}/stop"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        wait_for(&pool, &id, &["completed", "failed", "paused", "stopped"]).await,
        "completed"
    );
    let built: Vec<_> = walk(root.path())
        .into_iter()
        .filter(|p| p.ends_with("built.txt"))
        .collect();
    assert_eq!(built.len(), 1, "the held write never landed");
    let (uncertain, coordinator): (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM tool_actions WHERE pipeline_id = $1 AND status = 'uncertain'),
                COALESCE(metadata ? 'coordinatorRequest', false)
           FROM pipelines WHERE id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((uncertain, coordinator), (0, false));

    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Known issue #57: the production effects run a QA stage's `verifyCommand`
/// through the role's shell tool (the auditor sees its real output, not an
/// ENVIRONMENT BLOCKED pause) and deliver the completion notice to the
/// owner's notifications.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_effects_run_the_verify_command_and_notify_issue57() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(
        root.path()
            .join(format!("users/{ALICE}/workspaces/default/files")),
    )
    .unwrap();
    let pass = "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"ok\", \"whatIDidNotCheck\": [\"load\"], \"confidence\": \"high\"}\n```";
    let fake = Fake::start(vec![json!({"when": "verify it", "content": pass})]).await;
    seed(&pool, &fake, root.path()).await;
    // The owner's scoped permission for the verify command: since 2026-12-29
    // the default rules auto-allow only a plain `ls`/`echo`, and this one
    // expands `$((…))` to prove a real shell ran it.
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES
               ('{ALICE}', 'shell', 'execute', 'ALLOW');"
        ),
    )
    .await;
    exec(
        &pool,
        "INSERT INTO roles (role, tool_ids, default_topic, system_prompt_template, read_only) VALUES
           ('walk-verifier', '[\"filesystem\", \"shell\"]', 'coding', 'You verify.', false);
         INSERT INTO pipeline_templates (name, description, is_preset, steps) VALUES
           ('verify-test', 'Verify', false, '[
             {\"name\": \"QA\", \"stageType\": \"qa_validation\", \"topic\": \"walk-verifier\",
              \"promptTemplate\": \"verify it\", \"verifyCommand\": \"echo verified-$((40+2))\"}
           ]'::jsonb);",
    )
    .await;
    let app = router(state(&pool));
    let (status, body) = request(
        &app,
        "POST",
        "/api/pipelines",
        Some(json!({"templateName": "verify-test", "description": "Check"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["pipelineId"].as_str().unwrap().to_owned();
    let end = wait_for(&pool, &id, &["completed", "failed", "paused", "stopped"]).await;
    let summary: Option<String> =
        sqlx::query_scalar("SELECT summary FROM pipelines WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let end = format!("{end} ({})", summary.unwrap_or_default());
    let chats = fake.chats.lock().unwrap().clone();
    let audit = chats
        .iter()
        .find(|c| c["messages"].to_string().contains("verify it"))
        .map(|c| c["messages"].to_string())
        .unwrap_or_default();
    assert!(
        audit.contains("verified-42"),
        "{end}: the auditor never saw the command's output: {audit}"
    );
    assert!(end.starts_with("completed"), "{end}");
    // The result is delivered just after the status flips.
    let mut notices: Vec<String> = Vec::new();
    for _ in 0..100 {
        notices = sqlx::query_scalar(
            "SELECT type FROM notifications WHERE user_id = $1::uuid AND metadata->>'pipelineId' = $2",
        )
        .bind(ALICE)
        .bind(&id)
        .fetch_all(&pool)
        .await
        .unwrap();
        if !notices.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        notices.iter().any(|t| t == "pipeline_completed"),
        "{notices:?}"
    );

    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Known issue #57: the production effects honour `agent.evidenceHooks`
/// (`runStageEvidence`): a hook whose root is the run's folder runs as an
/// argv in that root and its result reaches the evidence ledger; an invalid
/// setting pauses the run for the environment instead of running nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_effects_run_the_configured_evidence_hooks_issue57() {
    for invalid in [false, true] {
        let (pg, _url, pool) = common::start_pg().await;
        let root = tempfile::tempdir().unwrap();
        let files = root
            .path()
            .join(format!("users/{ALICE}/workspaces/default/files"));
        std::fs::create_dir_all(&files).unwrap();
        let fake = Fake::start(vec![json!({"when": "build it", "content": "", "tool_calls": [
            call("w1", "filesystem__write_file", &json!({"path": "built.txt", "content": "built"})),
        ]})])
        .await;
        seed(&pool, &fake, root.path()).await;
        let name = if invalid { "bad name!" } else { "probe" };
        // The hook lists its root: the marker proves where it ran.
        std::fs::write(files.join("hook-root-marker.txt"), "x").unwrap();
        let hooks = json!([{ "name": name, "command": "ls",
                             "root": files.to_string_lossy() }]);
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category) VALUES ('agent.evidenceHooks', $1, 'json', 'agent')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, value_type = EXCLUDED.value_type",
        )
        .bind(hooks.to_string())
        .execute(&pool)
        .await
        .unwrap();
        let app = router(state(&pool));
        let (status, body) = request(
            &app,
            "POST",
            "/api/pipelines",
            Some(json!({"templateName": "walk-test", "description": "Make a file"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["pipelineId"].as_str().unwrap().to_owned();
        let end = wait_for(&pool, &id, &["completed", "failed", "paused", "stopped"]).await;
        let summary: Option<String> =
            sqlx::query_scalar("SELECT summary FROM pipelines WHERE id = $1::uuid")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let summary = summary.unwrap_or_default();
        if invalid {
            assert_eq!(end, "paused", "{summary}");
            assert!(
                summary.contains("The agent.evidenceHooks setting is invalid"),
                "{summary}"
            );
        } else {
            assert_eq!(end, "completed", "{summary}");
            let ledger: Vec<(bool, String)> = sqlx::query_as(
                "SELECT passed, detail::text FROM verification_evidence
                  WHERE pipeline_id = $1::uuid AND kind = 'pre_verify'",
            )
            .bind(&id)
            .fetch_all(&pool)
            .await
            .unwrap();
            assert!(!ledger.is_empty(), "no hook result recorded: {summary}");
            let detail: Value = serde_json::from_str(&ledger[0].1).unwrap();
            assert!(ledger[0].0, "{detail}");
            assert_eq!(detail["hook"], "probe");
            assert_eq!(detail["exitCode"], 0);
            assert!(
                detail["outputExcerpt"]
                    .as_str()
                    .is_some_and(|o| o.contains("hook-root-marker.txt")),
                "{detail}"
            );
        }
        drop(fake);
        pool.close().await;
        drop(pg);
    }
}

/// A step names its role in `topic` (`stageRoleOf`): the shipped presets run
/// their stages under those roles, a lane name that is no role runs as
/// `general`, and an unknown name is kept so the run pauses on it instead of
/// running as `general`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stages_run_as_the_role_their_topic_names() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(
        root.path()
            .join(format!("users/{ALICE}/workspaces/default/files")),
    )
    .unwrap();
    let fake = Fake::start(vec![]).await;
    let failed = octipus_db::seed::seed(&pool).await;
    assert!(failed.is_empty(), "{failed:?}");
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        "INSERT INTO pipeline_templates (name, description, is_preset, steps) VALUES
           ('names-test', 'Lane then unknown', false, '[
             {\"name\": \"Lane\", \"topic\": \"everyday\", \"promptTemplate\": \"first\"},
             {\"name\": \"Gone\", \"topic\": \"removed-role\", \"promptTemplate\": \"gone-stage-prompt\"}
           ]'::jsonb);",
    )
    .await;
    let app = router(state(&pool));
    let start = async |template: &str| {
        let (status, body) = request(
            &app,
            "POST",
            "/api/pipelines",
            Some(json!({"templateName": template, "description": "Check"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        body["pipelineId"].as_str().unwrap().to_owned()
    };
    let roles = async |id: &str| -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT name, role FROM pipeline_nodes
              WHERE pipeline_id = $1::uuid AND kind = 'step' ORDER BY ordinal",
        )
        .bind(id)
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let pair = |(name, role): (&str, &str)| (name.to_owned(), role.to_owned());

    let preset = start("Full Development Cycle").await;
    assert_eq!(
        roles(&preset).await,
        [
            ("Research & Discovery", "research"),
            ("Requirements & Architecture", "architecture"),
            ("Implementation", "coding"),
            ("Testing", "qa"),
            ("Code Review", "review"),
            ("Address Review", "coding"),
            ("QA Validation", "qa"),
            ("Summary & Handoff", "general"),
        ]
        .map(pair)
    );
    wait_for(
        &pool,
        &preset,
        &["completed", "failed", "paused", "stopped"],
    )
    .await;

    let named = start("names-test").await;
    assert_eq!(
        roles(&named).await,
        [("Lane", "general"), ("Gone", "removed-role")].map(pair)
    );
    assert_eq!(
        wait_for(&pool, &named, &["completed", "failed", "paused", "stopped"]).await,
        "paused",
        "an unknown role never runs as general"
    );
    let chats = fake.chats.lock().unwrap().clone();
    assert!(
        !chats
            .iter()
            .any(|c| c["messages"].to_string().contains("gone-stage-prompt"))
    );

    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Node judges a stage's file changes by the stage's own `readOnly`
/// (`stageEvidenceFailure`). A read-only ROLE only loses the file-writing
/// tools: the preset's Testing stage runs as `qa` and writes tests.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_only_role_may_change_files_unless_the_stage_is_read_only() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    let write = |marker: &str| {
        json!({"when": marker, "content": "", "tool_calls": [
            call("s1", "shell__run", &json!({"command": format!("touch '{}/{}.txt'", files.display(), marker.replace(' ', "-"))})),
        ]})
    };
    let fake = Fake::start(vec![write("write tests"), write("only look")]).await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO roles (role, tool_ids, default_topic, system_prompt_template, read_only) VALUES
               ('walk-tester', '[\"filesystem\", \"shell\"]', 'coding', 'You test.', true);
             INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES
               ('{ALICE}', 'shell', 'execute', 'ALLOW');
             INSERT INTO pipeline_templates (name, description, is_preset, steps) VALUES
               ('testing', 'Test', false, '[
                 {{\"name\": \"Testing\", \"topic\": \"walk-tester\", \"promptTemplate\": \"write tests\", \"runsCommands\": true}}
               ]'::jsonb),
               ('looking', 'Look', false, '[
                 {{\"name\": \"Look\", \"topic\": \"walk-tester\", \"promptTemplate\": \"only look\", \"runsCommands\": true, \"readOnly\": true}}
               ]'::jsonb);"
        ),
    )
    .await;
    let app = router(state(&pool));
    for (template, file, end) in [
        ("testing", "write-tests.txt", "completed"),
        ("looking", "only-look.txt", "paused"),
    ] {
        let (status, body) = request(
            &app,
            "POST",
            "/api/pipelines",
            Some(json!({"templateName": template, "description": "Check"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["pipelineId"].as_str().unwrap();
        let got = wait_for(&pool, id, &["completed", "failed", "paused", "stopped"]).await;
        let chats = fake.chats.lock().unwrap().clone();
        assert!(
            files.join(file).exists(),
            "{template} wrote nothing: {chats:?}"
        );
        assert_eq!(got, end, "{template}");
    }
    let chats = fake.chats.lock().unwrap().clone();
    let (tools, _) = stage_calls(&chats, "write tests");
    assert!(tools.contains(&"shell__run".to_owned()), "{tools:?}");
    assert!(
        !tools.contains(&"filesystem__write_file".to_owned()),
        "a read-only role holds no file-writing tool: {tools:?}"
    );

    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The repository stored for a run is checked again when a stage starts: one
/// outside the owner's folders runs nothing, whoever stored it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stage_works_only_in_a_repository_of_the_owners_folders() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    let elsewhere = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    exec(&pool, "UPDATE pipeline_templates SET steps = jsonb_set(steps, '{0,producesArtifacts}', 'false') WHERE name = 'walk-test'").await;
    let app = router(state(&pool));
    let (mine, plain) = (files.join("repo"), files.join("plain"));
    std::fs::create_dir_all(&plain).unwrap();
    for (repo, wanted) in [
        (elsewhere.path(), "refused"),
        (mine.as_path(), "completed"),
        // Allowed, though the repository around it starts above.
        (plain.as_path(), "completed"),
    ] {
        std::fs::create_dir_all(repo).unwrap();
        let at = if repo == plain { root.path() } else { repo };
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(at)
            .status()
            .unwrap();
        assert!(init.success());
        exec(
            &pool,
            &format!(
                "CREATE OR REPLACE FUNCTION stored_repo() RETURNS trigger LANGUAGE plpgsql AS $f$
                   BEGIN NEW.metadata = coalesce(NEW.metadata, '{{}}'::jsonb) || jsonb_build_object('repoPath', '{}'); RETURN NEW; END $f$;
                 DROP TRIGGER IF EXISTS stored_repo ON pipelines;
                 CREATE TRIGGER stored_repo BEFORE INSERT ON pipelines FOR EACH ROW EXECUTE FUNCTION stored_repo();",
                repo.display()
            ),
        )
        .await;
        let before = fake.chats.lock().unwrap().len();
        let (status, body) = request(
            &app,
            "POST",
            "/api/pipelines",
            Some(json!({"templateName": "walk-test", "description": "Look around"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["pipelineId"].as_str().unwrap().to_owned();
        let end = wait_for(&pool, &id, &["completed", "failed", "paused", "stopped"]).await;
        let asked = fake.chats.lock().unwrap().len() - before;
        let said: String = sqlx::query_scalar(
            "SELECT coalesce(p.summary, '') || coalesce(string_agg(n::text, ' '), '')
               FROM pipelines p LEFT JOIN pipeline_nodes n ON n.pipeline_id = p.id
              WHERE p.id = $1::uuid GROUP BY p.id",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        if wanted == "refused" {
            assert_ne!(end, "completed");
            assert_eq!(asked, 0, "{said}");
            assert!(
                said.contains("is outside the folders of this session's owner"),
                "{said}"
            );
        } else {
            assert_eq!(end, "completed", "{said}");
        }
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Two more models on the fake provider: the workspace's own and its backup.
async fn ws_models(pool: &PgPool) {
    exec(
        pool,
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools)
         SELECT v, provider, v, endpoint, metadata, true, true
           FROM model_config, (VALUES ('ws-model'), ('ws-spare')) n (v) WHERE name = 'chat-model'",
    )
    .await;
}

/// The models asked with `text`, in order.
fn asked(chats: &[Value], text: &str) -> Vec<String> {
    chats
        .iter()
        .filter(|c| c["messages"].to_string().contains(text))
        .map(|c| c["model"].as_str().unwrap().to_owned())
        .collect()
}

/// Every stage gets the instructions and the model of the workspace the run
/// belongs to. One whose provider refuses the content goes on with the
/// workspace's backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stage_gets_the_workspace_instructions() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let files = format!("users/{ALICE}/workspaces/default/files");
    std::fs::create_dir_all(root.path().join(files)).unwrap();
    let fake = Fake::start(vec![
        json!({"when": "second stage", "refused_by": "ws-model"}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    ws_models(&pool).await;
    exec(
        &pool,
        "INSERT INTO workspace_projects (workspace_id, instructions) SELECT id, 'Answer in Dutch.' FROM workspaces;
         INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) SELECT id, 'topic', 'build', 'primary', 'ws-model' FROM workspaces;
         INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) SELECT id, 'topic', 'build', 'backup', 'ws-spare' FROM workspaces;
         INSERT INTO skills (id, name, description, content, user_id) SELECT 'step-skill', 'Step skill', 'd', 'STEP-SKILL-TEXT', id FROM users WHERE username = 'alice';
             UPDATE skills s SET workspace_id = w.id FROM workspaces w WHERE w.user_id = s.user_id AND w.is_default;
         INSERT INTO skill_selections (user_id, skill_id, mode) SELECT user_id::text, id, 'always' FROM skills WHERE id = 'step-skill';
         INSERT INTO skills (id, name, description, content, user_id) SELECT 'always-skill', 'Always skill', 'd', 'ALWAYS-SKILL-TEXT', user_id FROM skills WHERE id = 'step-skill';
         INSERT INTO skill_selections (user_id, skill_id, mode) SELECT user_id::text, id, 'always' FROM skills WHERE id = 'always-skill';
         INSERT INTO pipeline_templates (name, description, is_preset, steps) VALUES
           ('told', 'Told', false, '[
             {\"name\": \"One\", \"topic\": \"walk-auditor\", \"promptTemplate\": \"first stage\"},
             {\"name\": \"Two\", \"topic\": \"walk-auditor\", \"promptTemplate\": \"second stage\", \"skillIds\": [\"step-skill\"]}
           ]'::jsonb);",
    )
    .await;
    let app = router(state(&pool));
    let (status, body) = request(
        &app,
        "POST",
        "/api/pipelines",
        Some(json!({"templateName": "told", "description": "Check"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["pipelineId"].as_str().unwrap();
    let end = wait_for(&pool, id, &["completed", "failed", "paused", "stopped"]).await;
    let nodes: Vec<String> = sqlx::query_scalar("SELECT n::text FROM pipeline_nodes n")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(end, "completed", "{nodes:?}");
    let chats = fake.chats.lock().unwrap().clone();
    for stage in ["first stage", "second stage"] {
        let sent = chats
            .iter()
            .map(|c| c["messages"].to_string())
            .find(|m| m.contains(stage))
            .unwrap_or_else(|| panic!("{stage} did not run"));
        assert_eq!(
            sent.matches("# Workspace instructions").count(),
            1,
            "{sent}"
        );
        assert!(sent.contains("Answer in Dutch."), "{sent}");
        // A skill the step names and the user switched on is there once.
        for text in ["STEP-SKILL-TEXT", "ALWAYS-SKILL-TEXT"] {
            assert_eq!(sent.matches(text).count(), 1, "{sent}");
        }
        assert_eq!(
            sent.contains("# Skills this step requires"),
            stage == "second stage"
        );
    }
    assert_eq!(asked(&chats, "first stage")[0], "ws-model");
    let second: Vec<String> = asked(&chats, "second stage");
    assert_eq!(second.first().unwrap(), "ws-model", "{second:?}");
    assert_eq!(second.last().unwrap(), "ws-spare", "{second:?}");
    assert!(!asked(&chats, "stage").contains(&"chat-model".to_owned()));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A step never runs without a skill it names, also when it is there for
/// another workspace only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stage_without_its_skill_does_not_run() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES ('bbbbbbbb-0000-4000-8000-0000000000b1', '{ALICE}', 'b', 'B', 'b', 'personal');
             INSERT INTO skills (id, name, description, content, user_id, workspace_id) VALUES ('skill-of-b', 'B', 'd', 'c', '{ALICE}', 'bbbbbbbb-0000-4000-8000-0000000000b1');
             INSERT INTO pipeline_templates (name, description, is_preset, steps)
               SELECT s, 'Gone', false, jsonb_build_array(jsonb_build_object('name', 'One', 'topic', 'walk-auditor', 'promptTemplate', 'only stage', 'skillIds', jsonb_build_array(s)))
                 FROM (VALUES ('no-such-skill'), ('skill-of-b')) AS v(s);"
        ),
    )
    .await;
    let app = router(state(&pool));
    for skill in ["no-such-skill", "skill-of-b"] {
        let (status, body) = request(
            &app,
            "POST",
            "/api/pipelines",
            Some(json!({"templateName": skill, "description": "Check"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["pipelineId"].as_str().unwrap();
        let end = wait_for(&pool, id, &["completed", "failed", "paused", "stopped"]).await;
        let nodes: Vec<String> =
            sqlx::query_scalar("SELECT n::text FROM pipeline_nodes n WHERE pipeline_id::text = $1")
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_ne!(end, "completed", "{nodes:?}");
        assert!(
            nodes.iter().any(|n| n.contains(skill)),
            "it says which one: {nodes:?}"
        );
    }
    let sent = json!(*fake.chats.lock().unwrap()).to_string();
    assert!(!sent.contains("only stage"), "{sent}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// So does every stage of a parallel lane, which works in its own worktree,
/// and a lane that is refused goes on with the backup while the other stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lane_gets_the_workspace_instructions() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let repo = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files/repo"));
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "base",
        ],
    ] {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(done.success());
    }
    let slow = |lane: &str| json!({"when": lane, "content": "done", "delay_ms": 500});
    let refused = json!({"when": "Lane A", "refused_by": "ws-model"});
    let fake = Fake::start(vec![refused, slow("Lane A"), slow("Lane B")]).await;
    seed(&pool, &fake, root.path()).await;
    ws_models(&pool).await;
    // The run comes with its repository and a plan of two independent items.
    exec(
        &pool,
        &format!(
            "INSERT INTO workspace_projects (workspace_id, instructions) SELECT id, 'Answer in Dutch.' FROM workspaces;
             INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) SELECT id, 'role', 'walk-auditor', 'primary', 'ws-model' FROM workspaces;
             INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) SELECT id, 'topic', 'build', 'backup', 'ws-spare' FROM workspaces;
             INSERT INTO skills (id, name, description, content, user_id) SELECT 'step-skill', 'Step skill', 'd', 'STEP-SKILL-TEXT', id FROM users WHERE username = 'alice';
             UPDATE skills s SET workspace_id = w.id FROM workspaces w WHERE w.user_id = s.user_id AND w.is_default;
             INSERT INTO pipeline_templates (name, description, is_preset, steps) VALUES
               ('lanes', 'Lanes', false, '[
                 {{\"name\": \"Plan\", \"topic\": \"walk-auditor\", \"promptTemplate\": \"plan it\"}},
                 {{\"name\": \"Item\", \"topic\": \"walk-auditor\", \"promptTemplate\": \"item stage\",
                   \"loopOverPlan\": true, \"readOnly\": true, \"maxParallelItems\": 2, \"skillIds\": [\"step-skill\"]}}
               ]'::jsonb);
             CREATE FUNCTION with_repo() RETURNS trigger LANGUAGE plpgsql AS $f$
               BEGIN NEW.metadata = coalesce(NEW.metadata, '{{}}'::jsonb) || jsonb_build_object('repoPath', '{}'); RETURN NEW; END $f$;
             CREATE TRIGGER with_repo BEFORE INSERT ON pipelines FOR EACH ROW EXECUTE FUNCTION with_repo();
             CREATE FUNCTION with_plan() RETURNS trigger LANGUAGE plpgsql AS $f$
               BEGIN INSERT INTO plan_items (pipeline_id, ordinal, title, touches) VALUES
                 (NEW.id, 0, 'Lane A', '[\"a.txt\"]'), (NEW.id, 1, 'Lane B', '[\"b.txt\"]'); RETURN NULL; END $f$;
             CREATE TRIGGER with_plan AFTER INSERT ON pipelines FOR EACH ROW EXECUTE FUNCTION with_plan();",
            repo.canonicalize().unwrap().display()
        ),
    )
    .await;
    let app = router(state(&pool));
    let (status, body) = request(
        &app,
        "POST",
        "/api/pipelines",
        Some(json!({"templateName": "lanes", "description": "Check"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["pipelineId"].as_str().unwrap();
    let end = wait_for(&pool, id, &["completed", "failed", "paused", "stopped"]).await;
    let items: Vec<String> = sqlx::query_scalar("SELECT i::text FROM plan_items i")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(end, "completed", "{items:?}");
    let laned: i64 = sqlx::query_scalar("SELECT count(*) FROM plan_items WHERE lane ? 'state'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(laned, 2, "both items ran in a lane: {items:?}");
    let chats = fake.chats.lock().unwrap().clone();
    let stages: Vec<String> = chats
        .iter()
        .map(|c| c["messages"].to_string())
        .filter(|m| m.contains("item stage"))
        .collect();
    for lane in ["Lane A", "Lane B"] {
        assert!(
            stages.iter().any(|m| m.contains(lane)),
            "{lane}: {stages:?}"
        );
    }
    for sent in &stages {
        assert_eq!(
            sent.matches("# Workspace instructions").count(),
            1,
            "{sent}"
        );
        assert!(sent.contains("Answer in Dutch."), "{sent}");
        assert_eq!(sent.matches("STEP-SKILL-TEXT").count(), 1, "{sent}");
    }
    let items: Vec<Value> = chats
        .into_iter()
        .filter(|c| c["messages"].to_string().contains("item stage"))
        .collect();
    let (a, b) = (asked(&items, "Lane A"), asked(&items, "Lane B"));
    assert_eq!(a.first().unwrap(), "ws-model", "{a:?}");
    assert_eq!(a.last().unwrap(), "ws-spare", "{a:?}");
    assert!(b.iter().all(|m| m == "ws-model"), "{b:?}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A usage limit asks nobody: the run pauses until the limit should be over,
/// and the deferred-wake worker then finishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_stopped_by_a_usage_limit_resumes_by_itself() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "build it", "content": "", "tool_calls": [
            call("w1", "filesystem__write_file", &json!({"path": "built.txt", "content": "built"})),
        ]}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    let state = state(&pool);
    let app = router(Arc::clone(&state));
    fake.limited.store(true, Ordering::SeqCst);

    let (status, body) = request(
        &app,
        "POST",
        "/api/pipelines",
        Some(json!({"templateName": "walk-test", "description": "Make a file"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["pipelineId"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_for(&pool, &id, &["completed", "failed", "paused", "stopped"]).await,
        "paused"
    );
    let row = |pool: PgPool, id: String| async move {
        sqlx::query_as::<_, (Option<String>, String)>(
            "SELECT metadata->>'resumeAfter', summary FROM pipelines WHERE id = $1::uuid",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let (due, summary) = row(pool.clone(), id.clone()).await;
    assert!(summary.contains("It resumes by itself at"), "{summary}");
    let due = chrono::DateTime::parse_from_rfc3339(&due.expect("a time to resume")).unwrap();
    let wait = due.signed_duration_since(chrono::Utc::now()).num_minutes();
    assert!((55..=62).contains(&wait), "{wait}");
    // Not due yet.
    assert!(
        boot_workers::wake_deferred_pipelines(&state)
            .await
            .unwrap()
            .is_empty()
    );

    // The limit is over and the time has come.
    fake.limited.store(false, Ordering::SeqCst);
    exec(
        &pool,
        "UPDATE pipelines SET metadata = metadata || '{\"resumeAfter\": \"2020-01-01T00:00:00.000Z\"}'",
    )
    .await;
    let woken = boot_workers::wake_deferred_pipelines(&state).await.unwrap();
    assert_eq!(woken.len(), 1);
    assert_eq!(
        wait_for(&pool, &id, &["completed", "failed", "stopped"]).await,
        "completed"
    );
    assert_eq!(row(pool.clone(), id.clone()).await.0, None);
    let waiting: bool =
        sqlx::query_scalar("SELECT metadata ? 'quotaWait' FROM pipelines WHERE id = $1::uuid")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!waiting);

    drop(fake);
    pool.close().await;
    drop(pg);
}
