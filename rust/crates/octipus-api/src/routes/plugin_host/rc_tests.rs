#![allow(clippy::unwrap_used, clippy::expect_used)] // tests: a panic fails the test

//! Web read, connections and the model budget against Postgres: the
//! refusals Node answers, a masked connection read through an operator
//! profile, the data approval's trusted connections above level 1, the spend
//! budget's pause, and the local-only refusal of a protected call.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use octipus_core::config::Env;
use octipus_security::vault::VaultKeyRow;
use octipus_tools::egress_proxy::{EgressKey, HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::tests::{USER, WS, grant, seed, send, start_pg_as};
use super::{approval_stamp, mint_host_token, now_ms, record_read_level};
use crate::AppState;
use crate::pipeline::Native;

pub(super) const MASTER: &str = "test-only-master-key-0123456789abcdef";
const SECRET: &str = "s3cret-token-value";
const HASH: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

pub(super) fn app(pool: PgPool, env: Env) -> Router {
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool, env));
    super::mount()
        .into_iter()
        .filter(|(r, _)| !r.path.ends_with("{*}"))
        .fold(Router::new(), |r, (route, h)| r.route(route.path, h))
        .with_state(Arc::new(state))
}

/// A server that answers `/api/echo` with the Authorization it received.
/// An OpenAI-compatible chat endpoint that records each request's
/// messages and answers in the placeholders it was sent.
async fn chat_server(seen: Arc<Mutex<Vec<String>>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().unwrap().push(body["messages"].to_string());
                let content = "Reply to [PERSON_1] at [EMAIL_1]";
                let usage = json!({"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8});
                if body["stream"] == json!(true) {
                    let chunk = json!({"id": "c1", "object": "chat.completion.chunk", "created": 0, "model": body["model"],
                        "choices": [{"index": 0, "delta": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
                        "usage": usage});
                    let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                    axum::response::IntoResponse::into_response(([("content-type", "text/event-stream")], sse))
                } else {
                    axum::response::IntoResponse::into_response(axum::Json(json!({"id": "c1", "object": "chat.completion", "created": 0, "model": body["model"],
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
                        "usage": usage})))
                }
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await });
    origin
}

async fn echo_server(seen: Arc<Mutex<Vec<String>>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/api/echo",
        axum::routing::get(move |h: HeaderMap| {
            let seen = Arc::clone(&seen);
            async move {
                let auth = h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
                seen.lock().unwrap().push(auth.clone());
                axum::Json(json!({ "auth": auth, "echo": SECRET, "tenant": h.get("x-tenant").and_then(|v| v.to_str().ok()) }))
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await });
    origin
}

fn headers(key: &str, scopes: &[&str], approval: Option<&Value>) -> Vec<(&'static str, String)> {
    let mut g = grant("host-demo", USER, scopes);
    g.workspace_id = Some(WS.into());
    g.max_protection = 4;
    g.data_approval = approval_stamp(approval);
    let (token, _) = mint_host_token(g, 30_000, now_ms()).unwrap();
    vec![
        (HOST_API_EGRESS_HEADER, "host-demo".into()),
        (HOST_API_EGRESS_KEY_HEADER, key.into()),
        ("authorization", format!("Bearer {token}")),
    ]
}

async fn call(
    app: &Router,
    h: &[(&'static str, String)],
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (s, b, _) = send(app, method, path, body.as_ref(), &h, "10.9.5.1").await;
    (s, b)
}

pub(super) async fn vault_row(pool: &PgPool, name: &str, plain: &str, metadata: &Value) {
    let keys = octipus_security::vault::VaultKeys::new(MASTER).unwrap();
    let row = VaultKeyRow {
        scope: "user",
        user_id: USER,
        workspace_id: None,
    };
    let ct = crate::routes::vault::sealed(&keys, row, plain, false).unwrap();
    sqlx::query(
        "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv,
           encryption_auth_tag, key_version, metadata)
         VALUES ($1, 'user', $2, 'api_key', $3, $4, $5, $6, $7::jsonb)",
    )
    .bind(USER)
    .bind(name)
    .bind(ct.encrypted_value)
    .bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag)
    .bind(ct.key_version)
    .bind(metadata.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn audit_of(pool: &PgPool, op: &str) -> Value {
    let raw: String = sqlx::query_scalar(
        "SELECT details::text FROM audit_log WHERE resource_type = 'plugin_host' AND details->>'op' = $1
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(op)
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[tokio::test]
async fn install_image_host_admits_unspent_budgets_and_pauses_exhausted_ones() {
    use octipus_models::image_lane::{LaneContext, LaneError, LaneHost};

    let (pg, pool) = start_pg_as("install-image-budget").await;
    seed(&pool).await;
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::new()));
    let host = crate::install_host::InstallHost::load(&state)
        .await
        .unwrap();
    let ctx = LaneContext {
        user_id: Some(USER.into()),
        workspace_id: Some(WS.into()),
        funding: Some("own".into()),
        ..LaneContext::default()
    };
    sqlx::query(
        "INSERT INTO spend_budgets (user_id, scope_kind, period, limit_usd)
                 VALUES ($1::uuid, 'user', 'day', 1)",
    )
    .bind(USER)
    .execute(&pool)
    .await
    .unwrap();
    host.check_spend(&ctx).await.unwrap();

    sqlx::query("INSERT INTO cost_log (user_id, model_name, input_tokens, output_tokens, total_cost, request_type, funding)
                 VALUES ($1::uuid, 'image', 0, 0, 1.25, 'image_generation', 'own')")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    let error = host.check_spend(&ctx).await.unwrap_err();
    assert!(matches!(error, LaneError::SpendExceeded(message)
        if message.starts_with("Spend budget exceeded for user (per day): $1.25/$1.00")));
    let paused: bool = sqlx::query_scalar("SELECT paused_at IS NOT NULL FROM spend_budgets")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(paused);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, three families
async fn web_connections_and_model_budget_against_postgres() {
    let (_pg, pool) = start_pg_as("plugin-host-rc").await;
    seed(&pool).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = echo_server(Arc::clone(&seen)).await;
    let dir = std::env::temp_dir().join(format!("octipus-host-rc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("credential-connections.json");
    let profiles = json!([
        {"id": "local", "userId": USER, "workspaceId": null, "credential": "svc-token",
         "http": {"origin": origin, "auth": {"type": "bearer"}, "allowInsecureHttp": true,
                  "pathPrefix": "/api", "methods": ["GET"], "headers": {"X-Tenant": "acme"}}},
        {"id": "dead", "userId": USER, "workspaceId": null, "credential": "svc-token",
         "http": {"origin": "http://127.0.0.1:1", "auth": {"type": "bearer"}, "allowInsecureHttp": true,
                  "methods": ["GET"]}},
        {"id": "someone-else", "userId": "7a000000-0000-4000-8000-0000000000ff", "workspaceId": null,
         "credential": "x", "http": {"origin": "https://x.example", "auth": {"type": "bearer"}, "methods": ["GET"]}}
    ]);
    std::fs::write(&file, profiles.to_string()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    vault_row(&pool, "svc-token", SECRET, &json!({})).await;
    vault_row(
        &pool,
        "vault-api",
        "other-secret",
        &json!({"apiConnection": {"id": "vaultconn", "origin": "https://vault.example", "pathPrefix": "/v",
                                  "auth": {"type": "bearer"}, "methods": ["GET"]}}),
    )
    .await;
    let grants =
        json!({"local": ["/api/echo", "/api/other"], "dead": ["/x"], "vaultconn": ["/v/x"]})
            .to_string();
    sqlx::query("UPDATE plugin_packages SET settings = jsonb_build_object('connection_grants', $1::text), content_hash = $2 WHERE name = 'host-demo'")
        .bind(&grants)
        .bind(HASH)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO settings (key, value, value_type, category) VALUES
           ('security.egressPolicy', '{\"default\":\"deny\"}', 'json', 'security'),
           ('modules.enabled', '[\"protection\"]', 'json', 'modules');",
    )
    .execute(&pool)
    .await
    .unwrap();
    // KI #67 CLI lane: a fake `claude`: records its argv, cwd and stdin, answers in placeholders.
    let fake = dir.join("fake-claude");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{d}/args'\npwd > '{d}/cwd'\ncat > '{d}/stdin'\nprintf '%s' '{{\"result\":\" Reply to [PERSON_1] \",\"usage\":{{\"input_tokens\":4,\"output_tokens\":2}}}}'\n",
            d = dir.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('cliModels.claudeCode.binaryPath', $1, 'string', 'cliModels')",
    )
    .bind(fake.to_string_lossy().as_ref())
    .execute(&pool)
    .await
    .unwrap();
    let mut env = Env::new();
    env.insert("MASTER_KEY".into(), MASTER.into());
    env.insert(
        "OCTIPUS_CONNECTIONS_FILE".into(),
        file.to_str().unwrap().into(),
    );
    let app = app(pool.clone(), env);
    let key = EgressKey::register("host-demo");
    let scopes = ["web:read", "connections:read", "model:complete"];
    let h = headers(key.key(), &scopes, None);

    // ── web read: the SSRF guard and the egress policy refuse; the audit keeps host + hash ──
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/web/read",
        Some(json!({"url": "http://127.0.0.1:9/secret?q=1"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "This address may not be fetched", "code": "blocked"})
        )
    );
    let a = audit_of(&pool, "web.read").await;
    assert_eq!(a["host"], "127.0.0.1:9");
    assert_eq!(
        a["urlSha256"],
        super::sha256_hex("http://127.0.0.1:9/secret?q=1")
    );
    assert_eq!(
        (&a["code"], &a["scope"]),
        (&json!("blocked"), &json!("web:read"))
    );
    assert!(!a.to_string().contains("secret"), "{a}");
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/web/read",
        Some(json!({"url": "https://example.com/"})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("blocked")),
        "{b}"
    );
    let (s, _) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/web/read",
        Some(json!({"url": "ftp://x"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // ── connections at level 1: the caller's granted profiles, file first ──
    let (s, b) = call(&app, &h, "GET", "/api/plugin-host/connections", None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b,
        json!({"connections": [
            {"id": "local", "origin": origin, "pathPrefix": "/api", "paths": ["/api/echo", "/api/other"]},
            {"id": "dead", "origin": "http://127.0.0.1:1", "pathPrefix": "/", "paths": ["/x"]},
            {"id": "vaultconn", "origin": "https://vault.example", "pathPrefix": "/v", "paths": ["/v/x"]}
        ]})
    );
    let get = |connection: &str, path: &str, extra: Option<(&str, &str)>| {
        let mut body = json!({"connection": connection, "path": path});
        if let Some((k, v)) = extra {
            body[k] = json!(v);
        }
        body
    };
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/connections/get",
        Some(get("local", "/api/echo", None)),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({"status": 200, "ok": true, "body": {"auth": "[REDACTED_CREDENTIAL]", "echo": "[REDACTED_CREDENTIAL]", "tenant": "acme"}})
        )
    );
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [format!("Bearer {SECRET}")]
    );
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/connections/get",
        Some(get(
            "local",
            "/api/echo",
            Some(("expectedOrigin", "https://evil.example")),
        )),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::FORBIDDEN,
            json!({"error": "Saved engine URL does not match the approved connection origin", "code": "connection_origin_mismatch", "status": 403})
        )
    );
    let failed = json!({"error": "Approved connection request failed; check connection access, TLS and service availability", "code": "connection_failed", "status": 502});
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/connections/get",
        Some(get("dead", "/x", None)),
    )
    .await;
    assert_eq!((s, b), (StatusCode::BAD_GATEWAY, failed.clone()));
    // Granted to the plugin, but configured for no one here.
    sqlx::query("UPDATE plugin_packages SET settings = jsonb_build_object('connection_grants', $1::text) WHERE name = 'host-demo'")
        .bind(json!({"local": ["/api/echo", "/api/other"], "someone-else": ["/x"]}).to_string())
        .execute(&pool)
        .await
        .unwrap();
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/connections/get",
        Some(get("someone-else", "/x", None)),
    )
    .await;
    assert_eq!((s, b), (StatusCode::BAD_GATEWAY, failed));
    assert_eq!(
        audit_of(&pool, "connections.get").await["code"],
        "connection_failed"
    );

    // ── connections above level 1: only what the data approval trusts ──
    record_read_level(&pool, "host-demo", USER, 2)
        .await
        .unwrap();
    let (s, b) = call(&app, &h, "GET", "/api/plugin-host/connections", None).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::FORBIDDEN,
            json!({"error": "Review plugin Data access for this classification.", "code": "connection_context"})
        )
    );
    let approval = json!({"contentHash": HASH, "level": 2, "connections": [{"id": "local", "origin": origin, "pathPrefix": "/api"}],
                          "approvedBy": "admin", "approvedAt": "2026-12-16T00:00:00.000Z"});
    sqlx::query("INSERT INTO kv_store (key, value) VALUES ('plugin-protection:host-demo', $1)")
        .bind(approval.to_string())
        .execute(&pool)
        .await
        .unwrap();
    let h2 = headers(key.key(), &scopes, Some(&approval));
    let (s, b) = call(&app, &h2, "GET", "/api/plugin-host/connections", None).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({"connections": [{"id": "local", "origin": origin, "pathPrefix": "/api", "paths": ["/api/echo", "/api/other"]}]})
        )
    );
    let (s, b) = call(
        &app,
        &h2,
        "POST",
        "/api/plugin-host/connections/get",
        Some(get("local", "/api/echo", None)),
    )
    .await;
    assert_eq!(
        (s, b["status"].clone()),
        (StatusCode::OK, json!(200)),
        "{b}"
    );
    let (s, b) = call(
        &app,
        &h2,
        "POST",
        "/api/plugin-host/connections/get",
        Some(get("local", "/elsewhere", None)),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::FORBIDDEN,
            json!({"error": "This connection is not approved for Internal data. Review plugin Data access.", "code": "connection_trust"})
        )
    );

    // ── model: the spend budget pauses once and refuses ──
    sqlx::query("DELETE FROM kv_store WHERE key = 'plugin-protection:host-demo'")
        .execute(&pool)
        .await
        .unwrap();
    let h3 = headers(key.key(), &scopes, None);
    sqlx::query("INSERT INTO spend_budgets (user_id, scope_kind, period, limit_usd) VALUES ($1::uuid, 'user', 'day', 1)")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO cost_log (user_id, model_name, input_tokens, output_tokens, total_cost, request_type, funding)
         VALUES ($1::uuid, 'm', 1, 1, 2.5, 'chat', 'own')",
    )
    .bind(USER)
    .execute(&pool)
    .await
    .unwrap();
    let (s, b) = call(
        &app,
        &h3,
        "POST",
        "/api/plugin-host/model/complete",
        Some(json!({"prompt": "hi"})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("spend_budget")),
        "{b}"
    );
    let msg = b["error"].as_str().unwrap();
    assert!(msg.starts_with("Spend budget exceeded for user (per day): $2.50/$1.00. Agents are paused until the period rolls over ("), "{msg}");
    let (paused, notices): (bool, i64) = sqlx::query_as(
        "SELECT (SELECT paused_at IS NOT NULL FROM spend_budgets), (SELECT count(*) FROM notifications WHERE type = 'spend_budget_paused')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((paused, notices), (true, 1));
    let (s, _) = call(
        &app,
        &h3,
        "POST",
        "/api/plugin-host/model/complete",
        Some(json!({"prompt": "hi"})),
    )
    .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    let notices: i64 =
        sqlx::query_scalar("SELECT count(*) FROM notifications WHERE type = 'spend_budget_paused'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(notices, 1, "the pause notifies once per period");

    // ── model: level 3 content stays off a remote lane ──
    sqlx::query("DELETE FROM spend_budgets")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, metadata, is_enabled, topics, topic_roles)
         VALUES ('remote', 'openai', 'gpt-remote', '{\"dataPolicy\":{\"hosting\":\"cloud\"}}'::jsonb, true,
                 ARRAY['everyday'], '{\"everyday\": \"primary\"}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    record_read_level(&pool, "host-demo", USER, 3)
        .await
        .unwrap();
    let (s, b) = call(
        &app,
        &h3,
        "POST",
        "/api/plugin-host/model/complete",
        Some(json!({"prompt": "hi"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::CONFLICT,
            json!({"error": "This conversation holds confidential content (protection level 3), which stays on local models, and gpt-remote is not a local model. Bind a local model (Models page) or start a new conversation for other work.", "code": "protection_level"})
        )
    );
    let a = audit_of(&pool, "model.complete").await;
    assert_eq!(
        (&a["model"], &a["code"]),
        (&json!("remote"), &json!("protection_level"))
    );

    // ── KI #67: level 2 on a remote lane leaves pseudonymized ──
    // Node pseudonymizes it (C6c): the provider sees placeholders only, and
    // the answer's placeholders are translated back.
    sqlx::query("DELETE FROM kv_store WHERE key = $1")
        .bind(format!("{}host-demo:{USER}", super::READ_LEVEL_PREFIX))
        .execute(&pool)
        .await
        .unwrap();
    record_read_level(&pool, "host-demo", USER, 2)
        .await
        .unwrap();
    let reached = Arc::new(Mutex::new(Vec::new()));
    sqlx::query(
        "UPDATE model_config SET provider = 'custom-openai', endpoint = $1, metadata = $2::jsonb WHERE name = 'remote'",
    )
    .bind(format!("{}/v1", chat_server(Arc::clone(&reached)).await))
    .bind(
        json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
               "dataPolicy": {"hosting": "cloud"}})
        .to_string(),
    )
    .execute(&pool)
    .await
    .unwrap();
    // A fresh token: the earlier one carries the level 3 it read.
    let h4 = headers(key.key(), &scopes, None);
    let (s, b) = call(
        &app,
        &h4,
        "POST",
        "/api/plugin-host/model/complete",
        Some(json!({"prompt": "Summarise: Anna Schmidt wrote from anna@example.org."})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let sent = reached.lock().unwrap().join("\n");
    assert!(
        sent.contains("[PERSON_1]") && sent.contains("[EMAIL_1]"),
        "{sent}"
    );
    assert!(
        !sent.contains("Anna") && !sent.contains("anna@example.org"),
        "{sent}"
    );
    assert_eq!(
        b["output"], "Reply to Anna Schmidt at anna@example.org",
        "{b}"
    );

    // ── KI #67: a CLI lane without model:cli-tools approval is refused ──
    sqlx::query("UPDATE model_config SET provider = 'cli' WHERE name = 'remote'")
        .execute(&pool)
        .await
        .unwrap();
    let (s, b) = call(
        &app,
        &h4,
        "POST",
        "/api/plugin-host/model/complete",
        Some(json!({"prompt": "hi"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::CONFLICT,
            json!({"error": super::model::CLI_MODEL_REFUSAL, "code": "cli_model"})
        )
    );

    // ── KI #67: an approved CLI lane runs the CLI's one-shot completion ──
    sqlx::query("UPDATE model_config SET model_id = 'cli/claude' WHERE name = 'remote'")
        .execute(&pool)
        .await
        .unwrap();
    let mut cli_grant = grant("host-demo", USER, &scopes);
    cli_grant.workspace_id = Some(WS.into());
    cli_grant.max_protection = 4;
    cli_grant.model_cli_tools = true;
    let (token, _) = mint_host_token(cli_grant, 30_000, now_ms()).unwrap();
    let approved = vec![
        (HOST_API_EGRESS_HEADER, "host-demo".into()),
        (HOST_API_EGRESS_KEY_HEADER, key.key().to_owned()),
        ("authorization", format!("Bearer {token}")),
    ];
    let (s, b) = call(
        &app,
        &approved,
        "POST",
        "/api/plugin-host/model/complete",
        Some(json!({"system": "Be brief.", "prompt": "Summarise: Anna Schmidt wrote."})),
    )
    .await;
    assert_eq!(
        (s, &b),
        (
            StatusCode::OK,
            &json!({"output": "Reply to Anna Schmidt", "model": "remote", "cliTools": true})
        )
    );
    let stdin = std::fs::read_to_string(dir.join("stdin")).unwrap();
    // The prompt goes on stdin, pseudonymized at level 2, never in argv.
    assert!(
        stdin.starts_with("[System] Be brief.\n\nSummarise: [PERSON_1]"),
        "{stdin}"
    );
    let args = std::fs::read_to_string(dir.join("args")).unwrap();
    assert!(
        args.contains("--tools=\n") && !args.contains("Anna") && !args.contains("PERSON"),
        "{args}"
    );
    let cwd = std::fs::read_to_string(dir.join("cwd")).unwrap();
    assert!(
        cwd.trim_end().ends_with("octipus-cli/completion-cwd"),
        "{cwd}"
    );
    let a = audit_of(&pool, "model.complete").await;
    assert_eq!(
        (&a["model"], &a["cliTools"]),
        (&json!("remote"), &json!(true))
    );
    let logged: (i32, i32, String) = sqlx::query_as(
        "SELECT input_tokens, output_tokens, metadata->>'cliTools' FROM cost_log
          WHERE request_type = 'plugin:host-demo' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(logged, (4, 2, "true".into()));

    let _ = std::fs::remove_dir_all(&dir);
}
