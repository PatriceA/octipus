//! Chat boundaries use isolated databases and model-free slash commands.
use super::*;

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn activity_redaction_counts_scoped_reads_and_rejects_foreign_sessions() {
    use octipus_security::vault::{VaultKeyRow, VaultKeys};
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        &format!("UPDATE agents SET workspace_id = '{WS_A}', error = 'diagnostic fixture value' WHERE id = 'n-a'"),
    )
    .await;
    let master = "diagnostic-test-fixture-master";
    let keys = VaultKeys::new(master).unwrap();
    for (owner, scope, ws, name, active, expired) in [
        (ALICE, "user", None, "duplicate", true, false),
        (ALICE, "workspace", Some(WS_A), "duplicate", true, false),
        ("system", "system", None, "provider", true, false),
        (ALICE, "user", None, "expired", true, true),
        (ALICE, "user", None, "inactive", false, false),
        (BOB, "user", None, "other-user", true, false),
        ("system", "system", None, "federation.identity", true, false),
    ] {
        let ct = keys
            .encrypt_for_row(
                VaultKeyRow {
                    scope,
                    user_id: owner,
                    workspace_id: ws,
                },
                "diagnostic fixture value",
            )
            .unwrap();
        sqlx::query(
            "INSERT INTO vault (user_id, scope, workspace_id, name, credential_type,
            encrypted_value, encryption_iv, encryption_auth_tag, key_version, is_active, expires_at)
            VALUES ($1, $2::vault_scope, $3::uuid, $4, 'api_key', $5, $6, $7, $8, $9,
                CASE WHEN $10 THEN now() - interval '1 day' ELSE NULL END)",
        )
        .bind(owner)
        .bind(scope)
        .bind(ws)
        .bind(name)
        .bind(ct.encrypted_value)
        .bind(ct.encryption_iv)
        .bind(ct.encryption_auth_tag)
        .bind(ct.key_version)
        .bind(active)
        .bind(expired)
        .execute(&pool)
        .await
        .unwrap();
    }
    let env: Env = [("MASTER_KEY".into(), master.into())].into();
    let state = AppState::new(None, None)
        .unwrap()
        .with_dark_groups(vec!["agents".into(), "chat".into()])
        .with_native(Native::new(pool.clone(), env));
    let app = router(Arc::new(state));
    let uri = format!("/api/agents/activity?sessionId={CHAT}");
    let read_count = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action = 'credential_accessed'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(
        call(&app, "GET", &uri, Some("bob")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(read_count().await, 0);
    for multiplier in 1..=2 {
        let (status, response) = call(&app, "GET", &uri, Some("alice")).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(!response.to_string().contains("diagnostic fixture value"));
        assert!(response.to_string().contains("[REDACTED_CREDENTIAL]"));
        assert_eq!(read_count().await, multiplier * 3);
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT name, scope::text, coalesce(access_count, '0') FROM vault ORDER BY name, scope",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        for (name, scope, count) in rows {
            let expected = match (name.as_str(), scope.as_str()) {
                ("duplicate", "workspace") => multiplier * 2,
                ("provider", "system") => multiplier,
                _ => 0,
            };
            assert_eq!(count, expected.to_string(), "{name}/{scope}");
        }
    }
    exec(
        &pool,
        "UPDATE vault SET encryption_auth_tag = 'invalid' WHERE name = 'provider'",
    )
    .await;
    let (status, response) = call(&app, "GET", &uri, Some("alice")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response["error"],
        "Agent history unavailable; credential redaction must succeed before diagnostics can be returned"
    );
    assert!(!response.to_string().contains("diagnostic fixture value"));
    pool.close().await;
    drop(pg);
}

async fn counts(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as("SELECT (SELECT count(*) FROM sessions), (SELECT count(*) FROM messages)")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn empty_session_id_creates_personal_one_shot_session() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    let started = std::time::Instant::now();
    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message":"/unknown", "sessionId":"", "oneShot":true, "channel":""}),
    )
    .await;
    eprintln!(
        "benchmark: isolated model-free chat turn: {:?} (observational)",
        started.elapsed()
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["response"]
            .as_str()
            .unwrap()
            .starts_with("Unknown command:")
    );
    let id = body["sessionId"].as_str().unwrap();
    assert!(!id.is_empty());
    assert_ne!(id, CHAT);
    let row: (String, String, String, String, String) = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, channel_type, title, context::text FROM sessions WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (
            row.0.as_str(),
            row.1.as_str(),
            row.2.as_str(),
            row.3.as_str()
        ),
        (ALICE, WS_A, "webchat", "/unknown")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&row.4).unwrap(),
        json!({"oneShot":true})
    );
    assert_eq!(counts(&pool).await, (before.0 + 1, before.1 + 2));
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/chat",
            "bob",
            json!({"message":"/help", "sessionId":id})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn refused_chat_turns_do_not_create_sessions_or_messages() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    for (token, body, expected) in [
        (
            "bob",
            json!({"message":"/help", "sessionId":CHAT}),
            StatusCode::NOT_FOUND,
        ),
        (
            "alice",
            json!({"message":"/help", "sessionId":SPACE_CHAT}),
            StatusCode::NOT_FOUND,
        ),
        (
            "alice",
            json!({"message":"/help", "sessionId":"missing"}),
            StatusCode::NOT_FOUND,
        ),
        (
            "alice",
            json!({"message":"/help", "channel":"mobile-voice"}),
            StatusCode::NOT_FOUND,
        ),
        (
            "alice",
            json!({"message":""}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "alice",
            json!({"message":"/help", "renders":vec!["x";5]}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, response) = send(&app, "POST", "/api/chat", token, body.clone()).await;
        assert_eq!(status, expected, "{body}: {response}");
        assert_eq!(counts(&pool).await, before, "{body}");
    }
    assert_eq!(
        call(&app, "GET", "/api/chat/commands", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(counts(&pool).await, before);
    pool.close().await;
    drop(pg);
}

async fn keyed(app: &Router, token: &str, body: Value) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/chat")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("idempotency-key", "chat-qa-isolated-key")
        .body(Body::from(body.to_string()))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn chat_replay_is_once_only_and_key_is_scoped_to_user() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    let body = json!({"message":"/unknown"});
    let first = keyed(&app, "alice", body.clone()).await;
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    assert_eq!(keyed(&app, "alice", body.clone()).await, first);
    assert_eq!(counts(&pool).await, (before.0 + 1, before.1 + 2));
    assert_eq!(
        keyed(&app, "alice", json!({"message":"/help"})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(counts(&pool).await, (before.0 + 1, before.1 + 2));
    let second = keyed(&app, "bob", body).await;
    assert_eq!(second.0, StatusCode::OK, "{second:?}");
    assert_ne!(second.1["sessionId"], first.1["sessionId"]);
    assert_eq!(counts(&pool).await, (before.0 + 2, before.1 + 4));
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn concurrent_chat_retries_create_one_turn() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    let body = json!({"message":"/unknown"});
    let started = std::time::Instant::now();
    let (first, second, third) = tokio::join!(
        keyed(&app, "alice", body.clone()),
        keyed(&app, "alice", body.clone()),
        keyed(&app, "alice", body.clone()),
    );
    eprintln!(
        "benchmark: three concurrent model-free chat retries: {:?} (observational)",
        started.elapsed()
    );
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    assert_eq!(second, first);
    assert_eq!(third, first);
    assert_eq!(keyed(&app, "alice", body).await, first);
    assert_eq!(counts(&pool).await, (before.0 + 1, before.1 + 2));
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn rejected_chat_does_not_reserve_the_retry_key() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    for rejected in [
        json!({"message":""}),
        json!({"message":"/help", "sessionId":SPACE_CHAT}),
        json!({"message":"/help", "sessionId":"missing"}),
    ] {
        let expected = if rejected["message"] == "" {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::NOT_FOUND
        };
        let response = keyed(&app, "alice", rejected).await;
        assert_eq!(response.0, expected, "{response:?}");
        assert_eq!(counts(&pool).await, before);
    }
    let valid = json!({"message":"/unknown"});
    let accepted = keyed(&app, "alice", valid.clone()).await;
    assert_eq!(accepted.0, StatusCode::OK, "{accepted:?}");
    assert_eq!(keyed(&app, "alice", valid).await, accepted);
    let conflict = keyed(&app, "alice", json!({"message":"/help"})).await;
    assert_eq!(conflict.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(conflict.1["code"], "idempotency_key_reused");
    assert_eq!(counts(&pool).await, (before.0 + 1, before.1 + 2));
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn agent_history_paging_and_foreign_mutations_preserve_scope() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    for (query, limit, offset, length) in [
        ("limit=0&offset=-1", 50, 0, 1),
        ("limit=-5", 1, 0, 1),
        ("limit=201", 200, 0, 1),
        ("limit=1&offset=1", 1, 1, 0),
    ] {
        let (status, page) =
            call(&app, "GET", &format!("/api/agents?{query}"), Some("alice")).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["limit"], limit);
        assert_eq!(page["offset"], offset);
        assert_eq!(page["total"], 1);
        assert_eq!(page["agents"].as_array().unwrap().len(), length);
        assert_eq!(page["hasMore"], false);
    }
    for (method, path) in [
        ("GET", "/api/agents/n-a"),
        ("GET", "/api/agents/n-a/events"),
        ("POST", "/api/agents/n-a/stop"),
        ("DELETE", "/api/agents/n-a"),
    ] {
        assert_eq!(
            call(&app, method, path, Some("bob")).await.1,
            json!({"error":"Agent not found"})
        );
    }
    let status: String = sqlx::query_scalar("SELECT status::text FROM agents WHERE id = 'n-a'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "running");
    let (_, own) = call(&app, "GET", "/api/agents/n-a", Some("alice")).await;
    assert_eq!(own["id"], "n-a", "{own}");
    pool.close().await;
    drop(pg);
}

const GATE: u32 = 1000;

/// A fake OpenAI-compatible provider: every chat call is recorded and
/// answered with `reply-<n>`, as JSON or as one SSE chunk. A call whose last
/// message says `HANG` gets no answer before its caller gives up.
pub(super) struct FakeProvider {
    v1: String,
    seen: Arc<std::sync::Mutex<Vec<Value>>>,
    /// Every answer passes here; [`FakeProvider::hold`] closes it.
    gate: Arc<tokio::sync::Semaphore>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl FakeProvider {
    pub(super) async fn start() -> Self {
        use axum::response::IntoResponse;
        let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
        let rec = Arc::clone(&seen);
        let gate = Arc::new(tokio::sync::Semaphore::new(GATE as usize));
        let pass = Arc::clone(&gate);
        let provider = Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let (rec, pass) = (Arc::clone(&rec), Arc::clone(&pass));
                async move {
                    let n = {
                        let mut seen = rec.lock().unwrap();
                        seen.push(body.clone());
                        seen.len()
                    };
                    drop(pass.acquire().await.unwrap());
                    let last = body["messages"].as_array().and_then(|m| m.last());
                    if last.is_some_and(|m| m.to_string().contains("HANG")) {
                        tokio::time::sleep(std::time::Duration::from_mins(1)).await;
                    }
                    let reply = format!("reply-{n}");
                    let model = body["model"].clone();
                    let usage =
                        json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12});
                    if body["stream"] == json!(true) {
                        let chunk = |delta: Value, finish: Value| {
                            json!({"id": "c1", "object": "chat.completion.chunk", "created": 0, "model": model,
                                   "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                        };
                        let mut tail = chunk(json!({}), Value::Null);
                        tail["choices"] = json!([]);
                        tail["usage"] = usage;
                        let sse: String = [
                            chunk(json!({"role": "assistant", "content": reply}), Value::Null),
                            chunk(json!({}), json!("stop")),
                            tail,
                        ]
                        .iter()
                        .map(|c| format!("data: {c}\n\n"))
                        .collect::<Vec<_>>()
                        .concat()
                            + "data: [DONE]\n\n";
                        ([("content-type", "text/event-stream")], sse).into_response()
                    } else {
                        axum::Json(json!({"id": "c1", "object": "chat.completion", "created": 0, "model": model,
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": reply}, "finish_reason": "stop"}],
                            "usage": usage}))
                        .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let v1 = format!("http://{}/v1", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            axum::serve(listener, provider)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        Self {
            v1,
            seen,
            gate,
            stop: Some(stop),
        }
    }

    /// Holds every answer until the permit is dropped.
    pub(super) async fn hold(&self) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(&self.gate)
            .acquire_many_owned(GATE)
            .await
            .unwrap()
    }

    /// Waits until the model was asked `n` times in all.
    pub(super) async fn asked(&self, n: usize) {
        tokio::time::timeout(std::time::Duration::from_mins(1), async {
            while self.seen.lock().unwrap().len() < n {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the model was not asked");
    }

    pub(super) fn calls(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for FakeProvider {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// A custom-openai row on the fake provider, `hosting` its data policy.
pub(super) async fn model_row(
    pool: &PgPool,
    fake: &FakeProvider,
    name: &str,
    hosting: &str,
    default: bool,
) {
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
         VALUES ($1, 'custom-openai', $1, $2, $3::jsonb, true, $4, true)",
    )
    .bind(name)
    .bind(&fake.v1)
    .bind(
        json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
               "dataPolicy": {"hosting": hosting}})
            .to_string(),
    )
    .bind(default)
    .execute(pool)
    .await
    .unwrap();
}

pub(super) async fn setting(pool: &PgPool, key: &str, value: &str, kind: &str) {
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

async fn add_monitor(pool: &PgPool, name: &str, source: Value) {
    sqlx::query(
        "INSERT INTO monitors (user_id, session_id, role, name, continuation, source, interval_seconds, deadline)
         VALUES ($1::uuid, $2::uuid, 'general', $3, 'SAVED_ACTION_SENTINEL', $4::jsonb, 10, now()+interval '1 hour')",
    )
    .bind(ALICE).bind(CHAT).bind(name).bind(source.to_string()).execute(pool).await.unwrap();
}

#[tokio::test]
async fn monitor_large_events_preserve_exact_changed_baselines() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["sessions"]);
    let uri = format!("/api/sessions/{CHAT}/monitors/events");
    let source = json!({"kind":"event","type":"monitor.test",
        "condition":{"path":"payload.content","operator":"changed"},
        "fallback":{"kind":"tool","name":"missing"}});
    add_monitor(&pool, "change", source).await;
    // A legacy mixed baseline may belong to the fallback.
    sqlx::query(r#"UPDATE monitors SET previous = '{"value":"legacy"}' WHERE name='change'"#)
        .execute(&pool)
        .await
        .unwrap();
    add_monitor(
        &pool,
        "tail",
        json!({"kind":"event","type":"monitor.test",
        "condition":{"path":"payload.content","operator":"contains","value":"guard_faults"}}),
    )
    .await;
    let large = format!("{}\0guard_faults", "x".repeat(174_000));
    for content in ["small", "small", &large, &large, &large] {
        let (status, body) = call_json(
            &app,
            "POST",
            &uri,
            "alice",
            &json!({"type":"monitor.test","payload":{"content":content}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, reason, baseline, count): (String, String, String, String) = sqlx::query_as(
        "SELECT status, observation->>'reason', previous->'event'->>'value',
            observation->'value'->>'consecutiveFailures' FROM monitors WHERE name = 'change'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (
            status.as_str(),
            reason.as_str(),
            baseline.as_str(),
            count.as_str()
        ),
        ("ready", "probe_error", "small", "3")
    );
    let preview: String = sqlx::query_scalar(
        "SELECT observation->'value'->>'preview' FROM monitors WHERE name='tail' AND status='ready' AND observation->>'reason'='matched'")
        .fetch_one(&pool).await.unwrap();
    assert!(preview.len() <= 16_000 && preview.contains("guard_faults"));
    let (status, _) = call_json(
        &app,
        "POST",
        &uri,
        "alice",
        &json!({"type":"monitor.test","payload":"x".repeat(1_048_577)}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

async fn run_monitor(pool: &PgPool, name: &str) -> (String, Option<String>, Option<String>) {
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    let _router = router(Arc::clone(&state));
    let tasks = octipus_api::boot_workers::start(&state);
    let result = tokio::time::timeout(std::time::Duration::from_secs(45), async {
        loop {
            sqlx::query("UPDATE monitors SET next_check_at=now() WHERE status='armed' AND lease_token IS NULL AND next_check_at > now()")
                .execute(pool).await.unwrap();
            let status: String = sqlx::query_scalar(
                 "SELECT status FROM monitors WHERE name=$1").bind(name).fetch_one(pool).await.unwrap();
            if status == "completed" || status == "blocked" {break;}
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }).await;
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    result.unwrap();
    sqlx::query_as("SELECT observation->>'reason', observation->'value'->>'consecutiveFailures', last_error FROM monitors WHERE name=$1 AND status='completed'").bind(name).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn monitor_reads_large_file_and_rechecks_before_delivery() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    seed_roles(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "monitor-test", "cloud", true).await;
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(
        files.join("status.json"),
        json!({"a":"x".repeat(174_000),"guard_faults":1}).to_string(),
    )
    .unwrap();
    setting(
        &pool,
        "workspace.rootPath",
        &root.path().to_string_lossy(),
        "string",
    )
    .await;
    add_monitor(&pool, "file", json!({"kind":"tool","name":"filesystem__read_file",
        "args":{"path":"status.json"},"condition":{"path":"content","operator":"contains","value":"guard_faults"}})).await;
    let (reason, _, error) = run_monitor(&pool, "file").await;
    assert_eq!(reason, "matched", "{error:?}");
    assert!(fake.calls().iter().any(|call| {
        let text = sent_text(call);
        text.contains("guard_faults")
            && text.contains("conditionMet")
            && !text.contains(&"x".repeat(16_000))
    }));
}

#[tokio::test]
async fn monitor_repeated_probe_error_wakes_without_saved_action() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "monitor-test", "cloud", true).await;
    add_monitor(&pool, "broken", json!({"kind":"tool","name":"missing"})).await;
    let (reason, count, error) = run_monitor(&pool, "broken").await;
    assert_eq!(reason, "probe_error");
    assert_eq!(count.as_deref(), Some("3"));
    assert_eq!(error.as_deref(), Some("Unknown monitor probe"));
    let calls = fake.calls();
    assert!(
        calls
            .iter()
            .any(|call| sent_text(call).contains("The condition was not confirmed"))
    );
    assert!(
        calls
            .iter()
            .all(|call| !sent_text(call).contains("SAVED_ACTION_SENTINEL"))
    );
}

async fn insert_monitor_fixtures(pool: &PgPool) {
    let now = chrono::Utc::now();
    let at = (now - chrono::Duration::minutes(1)).to_rfc3339();
    let event = json!({
        "kind": "event", "type": "monitor.test",
        "condition": {"path": "payload.state", "operator": "equals", "value": "finished"}
    });
    for (name, generation, source, minutes, status) in [
        (
            "due timer",
            "",
            json!({"kind": "time", "at": at}),
            5,
            "armed",
        ),
        (
            "expired timer",
            "",
            json!({"kind": "time", "at": at}),
            -1,
            "armed",
        ),
        (
            "old generation",
            "cleared",
            json!({"kind": "time", "at": at}),
            5,
            "armed",
        ),
        (
            "interrupted delivery",
            "",
            json!({"kind": "time", "at": at}),
            5,
            "delivering",
        ),
        ("gateway signal", "", event, 5, "armed"),
    ] {
        sqlx::query(
            "INSERT INTO monitors (user_id, session_id, generation, role, name, continuation, source,
                                   interval_seconds, deadline, status, lease_until)
             VALUES ($1::uuid, $2::uuid, $3, 'general', $4, 'Report this fixture result', $5::jsonb,
                     30, $6::timestamptz, $7, CASE WHEN $7 = 'delivering' THEN now() - interval '1 minute' END)",
        )
        .bind(ALICE)
        .bind(CHAT)
        .bind(generation)
        .bind(name)
        .bind(source.to_string())
        .bind((now + chrono::Duration::minutes(minutes)).to_rfc3339())
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn boot_workers_check_and_deliver_session_monitors() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "monitor-test", "cloud", true).await;
    insert_monitor_fixtures(&pool).await;

    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    let _router = router(Arc::clone(&state));
    let hub = state.gateway().unwrap().hub();
    let (wake_events, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    let subscription = hub.bus().subscribe(
        "chat.response",
        Arc::new(move |event| {
            if event.event.session_id.as_deref() == Some(CHAT)
                && event.event.payload["monitorWake"] == true
            {
                let _ = wake_events.send(());
            }
        }),
    );
    let tasks = octipus_api::boot_workers::start(&state);
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut signalled = false;
        loop {
            let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
                "SELECT name, status, observation->>'reason' FROM monitors ORDER BY name",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            let has = |name: &str, status: &str, reason: Option<&str>| {
                rows.iter()
                    .any(|(n, s, r)| n == name && s == status && r.as_deref() == reason)
            };
            if has("due timer", "completed", Some("matched"))
                && has("expired timer", "completed", Some("timeout"))
                && has("interrupted delivery", "blocked", None)
                && has("old generation", "cancelled", None)
            {
                if has("gateway signal", "completed", Some("matched")) {
                    break;
                }
                if !signalled {
                    let hub = state.gateway().unwrap().hub();
                    hub.publish_event(octipus_agent::hub::NewEvent::new(
                        "monitor.test",
                        "fixture",
                        Some(ALICE),
                        Some(CHAT),
                        json!({"state": "finished"}),
                    ));
                    signalled = true;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await;
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    hub.bus().unsubscribe(subscription);
    if result.is_err() {
        let rows: Vec<(String, String, Option<String>)> =
            sqlx::query_as("SELECT name, status, last_error FROM monitors ORDER BY name")
                .fetch_all(&pool)
                .await
                .unwrap();
        panic!("session monitor workers did not finish in time: {rows:?}");
    }
    for _ in 0..3 {
        wakes
            .try_recv()
            .expect("a completed monitor marks its chat response");
    }
    assert!(
        fake.calls()
            .iter()
            .any(|call| sent_text(call).contains("Monitor wake-up"))
    );
}

pub(super) type GatewaySocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) async fn gateway_frame(
    ws: &mut GatewaySocket,
    matches: impl Fn(&Value) -> bool,
) -> Value {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(message) = ws.next().await {
            if let Message::Text(text) = message.unwrap() {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert_ne!(value["type"], "error", "{value}");
                if matches(&value) {
                    return value;
                }
            }
        }
        panic!("Gateway closed before the expected frame");
    })
    .await
    .expect("Gateway frame within 10 seconds")
}

async fn gateway_turn(ws: &mut GatewaySocket, message: &str) -> Value {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    ws.send(Message::Text(
        json!({"type": "chat.send", "sessionId": CHAT, "content": message, "turnId": message})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let response = gateway_frame(ws, |v| {
        v["event"]["type"] == "chat.response" && v["event"]["payload"]["turnId"] == message
    })
    .await;
    assert_eq!(response["event"]["sessionId"], CHAT, "{response}");
    response["event"]["payload"]["response"].clone()
}

#[tokio::test]
async fn gateway_chat_honors_a_live_zero_session_token_budget() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "budget-model", "cloud", true).await;
    setting(&pool, "agent.maxTokenBudget", "10000000", "number").await;
    exec(
        &pool,
        &format!("UPDATE sessions SET token_count = 10000001 WHERE id = '{CHAT}'"),
    )
    .await;
    let app = app(&pool, &["agents", "chat", "gateway", "settings"]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    ws.send(Message::Text(json!({"type": "auth", "method": "session_token", "credentials": {"token": "alice"}, "clientType": "webchat"}).to_string().into())).await.unwrap();
    gateway_frame(&mut ws, |v| v["type"] == "auth_ok").await;
    ws.send(Message::Text(
        json!({"type": "subscribe", "patterns": ["*"]})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let refused = gateway_turn(&mut ws, "finite-cap").await;
    assert_eq!(refused["outcome"], "failed", "{refused}");
    assert!(
        refused["response"]
            .as_str()
            .unwrap()
            .contains("10,000,001 / 10,000,000"),
        "{refused}"
    );
    assert!(fake.calls().is_empty());

    // Use the administrator's normal setting route while the same socket and
    // agent service are still up. No host restart or new conversation.
    let (status, saved) = send(
        &app,
        "PUT",
        "/api/settings/agent.maxTokenBudget",
        "admin",
        json!({"value": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["success"], true, "{saved}");
    let persisted: String =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'agent.maxTokenBudget'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(persisted, "0");

    let answer = gateway_turn(&mut ws, "unlimited-default").await;
    assert_eq!(answer["outcome"], "success", "{answer}");
    assert!(
        answer["response"].as_str().unwrap().starts_with("reply-"),
        "{answer}"
    );
    let calls = fake.calls();
    assert!(
        calls
            .iter()
            .any(|request| sent_text(request).contains("unlimited-default"))
    );

    exec(
        &pool,
        &format!("UPDATE sessions SET context = coalesce(context, '{{}}'::jsonb) || '{{\"tokenBudget\":2000000}}'::jsonb WHERE id = '{CHAT}'"),
    )
    .await;
    let refused = gateway_turn(&mut ws, "explicit-cap").await;
    assert_eq!(refused["outcome"], "failed", "{refused}");
    let message = refused["response"].as_str().unwrap();
    assert!(
        message.contains("/ 2,000,000 tokens") && message.contains("explicit tokenBudget override"),
        "{refused}"
    );
    assert_eq!(fake.calls().len(), calls.len());

    ws.close(None).await.unwrap();
    server.abort();
}

/// Every message text the provider was sent on call `i`.
pub(super) fn sent_text(call: &Value) -> String {
    call["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| match &m["content"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Review finding 1: a session holding level-4 content runs on the local
/// row, never the remote default; with no local row the turn is refused
/// before anything leaves.
#[tokio::test]
async fn protected_session_turns_stay_on_local_models() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    model_row(&pool, &fake, "local-model", "local", false).await;
    setting(&pool, "modules.enabled", r#"["protection"]"#, "json").await;
    sqlx::query("UPDATE sessions SET protection_level = 4 WHERE id = $1::uuid")
        .bind(CHAT)
        .execute(&pool)
        .await
        .unwrap();
    let app = app(&pool, &["agents", "chat"]);

    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message": "hello there", "sessionId": CHAT}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let models: Vec<Value> = fake.calls().iter().map(|c| c["model"].clone()).collect();
    assert!(!models.is_empty(), "{body}");
    assert!(models.iter().all(|m| m == "local-model"), "{models:?}");

    sqlx::query("DELETE FROM model_config WHERE name = 'local-model'")
        .execute(&pool)
        .await
        .unwrap();
    let before = fake.calls().len();
    let (_, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message": "and again", "sessionId": CHAT}),
    )
    .await;
    assert_eq!(fake.calls().len(), before, "{body}");
    assert!(
        body.to_string().contains("which stays on local models"),
        "{body}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Review finding 2: transcript rows written before the first native
/// snapshot stay in the conversation on every later turn.
#[tokio::test]
async fn seeded_transcript_survives_successive_turns() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    sqlx::query(
        "INSERT INTO messages (session_id, role, content, metadata, created_at) VALUES
           ($1::uuid, 'user', 'remember the word alpha-7731', '{}', now() - interval '2 minutes'),
           ($1::uuid, 'assistant', 'noted', '{}', now() - interval '1 minute')",
    )
    .bind(CHAT)
    .execute(&pool)
    .await
    .unwrap();
    let app = app(&pool, &["agents", "chat"]);

    for (turn, message) in ["first turn", "second turn", "third turn"]
        .iter()
        .enumerate()
    {
        let before = fake.calls().len();
        let (status, body) = send(
            &app,
            "POST",
            "/api/chat",
            "alice",
            json!({"message": message, "sessionId": CHAT}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "turn {turn}: {body}");
        let calls = fake.calls();
        assert!(calls.len() > before, "turn {turn}: {body}");
        let text = sent_text(&calls[calls.len() - 1]);
        assert!(
            text.contains("alpha-7731"),
            "turn {turn} lost the seeded row:\n{text}"
        );
        if turn > 0 {
            assert!(text.contains("first turn"), "turn {turn}:\n{text}");
        }
    }
    let snapshot: String = sqlx::query_scalar(
        "SELECT coalesce(native_conversation, context->'nativeConversation')::text FROM sessions WHERE id = $1::uuid",
    )
    .bind(CHAT)
    .fetch_one(&pool)
    .await
    .unwrap();
    let snapshot: Value = serde_json::from_str(&snapshot).unwrap();
    assert!(
        snapshot["messages"].to_string().contains("alpha-7731"),
        "{snapshot}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Review finding 4: validated `fileRefs` reach the model as the attached
/// files block; unclassified ones are refused while protection is on.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn attached_files_reach_the_model() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("notes.txt"), "attached-content-5521").unwrap();
    setting(
        &pool,
        "workspace.rootPath",
        &root.path().to_string_lossy(),
        "string",
    )
    .await;
    let app = app(&pool, &["agents", "chat"]);

    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message": "summarise the file", "sessionId": CHAT,
               "fileRefs": [{"path": "notes.txt", "protectionLevel": 1}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let calls = fake.calls();
    let text = sent_text(calls.last().unwrap());
    assert!(
        text.contains("--- notes.txt (path notes.txt; version "),
        "{text}"
    );
    assert!(text.contains("attached-content-5521"), "{text}");

    setting(&pool, "modules.enabled", r#"["protection"]"#, "json").await;
    let app = super::app(&pool, &["agents", "chat"]);
    let before = fake.calls().len();
    let (_, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message": "again", "sessionId": CHAT, "fileRefs": [{"path": "notes.txt"}]}),
    )
    .await;
    assert_eq!(fake.calls().len(), before, "{body}");
    assert!(
        body.to_string().contains("have not been classified"),
        "{body}"
    );
    let level: i16 =
        sqlx::query_scalar("SELECT protection_level FROM sessions WHERE id = $1::uuid")
            .bind(CHAT)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(level, 1, "refused attachments must not raise protection");

    // Confidential, and no local model could read it: the conversation is not
    // raised to a level nothing here can answer at.
    let (_, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message": "again", "sessionId": CHAT,
               "fileRefs": [{"path": "notes.txt", "protectionLevel": 3}]}),
    )
    .await;
    assert_eq!(fake.calls().len(), before, "{body}");
    let said = body.to_string();
    assert!(
        said.contains("no local model is set up") && said.contains("Models page"),
        "{body}"
    );
    let level: i16 =
        sqlx::query_scalar("SELECT protection_level FROM sessions WHERE id = $1::uuid")
            .bind(CHAT)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(level, 1, "the conversation goes on without the file");

    model_row(&pool, &fake, "local-model", "local", false).await;
    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message": "read confidential attachment", "sessionId": CHAT,
               "fileRefs": [{"path": "notes.txt", "protectionLevel": 4}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let calls = fake.calls();
    assert!(calls.len() > before, "{body}");
    assert!(calls[before..].iter().all(|c| c["model"] == "local-model"));
    assert!(sent_text(calls.last().unwrap()).contains("attached-content-5521"));
    let level: i16 =
        sqlx::query_scalar("SELECT protection_level FROM sessions WHERE id = $1::uuid")
            .bind(CHAT)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        level, 4,
        "attachment classification must precede model selection"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `protection.localModel` names the local model that steps in.
#[tokio::test]
async fn the_chosen_local_model_answers_for_protected_content() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    model_row(&pool, &fake, "a-local", "local", false).await;
    model_row(&pool, &fake, "b-local", "local", false).await;
    setting(&pool, "modules.enabled", r#"["protection"]"#, "json").await;
    setting(&pool, "protection.localModel", "b-local", "string").await;
    exec(
        &pool,
        &format!("UPDATE sessions SET protection_level = 4 WHERE id = '{CHAT}'"),
    )
    .await;
    let app = app(&pool, &["agents", "chat"]);
    let ask = || {
        send(
            &app,
            "POST",
            "/api/chat",
            "alice",
            json!({"message": "hello there", "sessionId": CHAT}),
        )
    };
    let (status, body) = ask().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ran = models_from(&fake, 0);
    assert!(
        !ran.is_empty() && ran.iter().all(|m| m == "b-local"),
        "{ran:?}"
    );

    // Gone: the next local one, never the remote.
    exec(&pool, "DELETE FROM model_config WHERE name = 'b-local'").await;
    let (_, body) = ask().await;
    let later = models_from(&fake, ran.len());
    assert!(
        !later.is_empty() && later.iter().all(|m| m == "a-local"),
        "{later:?} {body}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Review finding 3: an answer to the caller's own request that already
/// expired gets its recorded reason, as Node's `resolveWithoutWaiter`; a
/// foreign or unknown id stays not found.
#[tokio::test]
async fn expired_approval_answers_name_their_reason() {
    const ORPHANED: &str = "This approval request has expired: the server restarted while it was waiting, so the agent that asked is no longer running. Ask again to rerun the step.";
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let id: String = sqlx::query_scalar(
        "INSERT INTO agent_approvals (id, user_id, agent_id, session_id, boot_id, summary, question, status, response)
         VALUES (gen_random_uuid(), $1::uuid, 'a1', $2::uuid, 'old-boot', 's', 'q', 'expired', $3)
         RETURNING id::text",
    )
    .bind(ALICE)
    .bind(CHAT)
    .bind(ORPHANED)
    .fetch_one(&pool)
    .await
    .unwrap();
    let app = app(&pool, &["agents", "chat"]);
    let answer = |who: &'static str| {
        let (app, id) = (app.clone(), id.clone());
        async move {
            send(
                &app,
                "POST",
                "/api/chat/approve",
                who,
                json!({"requestId": id, "approved": true}),
            )
            .await
        }
    };
    assert_eq!(
        answer("alice").await,
        (StatusCode::OK, json!({"error": ORPHANED}))
    );
    assert_eq!(
        answer("bob").await,
        (
            StatusCode::OK,
            json!({"error": "Approval request not found or already resolved"})
        )
    );
    // Node still owns pending approval waiters while these routes are dark.
    sqlx::query(
        "UPDATE agent_approvals SET status = 'pending', response = NULL WHERE id = $1::uuid",
    )
    .bind(&id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        answer("alice").await,
        (
            StatusCode::OK,
            json!({"error": "Approval request not found or already resolved"})
        )
    );
    let row: (String, Option<String>) =
        sqlx::query_as("SELECT status, response FROM agent_approvals WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, ("pending".to_owned(), None));
    assert_eq!(
        call(&app, "GET", "/api/chat/approvals/pending", Some("alice")).await,
        (StatusCode::OK, json!({"approvals": []}))
    );
    pool.close().await;
    drop(pg);
}

/// Only Node's two known expiry reasons are public. Answering never mutates
/// persisted approvals while Node owns their waiters, even for an admin.
#[tokio::test]
async fn approval_answers_preserve_resolved_rows_and_scope_timeout_reasons() {
    const TIMEOUT: &str = "This approval request has expired: nobody answered in time, so the agent carried on without it.";
    const NOT_FOUND: &str = "Approval request not found or already resolved";
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    for (state, reason, expected) in [
        ("expired", Some(TIMEOUT), TIMEOUT),
        ("expired", Some("private unrecognized reason"), NOT_FOUND),
        ("expired", None, NOT_FOUND),
        ("approved", Some(TIMEOUT), NOT_FOUND),
        ("denied", Some(TIMEOUT), NOT_FOUND),
        ("pending", Some(TIMEOUT), NOT_FOUND),
    ] {
        let id: String = sqlx::query_scalar(
            "INSERT INTO agent_approvals (id, user_id, agent_id, session_id, boot_id, summary, question, status, response)
             VALUES (gen_random_uuid(), $1::uuid, 'a1', $2::uuid, 'old-boot', 's', 'q', $3, $4)
             RETURNING id::text",
        )
        .bind(ALICE)
        .bind(CHAT)
        .bind(state)
        .bind(reason)
        .fetch_one(&pool)
        .await
        .unwrap();
        for (who, error) in [
            ("alice", expected),
            ("bob", NOT_FOUND),
            ("admin", NOT_FOUND),
        ] {
            for approved in [false, true] {
                assert_eq!(
                    send(
                        &app,
                        "POST",
                        "/api/chat/approve",
                        who,
                        json!({"requestId": id, "approved": approved, "response": "replacement"}),
                    )
                    .await,
                    (StatusCode::OK, json!({"error": error})),
                    "state={state}, caller={who}, approved={approved}"
                );
            }
        }
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT status, response FROM agent_approvals WHERE id = $1::uuid")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row, (state.to_owned(), reason.map(str::to_owned)));
    }
    for id in ["", "not-a-uuid", "00000000-0000-4000-8000-000000000000"] {
        assert_eq!(
            send(
                &app,
                "POST",
                "/api/chat/approve",
                "alice",
                json!({"requestId": id, "approved": false}),
            )
            .await,
            (StatusCode::OK, json!({"error": NOT_FOUND}))
        );
    }
    pool.close().await;
    drop(pg);
}

/// Protection fallback must use Node's modelCandidates access boundary.
#[tokio::test]
async fn protection_fallback_respects_install_access_and_personal_ownership() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "a-personal-remote", "cloud", false).await;
    model_row(&pool, &fake, "install-local", "local", true).await;
    model_row(&pool, &fake, "b-other-local", "local", false).await;
    model_row(&pool, &fake, "c-disabled-local", "local", false).await;
    model_row(&pool, &fake, "z-personal-local", "local", false).await;
    exec(&pool, &format!(
        "UPDATE users SET is_admin = false, install_models = false WHERE id = '{ALICE}';
         UPDATE model_config SET owner_user_id = '{ALICE}' WHERE name IN ('a-personal-remote', 'c-disabled-local', 'z-personal-local');
         UPDATE model_config SET owner_user_id = '{BOB}' WHERE name = 'b-other-local';
         UPDATE model_config SET is_enabled = false WHERE name IN ('c-disabled-local', 'z-personal-local');
         UPDATE sessions SET protection_level = 4 WHERE id = '{CHAT}';"
    )).await;
    setting(&pool, "modules.enabled", r#"["protection"]"#, "json").await;
    let app = app(&pool, &["agents", "chat"]);
    let (_, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message":"protected content", "sessionId":CHAT}),
    )
    .await;
    assert!(fake.calls().is_empty(), "{body}");
    assert!(
        body.to_string().contains("which stays on local models"),
        "{body}"
    );

    exec(
        &pool,
        "UPDATE model_config SET is_enabled = true WHERE name = 'z-personal-local'",
    )
    .await;
    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message":"use my local model", "sessionId":CHAT}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let calls = fake.calls();
    assert!(!calls.is_empty(), "{body}");
    assert!(
        calls.iter().all(|c| c["model"] == "z-personal-local"),
        "{calls:?}"
    );

    exec(
        &pool,
        &format!("UPDATE users SET install_models = true WHERE id = '{ALICE}'"),
    )
    .await;
    let before = fake.calls().len();
    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message":"install access restored", "sessionId":CHAT}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let calls = fake.calls();
    assert!(calls.len() > before, "{body}");
    assert!(
        calls[before..]
            .iter()
            .all(|c| c["model"] == "install-local")
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Reject malformed classification anywhere in a batch before starting a turn.
#[tokio::test]
async fn invalid_attachment_levels_leave_provider_and_session_untouched() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let protection_before: Option<i16> =
        sqlx::query_scalar("SELECT protection_level FROM sessions WHERE id = $1::uuid")
            .bind(CHAT)
            .fetch_one(&pool)
            .await
            .unwrap();
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "local-model", "local", true).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    for enabled in [false, true] {
        setting(
            &pool,
            "modules.enabled",
            if enabled { r#"["protection"]"# } else { "[]" },
            "json",
        )
        .await;
        for level in [
            json!(0),
            json!(-1),
            json!(5),
            json!(1.5),
            json!(3.999_999),
            json!(1e100),
            json!("4"),
            Value::Null,
            json!(true),
            json!([]),
            json!({}),
        ] {
            for invalid_first in [false, true] {
                let valid = json!({"path":"classified.txt", "protectionLevel":4.0});
                let invalid = json!({"path":"invalid.txt", "protectionLevel":level});
                let refs = if invalid_first {
                    vec![invalid, valid]
                } else {
                    vec![valid, invalid]
                };
                let (status, body) = send(
                    &app,
                    "POST",
                    "/api/chat",
                    "alice",
                    json!({"message":"read files", "sessionId":CHAT, "fileRefs":refs}),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{enabled} {level} {invalid_first}: {body}"
                );
                assert!(fake.calls().is_empty(), "{body}");
                assert_eq!(counts(&pool).await, before, "{body}");
                let stored: Option<i16> =
                    sqlx::query_scalar("SELECT protection_level FROM sessions WHERE id = $1::uuid")
                        .bind(CHAT)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(
                    stored, protection_before,
                    "{enabled} {level} {invalid_first}: {body}"
                );
            }
        }
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Batch order and later lower-classified files cannot reduce carried protection.
#[tokio::test]
async fn mixed_attachment_levels_raise_to_maximum_and_never_lower() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "local-model", "local", true).await;
    let app = app(&pool, &["agents", "chat"]);
    for enabled in [false, true] {
        setting(
            &pool,
            "modules.enabled",
            if enabled { r#"["protection"]"# } else { "[]" },
            "json",
        )
        .await;
        exec(
            &pool,
            &format!("UPDATE sessions SET protection_level = 1 WHERE id = '{CHAT}'"),
        )
        .await;
        for levels in [[1.0, 4.0, 2.0], [3.0, 2.0, 1.0]] {
            let refs: Vec<Value> = levels
                .into_iter()
                .map(|level| json!({"path":"missing.txt", "protectionLevel":level}))
                .collect();
            let before = fake.calls().len();
            let (status, body) = send(
                &app,
                "POST",
                "/api/chat",
                "alice",
                json!({"message":"read classified files", "sessionId":CHAT, "fileRefs":refs}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{enabled} {levels:?}: {body}");
            assert!(fake.calls().len() > before, "{body}");
            let stored: i16 =
                sqlx::query_scalar("SELECT protection_level FROM sessions WHERE id = $1::uuid")
                    .bind(CHAT)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(stored, 4, "{enabled} {levels:?}: {body}");
        }
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// JSON integer, decimal and exponent spellings classify identically.
#[tokio::test]
async fn attachment_numeric_levels_match_validation_with_protection_on_and_off() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "local-model", "local", true).await;
    let app = app(&pool, &["agents", "chat"]);
    for enabled in [false, true] {
        setting(
            &pool,
            "modules.enabled",
            if enabled { r#"["protection"]"# } else { "[]" },
            "json",
        )
        .await;
        for (number, expected) in [
            ("1", 1_i16),
            ("1.0", 1),
            ("1e0", 1),
            ("2.0", 2),
            ("3e0", 3),
            ("4.0", 4),
        ] {
            exec(
                &pool,
                &format!("UPDATE sessions SET protection_level = 1 WHERE id = '{CHAT}'"),
            )
            .await;
            let before = fake.calls().len();
            // Keep the numeric spelling intact through the HTTP boundary.
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header("authorization", "Bearer alice")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"message":"read attachment {enabled} {number}","sessionId":"{CHAT}","fileRefs":[{{"path":"missing.txt","protectionLevel":{number}}}]}}"#
                )))
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
            let response = app.clone().oneshot(req).await.unwrap();
            let status = response.status();
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(status, StatusCode::OK, "{enabled} {number}: {body}");
            assert!(fake.calls().len() > before, "{enabled} {number}: {body}");
            let stored: i16 =
                sqlx::query_scalar("SELECT protection_level FROM sessions WHERE id = $1::uuid")
                    .bind(CHAT)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(stored, expected, "{enabled} {number}: {body}");
        }
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `app` with the gateway, whose handler owns the `/model` overrides.
fn chat_app(pool: &PgPool) -> Router {
    app(pool, &["gateway", "agents", "chat", "sessions"])
}

async fn turn(app: &Router, body: Value) -> Value {
    let (status, reply) = send(app, "POST", "/api/chat", "alice", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    reply
}

/// The models the provider was asked for since call `from`.
fn models_from(fake: &FakeProvider, from: usize) -> Vec<Value> {
    fake.calls()[from..]
        .iter()
        .map(|c| c["model"].clone())
        .collect()
}

/// `model` picks the root's model for one turn; the session keeps its own.
/// One the caller cannot use is refused before anything is stored.
#[tokio::test]
async fn a_turn_runs_on_the_model_its_request_names() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    for (name, default) in [("first-model", true), ("Second-Model", false)] {
        model_row(&pool, &fake, name, "cloud", default).await;
    }
    for name in ["off-model", "bob-model"] {
        model_row(&pool, &fake, name, "cloud", false).await;
    }
    sqlx::query("UPDATE model_config SET is_enabled = false WHERE name = 'off-model'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE model_config SET owner_user_id = $1::uuid WHERE name = 'bob-model'")
        .bind(BOB)
        .execute(&pool)
        .await
        .unwrap();
    let app = chat_app(&pool);

    let before = counts(&pool).await;
    for name in ["missing", "off-model", "bob-model", ""] {
        let (status, reply) = keyed(&app, "alice", json!({"message": "hi", "model": name})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {reply}");
        assert_eq!(
            reply,
            json!({"error": format!("Model `{name}` is not available"), "code": "model_unavailable"})
        );
    }
    assert_eq!(counts(&pool).await, before);
    assert!(fake.calls().is_empty());

    // The refusals left the key free; a replay runs nothing, and the same key
    // for another model is another request.
    let asked = json!({"message": "hello there", "model": "second-model"});
    let first = keyed(&app, "alice", asked.clone()).await;
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    let ran = models_from(&fake, 0);
    assert!(
        !ran.is_empty() && ran.iter().all(|m| m == "Second-Model"),
        "{ran:?}"
    );
    assert_eq!(keyed(&app, "alice", asked).await, first);
    let other = keyed(
        &app,
        "alice",
        json!({"message": "hello there", "model": "first-model"}),
    )
    .await;
    assert_eq!(other.0, StatusCode::UNPROCESSABLE_ENTITY, "{other:?}");
    assert_eq!(fake.calls().len(), ran.len());

    // The next turn of that session is back on the configured model.
    let from = fake.calls().len();
    turn(
        &app,
        json!({"message": "and now", "sessionId": first.1["sessionId"]}),
    )
    .await;
    let ran = models_from(&fake, from);
    assert!(
        !ran.is_empty() && ran.iter().all(|m| m == "first-model"),
        "{ran:?}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `/model` switches the session's root model, a request's own `model` goes
/// before it, and `clear` (or losing the model) reverts to the configured one.
#[tokio::test]
async fn the_model_command_switches_the_turns_model_until_cleared() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    for (name, default) in [
        ("first-model", true),
        ("second-model", false),
        ("third-model", false),
    ] {
        model_row(&pool, &fake, name, "cloud", default).await;
    }
    let app = chat_app(&pool);
    let say = |message: &str| json!({"message": message, "sessionId": CHAT});
    let ran = async |body: Value| {
        let from = fake.calls().len();
        turn(&app, body).await;
        let mut models = models_from(&fake, from);
        models.dedup();
        models
    };

    let reply = turn(&app, say("/model second-model")).await;
    assert_eq!(
        reply["response"],
        "Root agent model switched to `second-model` for this session. Use `/model clear` to revert."
    );
    assert_eq!(ran(say("hello there")).await, ["second-model"]);
    let mut named = say("this one elsewhere");
    named["model"] = json!("third-model");
    assert_eq!(ran(named).await, ["third-model"]);
    assert_eq!(ran(say("and again")).await, ["second-model"]);
    // The override is this session's alone.
    assert_eq!(
        ran(json!({"message": "hello there"})).await,
        ["first-model"]
    );

    turn(&app, say("/model clear")).await;
    assert_eq!(ran(say("back to normal")).await, ["first-model"]);

    // The choice stays with the session, also once it was completed.
    turn(&app, say("/model second-model")).await;
    let (status, done) = send(
        &app,
        "POST",
        &format!("/api/sessions/{CHAT}/complete"),
        "alice",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(ran(say("starting over")).await, ["second-model"]);

    turn(&app, say("/model second-model")).await;
    sqlx::query("UPDATE model_config SET is_enabled = false WHERE name = 'second-model'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(ran(say("it is gone now")).await, ["first-model"]);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A protected session keeps a remote model out. The session's `/model`
/// choice moves to the local model as the configured one does; a model the
/// request names fails the turn instead of answering in another's name.
#[tokio::test]
async fn a_named_model_is_never_swapped_for_the_local_one() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    model_row(&pool, &fake, "local-model", "local", false).await;
    setting(&pool, "modules.enabled", r#"["protection"]"#, "json").await;
    sqlx::query("UPDATE sessions SET protection_level = 4 WHERE id = $1::uuid")
        .bind(CHAT)
        .execute(&pool)
        .await
        .unwrap();
    let app = chat_app(&pool);

    let reply = turn(
        &app,
        json!({"message": "hello there", "sessionId": CHAT, "model": "remote-model",
               "toolsUsed": true, "routedRoles": true, "usage": true}),
    )
    .await;
    assert!(fake.calls().is_empty(), "{reply}");
    assert!(
        reply["response"]
            .as_str()
            .unwrap()
            .contains("Model `remote-model` cannot run this conversation"),
        "{reply}"
    );
    // Nothing ran: no counts, rather than zeros.
    for field in ["toolsUsed", "routedRoles", "usage"] {
        assert!(reply.get(field).is_none(), "{reply}");
    }

    turn(
        &app,
        json!({"message": "/model remote-model", "sessionId": CHAT}),
    )
    .await;
    turn(&app, json!({"message": "hello there", "sessionId": CHAT})).await;
    let ran = models_from(&fake, 0);
    assert!(
        !ran.is_empty() && ran.iter().all(|m| m == "local-model"),
        "{ran:?}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A Companion supervisor session stays on its bound model: neither `/model`
/// nor the request's own `model` moves it, and the latter is refused.
#[tokio::test]
async fn a_supervisor_session_keeps_its_bound_model() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    for (name, default) in [
        ("first-model", true),
        ("bound-model", false),
        ("other-model", false),
    ] {
        model_row(&pool, &fake, name, "cloud", default).await;
    }
    sqlx::query("UPDATE sessions SET context = $2::jsonb WHERE id = $1::uuid")
        .bind(CHAT)
        .bind(json!({"companionSupervisor": {"modelName": "bound-model"}}).to_string())
        .execute(&pool)
        .await
        .unwrap();
    let app = chat_app(&pool);
    let say = |message: &str| json!({"message": message, "sessionId": CHAT});

    turn(&app, say("hello there")).await;
    turn(&app, say("/model other-model")).await;
    turn(&app, say("and again")).await;
    let ran = models_from(&fake, 0);
    assert!(
        ran.len() >= 2 && ran.iter().all(|m| m == "bound-model"),
        "{ran:?}"
    );

    let mut named = say("this one elsewhere");
    named["model"] = json!("other-model");
    let reply = turn(&app, named).await;
    assert_eq!(fake.calls().len(), ran.len(), "{reply}");
    assert!(
        reply["response"]
            .as_str()
            .unwrap()
            .contains("runs on its bound model"),
        "{reply}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A turn whose provider fails measured nothing: the diagnostics are left
/// out, not answered with zeros that read as a result.
#[tokio::test]
async fn a_failed_turn_reports_no_diagnostics() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "good-model", "cloud", true).await;
    model_row(&pool, &fake, "bad-model", "cloud", false).await;
    let refusing = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(|| async {
            (
                StatusCode::UNAUTHORIZED,
                r#"{"error":{"message":"bad key"}}"#,
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let v1 = format!("http://{}/v1", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move { axum::serve(listener, refusing).await });
    sqlx::query("UPDATE model_config SET endpoint = $1 WHERE name = 'bad-model'")
        .bind(v1)
        .execute(&pool)
        .await
        .unwrap();
    let app = chat_app(&pool);
    let ask = |model: &str| {
        json!({"message": "hello there", "model": model,
               "toolsUsed": true, "routedRoles": true, "usage": true})
    };

    let reply = turn(&app, ask("bad-model")).await;
    for field in ["toolsUsed", "routedRoles", "usage"] {
        assert!(reply.get(field).is_none(), "{reply}");
    }
    assert!(fake.calls().is_empty(), "{reply}");
    let reply = turn(&app, ask("good-model")).await;
    assert_eq!(reply["usage"]["modelCalls"], 1, "{reply}");
    provider.abort();
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// An embedding or media row would fail every turn of the session, so both
/// ways to choose a model refuse it; a chat model without tools is fine.
#[tokio::test]
async fn a_model_that_cannot_chat_is_refused() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "first-model", "cloud", true).await;
    for name in ["vectors", "nomic-embed-text", "plain-chat"] {
        model_row(&pool, &fake, name, "cloud", false).await;
    }
    exec(
        &pool,
        "UPDATE model_config SET topics = ARRAY['embedding'] WHERE name = 'vectors';
         UPDATE model_config SET supports_tools = false WHERE name = 'plain-chat';",
    )
    .await;
    let app = chat_app(&pool);
    for name in ["vectors", "VECTORS", "nomic-embed-text"] {
        let before = counts(&pool).await;
        let (status, reply) = send(
            &app,
            "POST",
            "/api/chat",
            "alice",
            json!({"message": "hi", "model": name}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {reply}");
        assert_eq!(reply["code"], "model_unavailable");
        let why = reply["error"].as_str().unwrap();
        assert!(why.contains("cannot run a chat"), "{why}");
        assert_eq!(counts(&pool).await, before);
        let said = turn(
            &app,
            json!({"message": format!("/model {name}"), "sessionId": CHAT}),
        )
        .await;
        assert_eq!(said["response"], why);
    }
    turn(&app, json!({"message": "hello there", "sessionId": CHAT})).await;
    turn(
        &app,
        json!({"message": "hello there", "model": "plain-chat"}),
    )
    .await;
    let mut ran = models_from(&fake, 0);
    ran.dedup();
    assert_eq!(ran, ["first-model", "plain-chat"]);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// An agent's offer (`propose_schedule`) ends when its owner switches it on,
/// through the card, Hooks & Tasks or a plain toggle.
#[tokio::test]
async fn switching_a_proposed_schedule_on_accepts_it() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["hooks".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    ));
    for (method, path, body) in [
        ("PATCH", "", json!({"isEnabled": true})),
        ("POST", "/toggle", json!({"enabled": true})),
        (
            "PATCH",
            "",
            json!({"isEnabled": true, "triggerConfig": {"cronExpression": "0 9 * * 1"}, "maxExecutions": null}),
        ),
    ] {
        let id: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled)
             VALUES ('{ALICE}', 'offer', 'schedule',
                '{{\"cronExpression\": \"0 9 * * 1\", \"proposal\": {{\"sessionId\": \"s\", \"reason\": \"r\"}}}}',
                'notify', '{{}}', false) RETURNING id::text"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        // A stranger can neither accept nor decline it.
        let url = format!("/api/hooks/{id}{path}");
        let (_, refused) = send(&app, method, &url, "bob", body.clone()).await;
        assert_eq!(refused, json!({"error": "Hook not found"}));
        let (status, answer) = send(&app, method, &url, "alice", body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let row: (bool, String) = sqlx::query_as(
            "SELECT is_enabled, trigger_config::text FROM hooks WHERE id = $1::uuid",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (true, r#"{"cronExpression": "0 9 * * 1"}"#.into()));
    }
}

/// The answer of a turn that did not succeed says so; a success is answered
/// as before.
#[tokio::test]
async fn a_chat_answer_says_when_its_turn_did_not_succeed() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "good-model", "cloud", true).await;
    setting(&pool, "agent.maxTokenBudget", "1000000", "number").await;
    let app = chat_app(&pool);
    let ask = || json!({"message": "hello there", "sessionId": CHAT});

    let reply = turn(&app, ask()).await;
    let keys: Vec<&String> = reply.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "response",
            "sessionId",
            "agentId",
            "messageId",
            "metadata",
            "classification"
        ],
        "{reply}"
    );

    exec(
        &pool,
        &format!("UPDATE sessions SET token_count = 1000000 WHERE id = '{CHAT}'"),
    )
    .await;
    let stored = counts(&pool).await;
    let refused = turn(&app, ask()).await;
    assert_eq!(refused["outcome"], "failed", "{refused}");
    assert!(
        refused["response"].as_str().unwrap().contains("budget"),
        "{refused}"
    );
    assert_eq!(counts(&pool).await, stored, "a refusal leaves no message");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A client that lost its connection asks again with the same key: the turn
/// it started goes on, runs once, and its answer is there.
#[tokio::test]
async fn a_lost_connection_neither_loses_the_answer_nor_repeats_the_turn() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (held, count) = (Arc::clone(&gate), Arc::clone(&asked));
    let slow = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            let (held, count) = (Arc::clone(&held), Arc::clone(&count));
            async move {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.acquire().await.unwrap().forget();
                axum::Json(json!({"id": "c", "object": "chat.completion", "created": 0, "model": "m",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "Done once."}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = FakeProvider {
        v1: format!("http://{}/v1", listener.local_addr().unwrap()),
        seen: Arc::default(),
        gate: Arc::new(tokio::sync::Semaphore::new(1)),
        stop: None,
    };
    let provider = tokio::spawn(async move { axum::serve(listener, slow).await });
    model_row(&pool, &fake, "slow-model", "cloud", true).await;
    let app = chat_app(&pool);
    let body = json!({"message": "hello there", "sessionId": CHAT});

    let calls = || asked.load(std::sync::atomic::Ordering::SeqCst);
    tokio::select! {
        r = keyed(&app, "alice", body.clone()) => panic!("answered early: {r:?}"),
        () = async {
            while calls() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        } => {}
    }
    // Simulate a phone reconnecting after three hours without a heartbeat.
    // The original turn may already have changed files. Never start it again.
    let aged = sqlx::query(
        "UPDATE kv_store SET expires_at = expires_at - interval '3 hours'
           WHERE key LIKE 'idempotency:chat:%' AND expires_at > now() + interval '23 hours'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(aged.rows_affected(), 1);
    let stale = keyed(&app, "alice", body.clone()).await;
    assert_eq!(stale.0, StatusCode::CONFLICT, "{stale:?}");
    assert_eq!(stale.1["code"], "idempotency_interrupted");
    assert_eq!(calls(), 1);
    // Restore the live heartbeat before testing a normal retry. Releasing
    // the provider alone does not mean the answer has reached the database.
    exec(
        &pool,
        "UPDATE kv_store SET expires_at = now() + interval '1 day'
         WHERE key LIKE 'idempotency:chat:%'",
    )
    .await;
    gate.add_permits(9);
    let (status, reply) = keyed(&app, "alice", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["response"], "Done once.", "{reply}");
    let said: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE content = 'hello there'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((calls(), said), (1, 1));
    provider.abort();
    pool.close().await;
    drop(pg);
}

/// A request that broke off with a server error leaves its key free.
#[tokio::test]
async fn a_server_error_frees_the_retry_key() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let body = json!({"message": "/unknown", "sessionId": CHAT});
    exec(&pool, "ALTER TABLE sessions RENAME TO sessions_away").await;
    let broken = keyed(&app, "alice", body.clone()).await;
    assert!(broken.0.is_server_error(), "{broken:?}");
    exec(&pool, "ALTER TABLE sessions_away RENAME TO sessions").await;
    let (status, reply) = keyed(&app, "alice", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    pool.close().await;
    drop(pg);
}

type Told = Arc<std::sync::Mutex<Vec<Value>>>;

/// `chat_app`, and what its gateway tells of turns that ended, in order.
fn told_app(pool: &PgPool) -> (Router, Told) {
    let (_, app, told) = told_state(pool);
    (app, told)
}

fn told_state(pool: &PgPool) -> (Arc<AppState>, Router, Told) {
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(
                ["gateway", "agents", "chat", "sessions"]
                    .map(str::to_owned)
                    .to_vec(),
            )
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    let app = router(Arc::clone(&state));
    let told = Told::default();
    for kind in ["chat.response", "chat.error", "session.stats"] {
        let log = Arc::clone(&told);
        state.gateway().unwrap().hub().bus().subscribe(
            kind,
            Arc::new(move |e| {
                log.lock().unwrap().push(json!({
                    "type": e.event.kind, "source": e.event.source, "user": e.event.user_id,
                    "session": e.event.session_id, "payload": e.event.payload,
                }));
            }),
        );
    }
    (state, app, told)
}

fn take(told: &Told) -> Vec<Value> {
    std::mem::take(&mut *told.lock().unwrap())
}

/// What a turn sent over REST is told as: the events of a `chat.send` turn.
fn assert_told(events: &[Value], reply: &Value, turn: Option<&str>) {
    let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["chat.response", "session.stats"], "{events:?}");
    for e in events {
        assert_eq!(
            (&e["source"], &e["user"], &e["session"]),
            (&json!("rootAgent"), &json!(ALICE), &reply["sessionId"])
        );
    }
    let payload = &events[0]["payload"];
    assert_eq!(payload.get("turnId").and_then(Value::as_str), turn);
    assert_eq!(payload["response"]["response"], reply["response"]);
    assert_eq!(payload["response"]["sessionId"], reply["sessionId"]);
}

/// The client of a REST turn with an id learns, once, which stored row its
/// message became, before the turn ends. Without an id, for a command and for
/// a refused turn there is nothing to tell.
#[tokio::test]
async fn a_rest_message_is_told_by_its_stored_row() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "first-model", "cloud", true).await;
    let (state, app, told) = told_state(&pool);
    let log = Arc::clone(&told);
    state.gateway().unwrap().hub().bus().subscribe(
        "chat.sent",
        Arc::new(move |e| {
            log.lock().unwrap().push(json!({
                "type": e.event.kind, "user": e.event.user_id,
                "session": e.event.session_id, "payload": e.event.payload,
            }));
        }),
    );

    let asked = json!({"message": "hello there", "sessionId": CHAT, "turnId": "turn-1"});
    let first = keyed(&app, "alice", asked.clone()).await;
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    let row: String = sqlx::query_scalar(
        "SELECT id::text FROM messages WHERE role = 'user' AND content = 'hello there'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let events = take(&told);
    let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["chat.sent", "chat.response", "session.stats"]);
    assert_eq!(
        events[0],
        json!({"type": "chat.sent", "user": ALICE, "session": CHAT,
               "payload": {"messageId": row, "turnId": "turn-1"}})
    );
    assert_eq!(keyed(&app, "alice", asked).await, first);
    assert_eq!(take(&told), Vec::<Value>::new());

    for body in [
        json!({"message": "and now", "sessionId": CHAT}),
        json!({"message": "/help", "sessionId": CHAT, "turnId": "turn-2"}),
    ] {
        turn(&app, body.clone()).await;
        let events = take(&told);
        assert!(
            !events.is_empty() && events.iter().all(|e| e["type"] != "chat.sent"),
            "{body}: {events:?}"
        );
    }
    // An admin finds the chat; the turn is refused and nobody is told.
    let body = json!({"message": "mine now", "sessionId": CHAT, "turnId": "turn-3"});
    send(&app, "POST", "/api/chat", "admin", body).await;
    assert_eq!(take(&told), Vec::<Value>::new());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A tab open on the conversation learns the end of a turn sent over REST;
/// a replay of its key tells nothing again.
#[tokio::test]
async fn a_rest_turn_is_told_on_the_gateway_once() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "first-model", "cloud", true).await;
    let (app, told) = told_app(&pool);

    let asked = json!({"message": "hello there", "sessionId": CHAT, "turnId": "turn-1"});
    let first = keyed(&app, "alice", asked.clone()).await;
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    // The answer over REST is what it was: no marker, no id.
    for key in ["turnId", "outcome", "spoken"] {
        assert!(first.1.get(key).is_none(), "{first:?}");
    }
    let events = take(&told);
    assert_told(&events, &first.1, Some("turn-1"));
    assert_eq!(events[0]["payload"]["response"]["outcome"], "success");
    assert_eq!(keyed(&app, "alice", asked).await, first);
    assert_eq!(take(&told), Vec::<Value>::new());

    // Without an id, spoken, a command, and a one-shot session's own chat.
    for (body, spoken) in [
        (json!({"message": "and now", "sessionId": CHAT}), false),
        (
            json!({"message": "say it", "sessionId": CHAT, "spoken": true}),
            true,
        ),
        (json!({"message": "/help", "sessionId": CHAT}), false),
        (json!({"message": "once", "oneShot": true}), false),
    ] {
        let reply = turn(&app, body.clone()).await;
        assert!(reply.get("spoken").is_none(), "{reply}");
        let events = take(&told);
        assert_told(&events, &reply, None);
        assert_eq!(
            events[0]["payload"]["response"]["spoken"] == true,
            spoken,
            "{body}"
        );
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A client that lost the connection sends the message again while its turn
/// runs, under the same key and with a new turn id: it is the same request,
/// answered with the same reply, and the end is told once.
#[tokio::test]
async fn a_retry_while_the_turn_runs_is_told_once() {
    use sqlx::Connection as _;
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "first-model", "cloud", true).await;
    let (app, told) = told_app(&pool);
    let held = fake.hold().await;
    let send = |id: &'static str| {
        let app = app.clone();
        tokio::spawn(async move {
            let body = json!({"message": "hello there", "sessionId": CHAT, "turnId": id});
            keyed(&app, "alice", body).await
        })
    };
    let first = send("turn-1");
    fake.asked(1).await;
    // The retry has arrived once it waits for the key's row.
    let mut row = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM kv_store WHERE key LIKE 'idempotency:%' FOR UPDATE")
        .fetch_one(&mut *row)
        .await
        .unwrap();
    let retry = send("turn-2");
    let mut own = sqlx::PgConnection::connect_with(&pool.connect_options())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT count(*) > 0 FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'
                AND query LIKE 'INSERT INTO kv_store%'",
        )
        .fetch_one(&mut own)
        .await
        .unwrap()
        {}
    })
    .await
    .expect("the retry did not arrive");
    row.commit().await.unwrap();
    drop(held);
    let first = first.await.unwrap();
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    assert_eq!(retry.await.unwrap(), first);
    // And after it, with one more id.
    assert_eq!(send("turn-3").await.unwrap(), first);
    let events = take(&told);
    assert_told(&events, &first.1, Some("turn-1"));
    assert_eq!(fake.calls().len(), 1);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `/status` while a turn runs: answered at once and marked as a command's
/// answer, so that no client takes it for the end of the turn. Every answer
/// names its stored row, and a program's turn says that it is one.
#[tokio::test]
async fn a_command_during_a_turn_is_told_as_a_command() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "first-model", "cloud", true).await;
    let (app, told) = told_app(&pool);
    let held = fake.hold().await;
    let running = {
        let app = app.clone();
        tokio::spawn(async move {
            turn(
                &app,
                json!({"message": "hello there", "sessionId": CHAT, "turnId": "running"}),
            )
            .await
        })
    };
    fake.asked(1).await;
    for (command, id) in [("/status", "c1"), ("/help", "c2")] {
        let reply = turn(
            &app,
            json!({"message": command, "sessionId": CHAT, "turnId": id}),
        )
        .await;
        assert_eq!(reply["control"], true, "{reply}");
        let events = take(&told);
        assert_told(&events, &reply, Some(id));
        assert_eq!(events[0]["payload"]["control"], true, "{events:?}");
    }
    drop(held);
    let reply = running.await.unwrap();
    assert!(reply.get("control").is_none(), "{reply}");
    let events = take(&told);
    assert_told(&events, &reply, Some("running"));
    for mark in ["control", "oneShot"] {
        assert!(events[0]["payload"].get(mark).is_none(), "{events:?}");
    }
    let row: String = sqlx::query_scalar(
        "SELECT id::text FROM messages WHERE session_id = $1::uuid AND role = 'assistant' AND content = $2",
    )
    .bind(CHAT)
    .bind(reply["response"].as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reply["messageId"], row, "{reply}");
    assert_eq!(events[0]["payload"]["response"]["messageId"], row);

    for program in [
        json!({"message": "once", "oneShot": true}),
        json!({"message": "from a client", "sessionId": CHAT, "channel": "mcp"}),
    ] {
        turn(&app, program).await;
        assert_eq!(take(&told)[0]["payload"]["oneShot"], true);
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `/stop` reaches the running turn also while the questions of `/intake`
/// are open: it does not wait for the turn it stops.
#[tokio::test]
async fn a_stop_during_an_active_intake_stops_the_turn() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "first-model", "cloud", true).await;
    let (app, told) = told_app(&pool);
    turn(&app, json!({"message": "/intake", "sessionId": CHAT})).await;
    let context = async |change: &'static str| {
        sqlx::query(change).bind(CHAT).execute(&pool).await.unwrap();
    };
    // A turn that began before the intake did.
    context("UPDATE sessions SET context = context - 'activeCommand' WHERE id = $1::uuid").await;
    let _held = fake.hold().await;
    let running = {
        let app = app.clone();
        tokio::spawn(async move {
            turn(
                &app,
                json!({"message": "hello there", "sessionId": CHAT, "turnId": "running"}),
            )
            .await
        })
    };
    fake.asked(1).await;
    context("UPDATE sessions SET context = context || '{\"activeCommand\": \"intake\"}' WHERE id = $1::uuid").await;
    take(&told);
    let stop = tokio::time::timeout(
        std::time::Duration::from_mins(1),
        turn(
            &app,
            json!({"message": "/stop", "sessionId": CHAT, "turnId": "stop"}),
        ),
    )
    .await
    .expect("/stop waits for the turn it stops");
    assert_eq!(stop["control"], true, "{stop}");
    let stopped = tokio::time::timeout(std::time::Duration::from_mins(1), running)
        .await
        .expect("not stopped")
        .unwrap();
    assert_eq!(stopped["outcome"], "cancelled", "{stopped}");
    let ends: Vec<_> = take(&told)
        .into_iter()
        .filter(|e| e["type"] == "chat.response")
        .map(|e| {
            (
                e["payload"]["turnId"].clone(),
                e["payload"]["control"] == true,
            )
        })
        .collect();
    assert_eq!(ends.len(), 2, "{ends:?}");
    assert!(ends.contains(&(json!("running"), false)), "{ends:?}");
    assert!(ends.contains(&(json!("stop"), true)), "{ends:?}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Delegated Companion work that waits behind a turn and is dropped by
/// `/stop` never ran: it is cancelled, and holds back no later work of that
/// session as an unknown outcome would.
#[tokio::test]
async fn delegated_work_dropped_by_a_stop_is_cancelled() {
    const GOAL: &str = "77777777-7777-4777-8777-777777777777";
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision, options)
               VALUES ('{ALICE}', '{WS_A}', true, 'coordinate', 1, '{{\"maxConcurrent\": 10}}');
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state) VALUES ('{GOAL}', '{ALICE}', '{WS_A}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active');
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership)
               VALUES ('{GOAL}', '{CHAT}', 'work', 'owner');
             INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message)
               VALUES ('{GOAL}', gen_random_uuid(), '{CHAT}', 'message_session', 'run the work');"
        ),
    )
    .await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "first-model", "cloud", true).await;
    let (state, app, _told) = told_state(&pool);
    let action = async |done: fn(&str) -> bool| {
        tokio::time::timeout(std::time::Duration::from_mins(1), async {
            loop {
                let (status, why): (String, Option<String>) = sqlx::query_as(
                    "SELECT status, result FROM companion_actions ORDER BY created_at DESC LIMIT 1",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                if done(&status) {
                    return (status, why);
                }
            }
        })
        .await
        .expect("the action did not end")
    };
    let held = fake.hold().await;
    let running = {
        let app = app.clone();
        tokio::spawn(async move {
            turn(&app, json!({"message": "hello there", "sessionId": CHAT})).await
        })
    };
    fake.asked(1).await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        loop {
            let (_, desk) = call(&app, "GET", "/api/sessions/desk?view=live", Some("alice")).await;
            if desk["sessions"][0]["queued"] == 1 {
                break;
            }
        }
    })
    .await
    .expect("the action does not wait behind the turn");
    turn(&app, json!({"message": "/stop", "sessionId": CHAT})).await;
    let (status, why) = action(|s| s != "queued" && s != "running").await;
    assert_eq!(status, "cancelled", "{why:?}");
    running.await.unwrap();
    drop(held);
    assert_eq!(fake.calls().len(), 1, "the dropped work ran");

    // The next work of the session starts.
    exec(
        &pool,
        &format!(
            "INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message)
               VALUES ('{GOAL}', gen_random_uuid(), '{CHAT}', 'message_session', 'once more')"
        ),
    )
    .await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    let (status, why) = action(|s| s != "queued" && s != "running").await;
    assert_eq!(status, "completed", "{why:?}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// No model: the turn fails, and both answers say so.
#[tokio::test]
async fn a_failed_rest_turn_is_told_with_its_outcome() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let (app, told) = told_app(&pool);
    let reply = turn(
        &app,
        json!({"message": "hello there", "sessionId": CHAT, "turnId": "t"}),
    )
    .await;
    assert_eq!(reply["outcome"], "failed", "{reply}");
    let events = take(&told);
    assert_eq!(events[0]["type"], "chat.response", "{events:?}");
    assert_eq!(events[0]["session"], CHAT);
    assert_eq!(events[0]["payload"]["turnId"], "t");
    assert_eq!(events[0]["payload"]["response"]["outcome"], "failed");
    assert_eq!(
        events[0]["payload"]["response"]["response"],
        reply["response"]
    );
    pool.close().await;
    drop(pg);
}

/// A room, a chat of a space and another user's chat take no REST turn;
/// nobody is told of the refusal. An admin finds the other user's chat by id.
#[tokio::test]
async fn a_refused_rest_turn_is_told_to_nobody() {
    const ROOM: &str = "cccccccc-0000-4000-8000-0000000000aa";
    const LOOSE: &str = "cccccccc-0000-4000-8000-0000000000ab";
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, room_visibility)
             VALUES ('{ROOM}', '{ALICE}', '{SPACE}', 'webchat', 'r1', 'room', 'space'),
                    ('{LOOSE}', '{BOB}', NULL, 'webchat', 'r2', 'chat', NULL)"
        ),
    )
    .await;
    let (app, told) = told_app(&pool);
    for (token, session, expected) in [
        ("alice", ROOM, StatusCode::NOT_FOUND),
        ("alice", SPACE_CHAT, StatusCode::NOT_FOUND),
        ("bob", CHAT, StatusCode::NOT_FOUND),
        ("admin", ROOM, StatusCode::NOT_FOUND),
        ("alice", LOOSE, StatusCode::NOT_FOUND),
        ("admin", LOOSE, StatusCode::OK),
    ] {
        let body = json!({"message": "hello there", "sessionId": session, "turnId": "t"});
        let (status, reply) = send(&app, "POST", "/api/chat", token, body).await;
        assert_eq!(status, expected, "{token} {session}: {reply}");
        assert_eq!(take(&told), Vec::<Value>::new(), "{token} {session}");
    }
    for bad in [json!(""), json!("x".repeat(65)), json!(1), Value::Null] {
        let body = json!({"message": "/help", "sessionId": CHAT, "turnId": bad});
        let (status, _) = send(&app, "POST", "/api/chat", "alice", body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(take(&told), Vec::<Value>::new());
    }
    pool.close().await;
    drop(pg);
}

/// `/stop` while one turn runs and one waits does not wait for the turn it
/// stops: the first is told as cancelled, the second as dropped before it ran.
#[tokio::test]
async fn stopped_and_dropped_rest_turns_are_told() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let mut fake = FakeProvider::start().await;
    // A provider that takes the request and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    fake.v1 = format!("http://{}/v1", silent.local_addr().unwrap());
    model_row(&pool, &fake, "silent-model", "cloud", true).await;
    let (app, told) = told_app(&pool);
    let say = |message: &'static str, id: &'static str| {
        let app = app.clone();
        tokio::spawn(async move {
            let body = json!({"message": message, "sessionId": CHAT, "turnId": id});
            send(&app, "POST", "/api/chat", "alice", body).await
        })
    };
    let running = say("hello there", "running");
    let held = tokio::time::timeout(std::time::Duration::from_mins(1), silent.accept())
        .await
        .unwrap()
        .unwrap();
    let waiting = say("and then", "waiting");
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        loop {
            let (_, desk) = call(&app, "GET", "/api/sessions/desk?view=live", Some("alice")).await;
            if desk["sessions"][0]["queued"] == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let (status, stop) =
        tokio::time::timeout(std::time::Duration::from_mins(1), say("/stop", "stop"))
            .await
            .expect("/stop waits for the turn it stops")
            .unwrap();
    assert_eq!(status, StatusCode::OK, "{stop}");
    let (_, stopped) = tokio::time::timeout(std::time::Duration::from_mins(1), running)
        .await
        .unwrap_or_else(|_| panic!("not stopped: {stop}"))
        .unwrap();
    assert_eq!(stopped["outcome"], "cancelled", "{stopped}");
    let (status, dropped) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{dropped}");
    let events = take(&told);
    let of = |id: &str| {
        let mut found = events.iter().filter(|e| e["payload"]["turnId"] == id);
        let first = found.next().unwrap_or_else(|| panic!("{id}: {events:?}"));
        assert!(found.next().is_none(), "{id}: {events:?}");
        first
    };
    assert_eq!(of("running")["payload"]["response"]["outcome"], "cancelled");
    assert_eq!(of("waiting")["type"], "chat.error");
    assert_eq!(
        of("waiting")["payload"],
        json!({"error": dropped["error"], "cancelled": true, "turnId": "waiting"})
    );
    assert_eq!(of("stop")["type"], "chat.response");
    drop(held);
    drop(fake);
    pool.close().await;
    drop(pg);
}
