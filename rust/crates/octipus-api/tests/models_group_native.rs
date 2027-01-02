//! N1 chunk (b): the native `modules`, `onboarding`, `capabilities`,
//! `local-engine`, part of `models`, and `/api/health/{detailed,models}`
//! with the Node reference unreachable (`127.0.0.1:1`): every answer is
//! Rust's (67921d0e, D14).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode, header};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, boot_workers, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ADMIN: &str = "55555555-5555-4555-8555-555555555551";
const MEMBER: &str = "55555555-5555-4555-8555-555555555552";
const A: Option<&str> = Some("chunkb-admin");
const M: Option<&str> = Some("chunkb-member");

async fn seed(pool: &PgPool, id: &str, token: &str, admin: bool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, $2, $3)")
        .bind(id)
        .bind(token)
        .bind(admin)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES ($1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(id).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": id, "username": token, "isAdmin": admin,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(token))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let mut req = req.body(body).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn onboarding_distinguishes_chat_and_install_assignments() {
    let (_pg, _, pool) = common::start_pg().await;
    seed(&pool, ADMIN, "chunkb-admin", true).await;
    seed(&pool, MEMBER, "chunkb-member", false).await;
    sqlx::query("UPDATE users SET install_models = false WHERE id = $1::uuid")
        .bind(MEMBER)
        .execute(&pool)
        .await
        .unwrap();
    let app = router(Arc::new(AppState::new(None, None).unwrap().with_native(
        Native::new(
            pool.clone(),
            [("OLLAMA_URL".to_owned(), "http://127.0.0.1:1".to_owned())].into(),
        ),
    )));
    let read = |token| call(&app, Method::GET, "/api/onboarding", token, None);

    let (status, empty) = read(A).await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["models"]["chatAssigned"], false);
    assert_eq!(empty["models"]["embeddingReady"], false);
    sqlx::query("INSERT INTO model_config (name, provider, model_id, topic_roles) VALUES ('everyday', 'openai', 'chat-id', '{\"everyday\":\"primary\"}')")
        .execute(&pool).await.unwrap();

    let (_, admin) = read(A).await;
    assert_eq!(admin["models"]["chatAssigned"], true);
    assert_eq!(admin["models"]["textReady"], false);
    assert_eq!(admin["models"]["backgroundAssigned"], false);
    assert_eq!(admin["models"]["connection"]["modelId"], "chat-id");
    assert_eq!(
        admin["models"]["modelConfigs"]["everyday"],
        json!({
            "provider": "openai", "modelId": "chat-id", "enabled": true, "connectionOverride": false
        })
    );
    for (endpoint, key_ref) in [
        (Some("http://127.0.0.1:9"), None),
        (None, Some("env:TEST_MODEL_KEY")),
    ] {
        sqlx::query(
            "UPDATE model_config SET endpoint = $1, api_key_ref = $2 WHERE name = 'everyday'",
        )
        .bind(endpoint)
        .bind(key_ref)
        .execute(&pool)
        .await
        .unwrap();
        let (_, admin) = read(A).await;
        assert_eq!(admin["models"]["chatAssigned"], true);
        assert!(admin["models"].get("connection").is_none());
        assert_eq!(
            admin["models"]["modelConfigs"]["everyday"]["connectionOverride"],
            true
        );
    }
    let (_, member) = read(M).await;
    assert_eq!(member["models"]["chatAssigned"], false);

    sqlx::query("INSERT INTO model_config (name, provider, model_id, owner_user_id) VALUES ($1, 'openai', 'personal-id', $2::uuid)")
        .bind(format!("u/{MEMBER}/mine")).bind(MEMBER).execute(&pool).await.unwrap();
    let (_, personal) = read(M).await;
    assert_eq!(personal["models"]["chatAssigned"], true);
    assert_eq!(personal["models"]["textReady"], false);
    assert_eq!(personal["models"]["byTopic"], json!({}));
    assert_eq!(personal["models"]["names"], json!([]));
    assert!(personal["models"].get("connection").is_none());
    assert!(personal["models"].get("modelConfigs").is_none());
    sqlx::query("INSERT INTO model_config (name, provider, model_id, endpoint, is_enabled) VALUES ('ollama sample', 'ollama', 'sample', 'http://127.0.0.1:9', false)")
        .execute(&pool).await.unwrap();
    let (_, admin) = read(A).await;
    assert_eq!(
        admin["models"]["ollamaModels"]["ollama sample"],
        json!({
            "modelId": "sample", "endpoint": "http://127.0.0.1:9", "enabled": false
        })
    );
    let (_, member) = read(M).await;
    assert!(member["models"].get("ollamaModels").is_none());
}

#[tokio::test]
async fn first_boot_model_accepts_the_conformance_metadata_patch() {
    let dir = tempfile::tempdir().unwrap();
    let state = |pool: &PgPool, model: &str| {
        let env = Env::from(
            [
                ("BOOTSTRAP_PROVIDER", "custom-openai"),
                ("BOOTSTRAP_MODEL", model),
                ("BOOTSTRAP_API_KEY", "fake-key"),
                ("MASTER_KEY", "test-only-master-key-0123456789abcdef"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_native(Native::new(pool.clone(), env)),
        )
    };
    {
        let (_pg, _url, pool) = common::start_pg().await;
        let incomplete = state(&pool, "   ");
        boot_workers::boot(&incomplete, true, &dir.path().join("incomplete-mcp-token")).await;
        // Voice-lane migration may create its own model on this boot.
        for sql in [
            "SELECT count(*) FROM model_config WHERE provider = 'custom-openai'",
            "SELECT count(*) FROM vault WHERE name = 'custom-openai_api_key'",
        ] {
            let count = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 0, "{sql}");
        }
    }

    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool, ADMIN, A.unwrap(), true).await;
    let token = dir.path().join("mcp-token");
    let configured = state(&pool, "fake-model");
    boot_workers::boot(&configured, true, &token).await;
    let app = router(configured);
    let path = "/api/models/custom-openai%20fake-model";
    let metadata = json!({"customProvider": {"auth": {"type": "bearer"}, "pathOverride": "/chat/completions"}});
    let (status, body) = call(
        &app,
        Method::PATCH,
        path,
        A,
        Some(json!({
            "supportsTools": true, "supportsStreaming": true, "contextWindow": 128_000,
            "metadata": metadata
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let restarted = state(&pool, "replacement");
    boot_workers::boot(&restarted, true, &token).await;
    let (status, body) = call(&router(restarted), Method::GET, path, A, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = sqlx::query_as::<_, (String, bool)>(
        "SELECT name, metadata = $1::jsonb FROM model_config WHERE provider = 'custom-openai'",
    )
    .bind(metadata.to_string())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, [("custom-openai fake-model".to_owned(), true)]);
}

#[tokio::test]
async fn chunk_b_groups_answer_without_node() {
    // The local-engine routes resolve their directory from this process's
    // environment. Set it in an isolated child so the runtime only sees a
    // directory owned by this test, even when the parent has a configured engine.
    const CHILD: &str = "OCTIPUS_N1_B_LOCAL_ENGINE_TEST";
    if std::env::var_os(CHILD).is_none() {
        let engine_dir = tempfile::tempdir().unwrap();
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &common::test_name(module_path!(), "chunk_b_groups_answer_without_node"),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OCTIPUS_MODELS_DIR", engine_dir.path())
            .kill_on_drop(true)
            .status()
            .await
            .unwrap();
        engine_dir.close().unwrap();
        assert!(status.success(), "isolated models test exited {status}");
        return;
    }
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, ADMIN, "chunkb-admin", true).await;
    seed(&pool, MEMBER, "chunkb-member", false).await;
    let app = router(Arc::new(AppState::new(None, None).unwrap().with_native(
        Native::new(
            pool.clone(),
            [("OLLAMA_URL".to_owned(), "http://127.0.0.1:1".to_owned())].into(),
        ),
    )));
    let g = |p: &'static str, t| {
        let app = app.clone();
        async move { call(&app, Method::GET, p, t, None).await }
    };

    let (s, member_setup) = g("/api/onboarding", M).await;
    assert_eq!(s, StatusCode::OK, "{member_setup}");
    assert_eq!(member_setup["models"]["names"], json!([]));
    assert_eq!(member_setup["models"]["byTopic"], json!({}));
    assert_eq!(member_setup["cliTools"], json!([]));
    assert_eq!(member_setup["workspaceRoot"], Value::Null);
    assert!(member_setup.get("localEmbedding").is_none());
    assert_eq!(member_setup["workspaces"].as_array().unwrap().len(), 1);
    let (s, admin_setup) = g("/api/onboarding/", A).await;
    assert_eq!(s, StatusCode::OK, "{admin_setup}");
    assert_eq!(admin_setup["isAdmin"], true);
    assert_eq!(admin_setup["cliTools"].as_array().unwrap().len(), 9);
    assert_ne!(
        admin_setup["workspaces"][0]["id"],
        member_setup["workspaces"][0]["id"]
    );

    // ── modules ──
    let (s, b) = g("/api/modules", M).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["modules"].as_array().unwrap().len(), 10);
    assert_eq!(b["enabled"], json!([]));
    let caps = b["capabilities"].as_array().unwrap();
    assert_eq!(caps.len(), 6);
    assert_eq!(
        caps[0],
        json!({"id":"embedding","title":"Search & memory","on":false,"reason":"needs an embedding model","setupHref":"/topics"})
    );
    let (s, _) = call(
        &app,
        Method::PUT,
        "/api/modules/mail",
        M,
        Some(json!({"on": true})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, b) = call(
        &app,
        Method::PUT,
        "/api/modules/mail",
        A,
        Some(json!({"on": true})),
    )
    .await;
    assert_eq!(
        (s, &b["enabled"]),
        (StatusCode::OK, &json!(["mail"])),
        "{b}"
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/modules/enable",
        A,
        Some(json!({"ids": ["business", "nope"]})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({"error": "Unknown module: nope"})
        )
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/modules/enable",
        A,
        Some(json!({"ids": ["business"]})),
    )
    .await;
    assert_eq!(
        (s, &b["enabled"]),
        (StatusCode::OK, &json!(["business", "mail"])),
        "{b}"
    );
    let (s, _) = call(
        &app,
        Method::PUT,
        "/api/modules/mail",
        A,
        Some(json!({"on": "yes"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE resource_id = 'modules.enabled'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audits, 2);

    // Protection levels need a local model that can run a chat.
    let protect = |on: bool| {
        call(
            &app,
            Method::PUT,
            "/api/modules/protection",
            A,
            Some(json!({ "on": on })),
        )
    };
    let refused = |(s, b): (StatusCode, Value), why: &str| {
        assert_eq!(s, StatusCode::CONFLICT, "{b}");
        let error = b["error"].as_str().unwrap();
        assert!(error.contains(why) && error.contains("Models page"), "{b}");
    };
    refused(protect(true).await, "no local model is set up");
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/modules/enable",
        A,
        Some(json!({"ids": ["protection"]})),
    )
    .await;
    refused((s, b), "no local model is set up");
    let (_, b) = g("/api/modules", A).await;
    let blocked = |b: &Value| {
        b["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "protection")
            .unwrap()
            .get("blocked")
            .is_some()
    };
    assert!(
        blocked(&b) && b["protection"]["localModel"].is_null(),
        "{b}"
    );

    let local = |name: &'static str, tools: bool| {
        sqlx::query("INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools) VALUES ($1, 'custom-openai', $1, 'http://127.0.0.1:9/v1', '{\"dataPolicy\": {\"hosting\": \"local\"}}'::jsonb, true, $2)")
            .bind(name)
            .bind(tools)
            .execute(&pool)
    };
    local("reader", false).await.unwrap();
    refused(protect(true).await, "no local model can call tools");
    local("b-agent", true).await.unwrap();
    local("a-agent", true).await.unwrap();
    let (s, b) = protect(true).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(!blocked(&b), "{b}");
    assert_eq!(
        b["protection"],
        json!({"localModel": "a-agent", "localModels": ["a-agent", "b-agent"], "preferred": null,
               "externalConfidential": false, "missing": null})
    );
    // Without one it can still be turned off, and says what is wrong until then.
    sqlx::query("DELETE FROM model_config WHERE name IN ('reader', 'a-agent', 'b-agent')")
        .execute(&pool)
        .await
        .unwrap();
    let (_, b) = g("/api/modules", A).await;
    assert!(blocked(&b), "{b}");
    assert_eq!(protect(false).await.0, StatusCode::OK);

    // ── onboarding ──
    assert_eq!(
        g("/api/onboarding/progress", M).await,
        (StatusCode::OK, json!({}))
    );
    let (s, b) = call(&app, Method::PUT, "/api/onboarding/progress", M,
        Some(json!({"dismissed": true, "useCases": ["company", "x"], "answers": {"models.key": "secret", "a": 1}}))).await;
    assert_eq!(
        (s, &b),
        (
            StatusCode::OK,
            &json!({"answers": {"a": 1}, "useCases": ["company"], "dismissed": true})
        ),
        "{b}"
    );
    assert_eq!(g("/api/onboarding/progress", M).await.1, b);
    let save_progress = |patch| {
        call(
            &app,
            Method::PUT,
            "/api/onboarding/progress",
            M,
            Some(patch),
        )
    };
    let (status, completed) = save_progress(json!({"completed": true})).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert!(completed["completedAt"].is_string());
    let (_, updated) = save_progress(json!({"answers": {"a": 2}})).await;
    assert_eq!(updated["completedAt"], completed["completedAt"]);
    let (status, restarted) = save_progress(json!({"completed": false})).await;
    assert_eq!(status, StatusCode::OK, "{restarted}");
    assert_eq!(
        restarted,
        json!({"dismissed":true,"useCases":["company"],"answers":{"a":2}})
    );
    assert_eq!(g("/api/onboarding/progress", M).await.1, restarted);
    let put = |body: &'static str| {
        let app = app.clone();
        async move {
            call(
                &app,
                Method::PUT,
                "/api/onboarding/standing-instructions",
                M,
                Some(json!({"body": body})),
            )
            .await
        }
    };
    let (s, first) = put("# HEARTBEAT\nCheck the mail").await;
    assert_eq!(
        (s, &first["appended"]),
        (StatusCode::OK, &json!(false)),
        "{first}"
    );
    assert_eq!(put("Check the mail").await.1, first);
    let (_, third) = put("Water the plants").await;
    assert_eq!(
        (&third["noteId"], &third["appended"]),
        (&first["noteId"], &json!(true))
    );
    let (body, pinned): (String, bool) =
        sqlx::query_as("SELECT body, pinned FROM notes WHERE slug = 'heartbeat'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        pinned && body.contains("## Added by the setup guide") && body.contains("Water the plants"),
        "{body}"
    );

    // ── capabilities ──
    assert_eq!(g("/api/capabilities", M).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g("/api/capabilities", A).await, (StatusCode::OK, json!([])));
    let (s, b) = call(&app, Method::POST, "/api/capabilities/probe", A, None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["count"].as_u64().unwrap() > 2, "{b}");
    let rows = g("/api/capabilities", A).await.1;
    let voice = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["toolId"] == "voice")
        .expect("probe includes voice");
    assert_eq!(voice["available"], false);
    assert_eq!(voice["degraded"], false);
    assert_eq!(
        voice["reason"],
        "No telephony provider configured (voice.telephonyProvider)"
    );
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|r| r["toolId"] == "ollama" && r["installerKind"] == "node-exec"),
        "{rows}"
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/capabilities/docker/install",
        A,
        None,
    )
    .await;
    assert_eq!((s, &b["ok"]), (StatusCode::CONFLICT, &json!(false)), "{b}");

    // ── local engine ──
    let (s, b) = g("/api/local-engine", A).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (&b["job"], &b["embeddingBound"], &b["engine"]["installed"]),
        (&Value::Null, &Value::Null, &json!(false))
    );
    assert!(
        b["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["default"] == json!(true))
    );
    sqlx::query("INSERT INTO model_config (name, provider, model_id) VALUES ('local x', 'local-engine', 'x')")
        .execute(&pool).await.unwrap();
    let (s, b) = call(&app, Method::DELETE, "/api/local-engine", A, None).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({"ok": true, "removedRows": ["local x"]})
        )
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/local-engine/install",
        A,
        Some(json!({"model": "nope"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(g("/api/local-engine", M).await.0, StatusCode::FORBIDDEN);

    // ── models (this module's part) ──
    assert!(
        g("/api/models/presets", M).await.1["presets"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    let (s, b) = g("/api/models/usage", M).await;
    assert_eq!(
        (s, &b["stats"]["requestCount"]),
        (StatusCode::OK, &json!(0)),
        "{b}"
    );
    assert_eq!(
        g("/api/models/usage/daily?days=7", M).await.1,
        json!({"daily": []})
    );
    assert_eq!(
        g("/api/models/usage/global", M).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        g("/api/models/usage/global?since=2026-01-01", A).await.0,
        StatusCode::OK
    );
    assert_eq!(
        g("/api/models/usage/global?since=garbage", A).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        g("/api/models/usage/session/not-a-uuid", M).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g(
            "/api/models/usage/session/00000000-0000-4000-8000-000000000000",
            M
        )
        .await,
        (StatusCode::NOT_FOUND, json!({"error": "Session not found"}))
    );
    // The session ledger includes requests beyond the agent history page,
    // and its token totals can exceed a 32-bit counter.
    let usage_session = "55555555-5555-4555-8555-555555555553";
    sqlx::query("INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ($1::uuid, $2::uuid, 'webchat', 'usage')")
        .bind(usage_session)
        .bind(MEMBER)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO cost_log (session_id, user_id, model_name, input_tokens, output_tokens, cached_input_tokens, total_cost)
         SELECT $1::uuid, $2::uuid, 'test-model', 5000000, 40, 1000000, 0.125 FROM generate_series(1, 600)
         UNION ALL SELECT NULL::uuid, $2::uuid, 'test-model', 12345, 99, 0, 1::real",
    )
    .bind(usage_session)
    .bind(MEMBER)
    .execute(&pool)
    .await
    .unwrap();
    let usage_url = format!("/api/models/usage/session/{usage_session}");
    let (status, usage) = call(&app, Method::GET, &usage_url, M, None).await;
    assert_eq!(status, StatusCode::OK, "{usage}");
    assert_eq!(usage["stats"]["requestCount"], json!(600));
    assert_eq!(usage["stats"]["totalInputTokens"], json!(3_000_000_000_i64));
    assert_eq!(usage["stats"]["totalOutputTokens"], json!(24_000));
    assert_eq!(usage["stats"]["cacheReadTokens"], json!(600_000_000));
    assert_eq!(usage["stats"]["totalCost"].as_f64(), Some(75.0));
    assert_eq!(
        call(&app, Method::GET, &usage_url, A, None).await.0,
        StatusCode::NOT_FOUND
    );
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id) VALUES ('m1', 'openai', 'gpt-x')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO model_config (name, provider, model_id, owner_user_id) VALUES ($1, 'openai', 'gpt-y', $2::uuid)")
        .bind(format!("u/{MEMBER}/mine")).bind(MEMBER).execute(&pool).await.unwrap();
    let (s, b) = call(&app, Method::POST, "/api/models/m1/default", A, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"success": true})));
    let (s, b) = call(&app, Method::POST, "/api/models/ghost/default", A, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"success": false})));
    let personal = format!("/api/models/u%2F{MEMBER}%2Fmine");
    let (s, b) = call(&app, Method::DELETE, &personal, A, None).await;
    assert_eq!(
        (s, &b["deleted"]),
        (StatusCode::FORBIDDEN, &json!(false)),
        "{b}"
    );
    assert_eq!(
        call(&app, Method::DELETE, "/api/models/m1", A, None).await,
        (StatusCode::OK, json!({"deleted": true}))
    );
    let (s, b) = g("/api/models/health", A).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(
        b["overall"].is_string() && b["services"].as_array().unwrap().len() == 2,
        "{b}"
    );

    // ── health (HealthChecker) ──
    let (s, b) = g("/api/health/detailed", M).await;
    assert_eq!((s, &b["status"]), (StatusCode::OK, &json!("ok")), "{b}");
    assert!(b.get("health").is_none());
    let (s, b) = g("/api/health/detailed", A).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["health"]["openai"]["status"], "not_configured", "{b}");
    assert_eq!(
        b["health"]["custom"]["message"],
        "No custom endpoints registered"
    );
    assert_eq!(b["health"]["scheduler"]["status"], "not_configured");
    assert_eq!(b["cliExecutables"].as_array().unwrap().len(), 6);
    assert_eq!(g("/api/health/models", M).await.0, StatusCode::FORBIDDEN);
    let (s, b) = g("/api/health/models", A).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["providers"].is_array());
    octipus_db::kv::set(
        &pool,
        "health:all",
        &json!([{"provider":"cached-provider","status":"healthy","models":[],
                 "lastChecked":"2026-01-01T00:00:00.000Z"}])
        .to_string(),
        30,
    )
    .await
    .unwrap();
    assert_eq!(
        g("/api/health/models", A).await,
        (
            StatusCode::OK,
            json!({"providers":[{"provider":"cached-provider","status":"healthy",
            "models":0,"lastChecked":"2026-01-01T00:00:00.000Z"}]})
        )
    );

    for path in ["/api/health/detailed/", "/api/health/models/"] {
        assert_eq!(g(path, None).await.0, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(
            call(&app, Method::HEAD, path, A, None).await.0,
            StatusCode::OK,
            "{path}"
        );
    }
    let (s, b) = g("/api/health/detailed/", M).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["status"], "ok");
    assert!(b.get("health").is_none());
    assert_eq!(g("/api/health/models/", M).await.0, StatusCode::FORBIDDEN);
    assert!(g("/api/health/models/", A).await.1["providers"].is_array());
    for path in ["/api/health/live/", "/api/health/ready/"] {
        assert_eq!(g(path, None).await.0, StatusCode::OK, "{path}");
    }
    for path in [
        "/api/health/database/",
        "/api/health/storage/",
        "/api/health/time/",
        "/api/health/browser-bridge/",
    ] {
        assert_eq!(g(path, None).await.0, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(g(path, M).await.0, StatusCode::OK, "{path}");
    }
    assert_eq!(g("/api/health/features/", M).await.0, StatusCode::FORBIDDEN);

    drop(pg);
}

#[test]
fn group_b_contract_operations_have_native_mounts() {
    let contract: Value =
        serde_json::from_str(include_str!("../../../../contract/openapi.json")).unwrap();
    let routes = octipus_api::native_route_table();
    let mut scoped = 0;
    for (path, operations) in contract["paths"].as_object().unwrap() {
        for (method, op) in operations.as_object().unwrap() {
            let group = op["tags"].get(0).and_then(Value::as_str);
            if !matches!(
                group,
                Some("models" | "capabilities" | "local-engine" | "modules" | "onboarding")
            ) && !matches!(path.as_str(), "/api/health/detailed" | "/api/health/models")
            {
                continue;
            }
            scoped += 1;
            assert!(
                routes
                    .iter()
                    .any(|r| r.method.eq_ignore_ascii_case(method) && r.path == path),
                "{method} {path}"
            );
        }
    }
    assert_eq!(scoped, 55);
}

/// N1 wave 2 (b2): the rest of `models`, `/api/me/models` and `/v1/models`,
/// still with the Node reference unreachable.
#[tokio::test]
async fn chunk_b2_models_answer_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, ADMIN, "chunkb-admin", true).await;
    seed(&pool, MEMBER, "chunkb-member", false).await;
    let env: Env = [(
        "MASTER_KEY".to_owned(),
        "test-only-master-key-0123456789abcdef".to_owned(),
    )]
    .into();
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));
    let g = |p: String, t| {
        let app = app.clone();
        async move { call(&app, Method::GET, &p, t, None).await }
    };
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata) VALUES
           ('m2', 'gemini', 'gemini-2.5-pro', 'https://x.example', '{\"capabilities\":{\"embeddings\":true}}'),
           ('off', 'openai', 'gpt-x', NULL, '{}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE model_config SET is_enabled = false WHERE name = 'off'")
        .execute(&pool)
        .await
        .unwrap();

    // ── list / one / v1 ──
    let (s, b) = g("/api/models".into(), M).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(g("/api/models/".into(), M).await, (s, b.clone()));
    let m2 = b["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "m2")
        .unwrap()
        .clone();
    assert!(m2.get("endpoint").is_none(), "{m2}");
    assert_eq!(m2["providerControls"]["cachedContent"], true);
    let (s, b) = g("/api/models".into(), A).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["models"].as_array().unwrap().len(), 2, "{b}");
    assert_eq!(b["models"][0]["endpoint"], "https://x.example", "{b}");
    let (s, b) = g("/api/models/m2".into(), M).await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.get("endpoint").is_none());
    assert_eq!(b["capabilities"]["embeddings"], true, "{b}");
    assert_eq!(b["capabilities"]["systemRole"], false);
    let (_, b) = g("/api/models/m2".into(), A).await;
    assert_eq!(b["endpoint"], "https://x.example");
    assert!(b["createdAt"].as_str().unwrap().ends_with('Z'), "{b}");
    assert_eq!(
        g("/api/models/off".into(), M).await.1,
        json!({"error": "Model not found"})
    );
    assert_eq!(g("/api/models/off".into(), A).await.1["isEnabled"], false);
    let (s, b) = g("/v1/models".into(), M).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let ids: Vec<&str> = b["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["octipus/agent", "m2"]);
    let (s, b) = g("/v1/models".into(), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{b}");

    // ── CLI quota ──
    assert_eq!(
        g("/api/models/cli/quota".into(), M).await.0,
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO kv_store (key, value) VALUES ('quota:claude-code', '{\"exhausted\":true,\"exhaustedAt\":\"x\",\"resetsAt\":\"2026-12-17T10:00:00.000Z\"}')")
        .execute(&pool).await.unwrap();
    let (s, b) = g("/api/models/cli/quota".into(), A).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["quotas"].as_array().unwrap().len(), 9);
    assert_eq!(
        b["quotas"][0],
        json!({"provider":"claude-code","hasQuota":false,"exhausted":true,"resetsAt":"2026-12-17T10:00:00.000Z"})
    );
    assert_eq!(
        b["quotas"][1],
        json!({"provider":"antigravity","hasQuota":true,"exhausted":false})
    );
    let (_, b) = g("/api/models/cli/quota/codex-cli/history?days=2".into(), A).await;
    assert_eq!(b["provider"], "codex-cli");
    assert_eq!(b["history"].as_array().unwrap().len(), 2, "{b}");
    assert_eq!(b["history"][0]["requestCount"], 0);
    let (_, b) = g("/api/models/cli/quota/codex-cli/history?days=x".into(), A).await;
    assert_eq!(b["history"], json!([]));
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/models/cli/quota/claude-code/clear",
        A,
        None,
    )
    .await;
    assert_eq!((s, b), (StatusCode::OK, json!({"success": true})));
    let (_, b) = g("/api/models/cli/quota".into(), A).await;
    assert_eq!(b["quotas"][0]["hasQuota"], true);

    // ── catalog, install job, billing ──
    let (s, b) = call(
        &app,
        Method::PUT,
        "/api/models/providers/openai/catalog",
        A,
        Some(json!({"models": [{"id": "gpt-x"}]})),
    )
    .await;
    assert_eq!((s, b), (StatusCode::OK, json!({"success": true})));
    let stored: String =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'models.catalog.openai'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(stored.contains("gpt-x"), "{stored}");
    assert_eq!(
        g("/api/models/install/nope".into(), M).await,
        (
            StatusCode::NOT_FOUND,
            json!({"error": "Install job not found"})
        )
    );
    assert_eq!(
        g(
            "/api/models/billing/report?provider=openai&start=a&end=b".into(),
            M
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        g(
            "/api/models/billing/report?provider=openai&start=a&end=b".into(),
            A
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Choose a valid billing interval of at most 31 days."})
        )
    );
    if std::env::var_os("OPENAI_ADMIN_KEY").is_none() {
        assert_eq!(
            g(
                "/api/models/billing/report?provider=openai&start=2026-12-01&end=2026-12-02".into(),
                A
            )
            .await,
            (
                StatusCode::BAD_REQUEST,
                json!({"error": "Configure OPENAI_ADMIN_KEY or the openai_admin_key system vault entry to read organization billing."})
            )
        );
    }

    let input = json!({"name":"lane-write", "provider":"openai", "modelId":"gpt-4o-mini", "maxTokens":1024, "topics":["everyday"]});
    assert_eq!(
        call(&app, Method::POST, "/api/models", M, Some(input.clone()))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (s, b) = call(&app, Method::POST, "/api/models", A, Some(input.clone())).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["defaultMaxTokens"], 1024);
    assert_eq!(b["topics"], json!([]));
    let (s, b) = call(&app, Method::POST, "/api/models", A, Some(input)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(
        b["error"],
        "A model with name \"lane-write\" already exists"
    );
    let (s, b) = call(
        &app,
        Method::PATCH,
        "/api/models/lane-write",
        A,
        Some(json!({"isEnabled": false, "supportsVision": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["isEnabled"], false);
    assert_eq!(b["capabilities"]["media"], false);
    let (s, b) = call(
        &app,
        Method::PATCH,
        "/api/models/lane-write",
        A,
        Some(json!({"maxTokens":512})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(b["error"], "defaultMaxTokens must not exceed maxTokens.");
    for (name, model, sign_in, expected) in [
        (
            "agy-cloud",
            "cli/antigravity",
            "google-cloud",
            StatusCode::OK,
        ),
        (
            "agy-typo",
            "cli/antigravity",
            "vertex",
            StatusCode::BAD_REQUEST,
        ),
        (
            "claude-cloud",
            "cli/claude-code",
            "google-cloud",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let input = json!({"name": name, "provider": "cli", "modelId": model, "maxTokens": 1024,
            "metadata": {"cliAgent": {"signIn": sign_in}}});
        let (s, b) = call(&app, Method::POST, "/api/models", A, Some(input)).await;
        assert_eq!(s, expected, "{name}: {b}");
    }

    // ── provider listings (nothing configured, no network needed) ──
    assert_eq!(
        g("/api/models/providers/ollama/models".into(), M).await.0,
        StatusCode::FORBIDDEN
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/models/custom/discover-models",
        A,
        Some(json!({"provider": "custom-openai"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({"configured": false, "error": "Endpoint URL is required", "models": []})
        )
    );
    let (_, b) = call(
        &app,
        Method::POST,
        "/api/models/custom/discover-models",
        A,
        Some(json!({"endpoint": "https://x.example/", "apiKeyRef": "nope"})),
    )
    .await;
    assert_eq!(b["configured"], false, "{b}");
    assert!(
        b["error"]
            .as_str()
            .unwrap()
            .starts_with("Could not resolve API key (apiKeyRef='nope')")
    );
    let (_, b) = call(
        &app,
        Method::POST,
        "/api/models/custom/discover-models",
        A,
        Some(json!({"endpoint": "http://127.0.0.1:1"})),
    )
    .await;
    assert!(
        b["error"]
            .as_str()
            .unwrap()
            .starts_with("Failed to reach endpoint: "),
        "{b}"
    );
    if std::env::var_os("OPENROUTER_API_KEY").is_none() {
        let (_, b) = g("/api/models/providers/openrouter/search?q=x".into(), A).await;
        assert_eq!(b["configured"], false, "{b}");
    }

    // ── /api/me/models ──
    assert_eq!(
        g("/api/me/models".into(), None).await,
        (
            StatusCode::UNAUTHORIZED,
            json!({"error": "Authentication required"})
        )
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/me/models",
        M,
        Some(json!({"slug": "Bad", "provider": "openai", "modelId": "gpt-4o", "key": "k", "x": 1})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "slug: slug must be 1–40 characters of a-z, 0-9 and -; body: Unrecognized key: \"x\""})
        )
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/me/models",
        M,
        Some(json!({"slug": "mine", "provider": "openai", "modelId": "gpt-4o", "key": "sk-1", "topics": ["coding"], "label": "Mine"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let name = format!("u/{MEMBER}/mine");
    assert_eq!(
        b["model"],
        json!({"name": name, "slug": "mine", "provider": "openai", "modelId": "gpt-4o",
               "label": "Mine", "endpoint": null, "isEnabled": true, "hasKey": true,
               "contextWindow": 128_000, "maxTokens": 16_384, "topics": ["build"]})
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/me/models",
        M,
        Some(json!({"slug": "mine", "provider": "openai", "modelId": "gpt-4o", "key": "sk-1"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::CONFLICT,
            json!({"error": "You already have a model named \"mine\""})
        )
    );
    let admin_path = format!("/api/models/u%2F{MEMBER}%2Fmine");
    let (s, b) = call(
        &app,
        Method::PATCH,
        &admin_path,
        A,
        Some(json!({"isEnabled": false})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(
        b["error"],
        "This is a personal model; only its owner manages it (Settings → My models)"
    );
    assert_eq!(g(admin_path, A).await.1, json!({"error":"Model not found"}));
    let (s, b) = call(
        &app,
        Method::PATCH,
        "/api/me/models/mine",
        M,
        Some(json!({"label": "", "maxTokens": 4096, "key": "sk-2"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["model"]["label"], Value::Null);
    assert_eq!(b["model"]["maxTokens"], 4096);
    let keys: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM vault WHERE name = $1 AND is_active AND user_id = $2",
    )
    .bind(format!("model-key:{name}"))
    .bind(MEMBER)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(keys, 1);
    let (_, b) = g("/api/me/models".into(), M).await;
    assert_eq!(b["models"].as_array().unwrap().len(), 1, "{b}");
    assert_eq!(
        b["topics"],
        json!(["build", "everyday", "verify", "research"])
    );
    assert_eq!(
        call(&app, Method::DELETE, "/api/me/models/mine", A, None).await,
        (StatusCode::NOT_FOUND, json!({"error": "Model not found"}))
    );
    assert_eq!(
        call(&app, Method::DELETE, "/api/me/models/mine", M, None).await,
        (StatusCode::OK, json!({"deleted": true}))
    );
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'personal_model_changed'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audits, 3);

    drop(pg);
}

#[tokio::test]
async fn model_install_and_probes_use_rust_and_scope_jobs() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, ADMIN, "chunkb-admin", true).await;
    seed(&pool, MEMBER, "chunkb-member", false).await;

    let provider = Router::new()
        .route(
            "/v1/models",
            axum::routing::get(|| async { axum::Json(json!({"data":[{"id":"local-model"}]})) }),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post(|headers: axum::http::HeaderMap| async move {
                assert!(!headers.contains_key("authorization"));
                axum::Json(json!({"choices":[{"message":{"role":"assistant","content":"ok"}}]}))
            }),
        )
        .route(
            "/api/tags",
            axum::routing::get(|| async {
                axum::Json(json!({"models":[{"name":"qwen3.5:0.8b"}]}))
            }),
        )
        .route(
            "/api/show",
            axum::routing::post(|| async {
                axum::Json(json!({"capabilities":["completion","tools"]}))
            }),
        )
        .route(
            "/api/chat",
            axum::routing::post(|| async { axum::Json(json!({"message":{"content":"ok"}})) }),
        )
        .route(
            "/api/pull",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                assert_eq!(body["name"], "qwen3.5:0.8b");
                assert_eq!(body["stream"], true);
                "{\"status\":\"pulling\",\"total\":10,\"completed\":5}\n{\"status\":\"success\"}\n"
            }),
        );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, provider).await.unwrap() });
    let _stop = test_support::AbortOnDrop(server.abort_handle());
    let env = [
        ("OLLAMA_URL".to_owned(), url.clone()),
        ("LITELLM_URL".to_owned(), "http://127.0.0.1:1".to_owned()),
    ]
    .into();
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));

    let install = "/api/models/install";
    let body = json!({"id":"qwen3.5:0.8b","bindTopics":["chat"]});
    let (status, _) = call(&app, Method::POST, install, M, Some(body.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, reply) = call(&app, Method::POST, install, A, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let job = format!("{install}/{}", reply["jobId"].as_str().unwrap());
    assert_eq!(
        call(&app, Method::GET, &job, M, None).await.0,
        StatusCode::NOT_FOUND
    );
    let finished = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let (s, snapshot) = call(&app, Method::GET, &job, A, None).await;
            assert_eq!(s, StatusCode::OK, "{snapshot}");
            if !matches!(snapshot["status"].as_str(), Some("pulling" | "registering")) {
                break snapshot;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("install job timed out");
    assert_eq!(finished["status"], "done", "{finished}");
    assert_eq!(finished["percent"], 100);
    let default: bool =
        sqlx::query_scalar("SELECT is_default FROM model_config WHERE name = 'qwen3.5:0.8b'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(default);

    let (status, reply) = call(
        &app,
        Method::GET,
        "/api/models/providers/ollama/available",
        A,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["models"][0]["id"], "qwen3.5:0.8b", "{reply}");
    assert_eq!(reply["models"][0]["supportsTools"], true);
    let (_, reply) = call(
        &app,
        Method::GET,
        "/api/models/providers/ollama/known",
        A,
        None,
    )
    .await;
    assert_eq!(reply, json!({"models":["qwen3.5:0.8b"]}));

    let (status, reply) = call(
        &app,
        Method::POST,
        "/api/models/test",
        A,
        Some(json!({"provider":"ollama","modelId":"qwen3.5:0.8b"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        reply,
        json!({"success":true,"message":"Model responded: \"ok\""})
    );

    for engine in ["llama.cpp", "vllm"] {
        let path = format!("/api/models/recommend?engine={engine}");
        let (status, reply) = call(&app, Method::POST, &path, A, None).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(
            reply["scored"][0]["entry"]["quant"],
            if engine == "vllm" { "BF16" } else { "Q4_K_M" }
        );
    }
    let discover = "/api/models/discover";
    let req = json!({"endpoint":format!("{url}/v1")});
    assert_eq!(
        call(&app, Method::POST, discover, M, Some(req.clone()))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (_, reply) = call(&app, Method::POST, discover, A, Some(req)).await;
    assert_eq!(reply["models"][0], "local-model", "{reply}");
    let (_,reply)=call(&app,Method::POST,"/api/models/test",A,Some(json!({
        "provider":"custom-openai","modelId":"local-model","endpoint":url,"metadata":{"customProvider":{"auth":{"type":"bearer"}}}
    }))).await;
    assert_eq!(reply["success"], true, "{reply}");

    let (status, reply) = call(
        &app,
        Method::POST,
        "/api/models/missing/check-capabilities",
        A,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    assert_eq!(
        call(&app, Method::POST, "/api/models/recommend", M, None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&app, Method::GET, "/api/models/cli/status", M, None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    drop(pg);
}

mod test_support {
    pub(super) struct AbortOnDrop(pub(super) tokio::task::AbortHandle);

    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
}
