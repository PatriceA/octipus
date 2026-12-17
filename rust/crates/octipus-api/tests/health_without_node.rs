//! The native `/api/health*` routes with the Node reference unreachable
//! (`127.0.0.1:1`): every request is answered here, none is a 502 from the
//! proxy (67921d0e, D14).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{StatusCode, header};
use axum::response::Response;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ADMIN: &str = "44444444-4444-4444-8444-444444444444";
const MEMBER: &str = "44444444-4444-4444-8444-444444444445";
const ADMIN_TOKEN: &str = "health-qa-admin";
const MEMBER_TOKEN: &str = "health-qa-member";

async fn seed_session(pool: &PgPool, id: &str, token: &str, admin: bool) {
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

async fn request(app: &Router, path: &str, token: Option<&str>) -> Response {
    let mut req = Request::builder().uri(path);
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    app.clone().oneshot(req).await.unwrap()
}

async fn get(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let res = request(app, path, token).await;
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn health_app(pool: PgPool) -> Router {
    router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool, Env::default())),
    ))
}

#[tokio::test]
async fn health_answers_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed_session(&pool, ADMIN, ADMIN_TOKEN, true).await;
    seed_session(&pool, MEMBER, MEMBER_TOKEN, false).await;
    let app = health_app(pool.clone());

    for path in [
        "/api/health",
        "/api/health/",
        "/api/health/live",
        "/api/health/ready",
        "/api/health/database",
        "/api/health/storage",
    ] {
        let (status, body) = get(&app, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    assert_eq!(
        get(&app, "/api/health/ready", None).await.1,
        json!({"ready": true})
    );
    assert_eq!(
        get(&app, "/api/health/live", None).await.1,
        json!({"live": true})
    );
    let db = get(&app, "/api/health/database", None).await.1;
    assert_eq!(
        (db["service"].as_str(), db["status"].as_str()),
        (Some("database"), Some("healthy"))
    );

    for path in [
        "/api/health/time",
        "/api/health/browser-bridge",
        "/api/health/features",
    ] {
        for token in [None, Some("unknown-health-session")] {
            let (status, body) = get(&app, path, token).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
            assert_eq!(body, json!({"error": "Authentication required"}));
        }
    }

    let member = Some(MEMBER_TOKEN);
    let (status, body) = get(&app, "/api/health/browser-bridge", member).await;
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({"connected": false}))
    );
    let (status, body) = get(&app, "/api/health/time", member).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["timezone"].is_string() && body["utcOffset"].is_i64(),
        "{body}"
    );
    assert_eq!(
        get(&app, "/api/health/features", member).await,
        (
            StatusCode::FORBIDDEN,
            json!({"error": "Admin access required"})
        )
    );

    // No model rows: every feature is off, each with its hint.
    let admin = Some(ADMIN_TOKEN);
    let (status, body) = get(&app, "/api/health/features", admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["features"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    assert_eq!(rows[0]["topic"], "general");
    assert!(rows[0]["required"].as_bool().unwrap());
    assert!(
        rows.iter()
            .all(|r| r["configured"] == false && r["model"].is_null() && r["hint"].is_string())
    );

    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, is_default, supports_vision, topics)
         VALUES ('Default vision', 'openai', 'test-default', true, true, ARRAY['build'])",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_feature_models(
        &app,
        &[
            ("chat", "Default vision"),
            ("build", "Default vision"),
            ("vision", "Default vision (default model)"),
            ("ocr", "Default vision (default model)"),
        ],
    )
    .await;

    sqlx::query(
        r#"INSERT INTO model_config (name, provider, model_id, is_enabled, topic_roles)
         VALUES
            ('Vision lane', 'openai', 'test-vision', true, '{"vision":"primary"}'),
            ('Disabled OCR', 'openai', 'test-ocr', false, '{"ocr":"primary"}')"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_feature_models(&app, &[("vision", "Vision lane"), ("ocr", "Vision lane")]).await;
    drop(pg);
}

/// `/api/health/channels` and `/api/metrics` answer from Rust with Node
/// unreachable: channels 401 signed out, 403 for a member, the adapters for
/// an admin; metrics Node's 404 text while no `METRICS_TOKEN` is set.
#[tokio::test]
async fn channels_and_metrics_answer_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed_session(&pool, ADMIN, ADMIN_TOKEN, true).await;
    seed_session(&pool, MEMBER, MEMBER_TOKEN, false).await;
    let app = health_app(pool.clone());
    let rows = json!([{"type": "webchat", "name": "Web Chat", "connected": true}]);
    for path in ["/api/health/channels", "/api/health/channels/"] {
        for token in [None, Some("unknown-health-session")] {
            assert_eq!(
                get(&app, path, token).await,
                (
                    StatusCode::UNAUTHORIZED,
                    json!({"error": "Authentication required"})
                ),
                "{path}"
            );
        }
        assert_eq!(
            get(&app, path, Some(MEMBER_TOKEN)).await,
            (
                StatusCode::FORBIDDEN,
                json!({"error": "Admin access required"})
            ),
            "{path}"
        );
        assert_eq!(
            get(&app, path, Some(ADMIN_TOKEN)).await,
            (StatusCode::OK, json!({"channels": rows})),
            "{path}"
        );
    }
    assert_eq!(
        get(&app, "/api/gateway/adapters", Some(ADMIN_TOKEN)).await,
        (StatusCode::OK, json!({"adapters": rows}))
    );
    for path in ["/api/metrics", "/api/metrics/"] {
        let res = request(&app, path, Some(ADMIN_TOKEN)).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"metrics disabled (set METRICS_TOKEN to enable)");
    }
    drop(pg);
}

/// `/api/metrics` is gated by the application's `METRICS_TOKEN` (Node's
/// `process.env`), the front's `/metrics` by its own token: one does not
/// open the other.
#[tokio::test]
async fn api_metrics_uses_the_app_token_not_the_front_token() {
    let (pg, _, pool) = common::start_pg().await;
    let app = router(Arc::new(
        AppState::new(
            Some(octipus_core::Secret::new("front-token")),
            &"http://127.0.0.1:1".parse().unwrap(),
            None,
        )
        .unwrap()
        .with_native(Native::new(
            pool,
            env(&[
                ("METRICS_TOKEN", "app-token"),
                ("ARTIFACTS_HOST", "art.example"),
                ("PUBLIC_URL", "https://app.example"),
            ]),
        )),
    ));
    // Channels requires a settings snapshot, so the following scrapes
    // exercise the warm path with artifact-host routing enabled.
    let channels = request_on(&app, "app.example", "/api/health/channels", None).await;
    assert_eq!(channels.status(), StatusCode::UNAUTHORIZED);
    for (path, status) in [
        ("/api/metrics?token=front-token", StatusCode::UNAUTHORIZED),
        ("/api/metrics?token=app-token", StatusCode::OK),
        ("/metrics?token=front-token", StatusCode::OK),
        ("/metrics?token=app-token", StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(request(&app, path, None).await.status(), status, "{path}");
    }
    let res = request(&app, "/api/metrics", Some("app-token")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()[header::CONTENT_TYPE],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&body);
    // Node's registry (src/core/telemetry.ts), not the front's.
    for line in [
        "octipus_up 1",
        "octipus_db_up 1",
        "octipus_storage_up 1",
        "# TYPE octipus_build_info gauge",
        "# TYPE octipus_llm_requests_total counter",
    ] {
        assert!(body.lines().any(|l| l == line), "{line} missing:\n{body}");
    }
    assert!(body.contains("octipus_build_info{version=\""), "{body}");
    assert!(!body.contains("http_requests_total"), "{body}");
    for path in ["/api/metrics", "/api/metrics/"] {
        let res = request_on(&app, "art.example", path, Some("app-token")).await;
        assert_eq!(
            json_of(res).await,
            (StatusCode::NOT_FOUND, json!({"error": "Not found"})),
            "{path}"
        );
    }
    drop(pg);
}

#[tokio::test]
async fn api_metrics_answers_before_a_settings_snapshot() {
    let pool = PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").unwrap();
    pool.close().await;
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(
                pool,
                env(&[
                    ("METRICS_TOKEN", "app-token"),
                    ("PUBLIC_URL", "https://app.example"),
                ]),
            )),
    ));
    for path in ["/api/metrics", "/api/metrics/"] {
        let query = format!("{path}?token=app-token");
        let rejected = request_on(&app, "app.example", &query, Some("wrong-token")).await;
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED, "{path}");
        let body = to_bytes(rejected.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"unauthorized");

        let res = request_on(&app, "app.example", &query, None).await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        // The database is gone: the scrape still answers, with it down.
        for line in ["octipus_up 1", "octipus_db_up 0", "octipus_storage_up 0"] {
            assert!(body.lines().any(|l| l == line), "{line} missing:\n{body}");
        }
        // Any other host may be an `artifacts.host` stored in the database,
        // which is unknown before the first snapshot: no registry there.
        for host in ["art.example", "localhost:3001"] {
            let res = request_on(&app, host, &query, None).await;
            assert_eq!(
                res.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{host}{path}"
            );
            assert_eq!(res.extensions().get::<octipus_api::RouteKind>(), None);
            let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            assert!(!String::from_utf8_lossy(&body).contains("octipus_up"));
        }
    }
}

/// HEAD is Hono's GET without a body on every health and metrics path, in
/// each front state: warm, before a settings snapshot and without a
/// database. Nothing reaches the unreachable Node reference (D14).
#[tokio::test]
async fn head_and_dataless_front_stay_native() {
    let (pg, _, pool) = common::start_pg().await;
    seed_session(&pool, ADMIN, ADMIN_TOKEN, true).await;
    let app = health_app(pool.clone());
    for path in [
        "/api/health",
        "/api/health/live",
        "/api/health/ready",
        "/api/health/channels",
        "/api/health/channels/",
        "/api/health/time",
        "/api/metrics",
        "/api/metrics/",
    ] {
        let got = request(&app, path, Some(ADMIN_TOKEN)).await.status();
        let head = send(&app, "HEAD", path, Some(ADMIN_TOKEN)).await;
        assert_eq!(head.status(), got, "HEAD {path}");
        assert_eq!(
            head.extensions().get::<octipus_api::RouteKind>(),
            None,
            "HEAD {path}"
        );
        let body = to_bytes(head.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty(), "HEAD {path}");
    }
    drop(pg);

    let bare = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None).unwrap(),
    ));
    for method in ["GET", "HEAD"] {
        for (path, status) in [
            ("/api/health", StatusCode::OK),
            ("/api/health/live", StatusCode::OK),
            ("/api/health/ready", StatusCode::SERVICE_UNAVAILABLE),
            ("/api/health/database", StatusCode::OK),
            ("/api/health/channels", StatusCode::SERVICE_UNAVAILABLE),
            ("/api/health/channels/", StatusCode::SERVICE_UNAVAILABLE),
            ("/api/health/features", StatusCode::SERVICE_UNAVAILABLE),
            ("/api/metrics", StatusCode::NOT_FOUND),
            ("/api/metrics/", StatusCode::NOT_FOUND),
        ] {
            let res = send(&bare, method, path, Some(ADMIN_TOKEN)).await;
            assert_eq!(res.status(), status, "{method} {path}");
            assert_eq!(
                res.extensions().get::<octipus_api::RouteKind>(),
                None,
                "{method} {path} reached Node"
            );
        }
    }
    assert_eq!(
        get(&bare, "/api/health/database", None).await.1,
        json!({"service": "database", "status": "unhealthy"})
    );
}

#[tokio::test]
async fn unsupported_health_and_metrics_methods_stay_native() {
    let (pg, _, pool) = common::start_pg().await;
    seed_session(&pool, ADMIN, ADMIN_TOKEN, true).await;
    let app = health_app(pool);
    for path in [
        "/api/health/live",
        "/api/health/channels/",
        "/api/metrics",
        "/api/metrics/",
    ] {
        let response = send(&app, "POST", path, Some(ADMIN_TOKEN)).await;
        assert_eq!(
            response.extensions().get::<octipus_api::RouteKind>(),
            None,
            "POST {path} reached Node"
        );
        assert_eq!(
            json_of(response).await,
            (StatusCode::NOT_FOUND, json!({"error": "Not found"})),
            "POST {path}"
        );
        let preflight = send(&app, "OPTIONS", path, None).await;
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT, "OPTIONS {path}");
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET,POST,PUT,PATCH,DELETE,OPTIONS"
        );
        assert_eq!(preflight.extensions().get::<octipus_api::RouteKind>(), None);
    }
    drop(pg);
}

async fn send(app: &Router, method: &str, path: &str, token: Option<&str>) -> Response {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
#[ignore = "readiness latency benchmark; run explicitly"]
async fn readiness_benchmark() {
    const SAMPLES: usize = 100;
    let (pg, _, pool) = common::start_pg().await;
    let app = health_app(pool);
    assert_eq!(
        get(&app, "/api/health/ready", None).await,
        (StatusCode::OK, json!({"ready": true}))
    );

    let mut samples = [std::time::Duration::ZERO; SAMPLES];
    for sample in &mut samples {
        let start = std::time::Instant::now();
        let (status, body) = get(&app, "/api/health/ready", None).await;
        *sample = start.elapsed();
        assert_eq!((status, body), (StatusCode::OK, json!({"ready": true})));
    }
    samples.sort_unstable();
    println!(
        "{SAMPLES} in-process readiness requests: median {:?}, p95 {:?}",
        samples[49], samples[94]
    );
    drop(pg);
}

async fn assert_feature_models(app: &Router, expected: &[(&str, &str)]) {
    let (status, body) = get(app, "/api/health/features", Some(ADMIN_TOKEN)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["features"].as_array().unwrap();
    for (key, model) in expected {
        let row = rows.iter().find(|row| row["key"] == *key).unwrap();
        assert_eq!(row["configured"], true, "{row}");
        assert_eq!(row["model"], *model, "{row}");
        assert!(row.get("hint").is_none(), "{row}");
    }
}

#[tokio::test]
async fn lost_database_fails_readiness_but_keeps_liveness() {
    let (pg, _, pool) = common::start_pg().await;
    let warm_app = health_app(pool.clone());
    assert_eq!(
        get(&warm_app, "/api/health/ready", None).await,
        (StatusCode::OK, json!({"ready": true}))
    );
    pool.close().await;
    for app in [warm_app, health_app(pool)] {
        assert_unhealthy_probes(&app).await;
    }
    drop(pg);
}

async fn assert_unhealthy_probes(app: &Router) {
    let ready = request(app, "/api/health/ready", None).await;
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        ready.headers()[header::CONTENT_TYPE],
        "text/plain;charset=UTF-8"
    );
    let body = to_bytes(ready.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"ready": false, "database": false, "storage": false})
    );
    assert_eq!(
        get(app, "/api/health/live", None).await,
        (StatusCode::OK, json!({"live": true}))
    );
    for service in ["database", "storage"] {
        assert_eq!(
            get(app, &format!("/api/health/{service}"), None).await,
            (
                StatusCode::OK,
                json!({"service": service, "status": "unhealthy"})
            )
        );
    }
}

async fn request_on(app: &Router, host: &str, path: &str, token: Option<&str>) -> Response {
    let mut req = Request::builder().uri(path).header(header::HOST, host);
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    app.clone().oneshot(req).await.unwrap()
}

async fn json_of(res: Response) -> (StatusCode, Value) {
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn env(vars: &[(&str, &str)]) -> Env {
    vars.iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// The extension connects to this front's socket even with an artifact host
/// configured, and the health route reports that connection; the socket is
/// refused on the artifact host itself.
#[tokio::test]
async fn bridge_health_reports_the_connected_extension() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    let (pg, _, pool) = common::start_pg().await;
    seed_session(&pool, MEMBER, MEMBER_TOKEN, false).await;
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('artifacts.host', 'art.example', 'string', 'test')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(
                pool,
                env(&[
                    ("MASTER_KEY", "bridge-master-key"),
                    ("PUBLIC_URL", "https://app.example"),
                ]),
            )),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn({
        let app = app.clone();
        async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        }
    });
    let bridge = |host: Option<&str>| {
        let mut req = format!("ws://{addr}/ws/browser-bridge?token=bridge-master-key")
            .into_client_request()
            .unwrap();
        if let Some(host) = host {
            req.headers_mut()
                .insert(header::HOST, host.parse().unwrap());
        }
        tokio_tungstenite::connect_async(req)
    };

    let err = bridge(Some("art.example")).await.unwrap_err();
    assert!(
        matches!(err, tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status() == 404),
        "{err:?}"
    );

    let health = || async {
        json_of(
            request_on(
                &app,
                "app.example",
                "/api/health/browser-bridge",
                Some(MEMBER_TOKEN),
            )
            .await,
        )
        .await
    };
    assert_eq!(
        health().await,
        (StatusCode::OK, json!({"connected": false}))
    );
    let (mut ws, _) = bridge(None).await.unwrap();
    let wait = std::time::Duration::from_secs(5);
    let ready = tokio::time::timeout(wait, ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(ready.into_text().unwrap().as_str(), r#"{"type":"ready"}"#);
    ws.send(Message::text(r#"{"type":"connect"}"#))
        .await
        .unwrap();
    let connected = tokio::time::timeout(wait, ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        connected.into_text().unwrap().as_str(),
        r#"{"type":"connected"}"#
    );
    assert_eq!(health().await, (StatusCode::OK, json!({"connected": true})));

    ws.close(None).await.unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while health().await.1["connected"] == true {
        assert!(
            tokio::time::Instant::now() < deadline,
            "bridge stayed connected"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    server.abort();
    drop(pg);
}

/// A database that accepts connections and never answers: liveness answers
/// at once, readiness and the service probes within their bound.
#[tokio::test]
async fn stalled_database_bounds_the_probes() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let held = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            open.push(socket);
        }
    });
    let pool = PgPool::connect_lazy(&format!("postgres://u:p@127.0.0.1:{port}/db")).unwrap();
    let app = health_app(pool);
    let within = |secs: u64, path: &'static str| {
        let app = app.clone();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(secs), async {
                json_of(request(&app, path, None).await).await
            })
            .await
            .unwrap_or_else(|_| panic!("{path} not answered within {secs} s"))
        }
    };
    assert_eq!(
        within(1, "/api/health/live").await,
        (StatusCode::OK, json!({"live": true}))
    );
    assert_eq!(within(1, "/api/health").await.0, StatusCode::OK);
    assert_eq!(
        within(6, "/api/health/ready").await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ready": false, "database": false, "storage": false})
        )
    );
    for service in ["/api/health/database", "/api/health/storage"] {
        assert_eq!(within(6, service).await.1["status"], "unhealthy");
    }
    held.abort();
}

/// Before any settings snapshot, the probes answer on the app's host and the
/// artifact host stays closed to them.
#[tokio::test]
async fn cold_settings_outage_keeps_the_artifact_host_closed() {
    let (pg, _, pool) = common::start_pg().await;
    pool.close().await;
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(
                pool,
                env(&[
                    ("ARTIFACTS_HOST", "art.example"),
                    ("PUBLIC_URL", "https://app.example"),
                ]),
            )),
    ));
    for path in ["/api/health", "/api/health/live", "/api/health/ready"] {
        assert_eq!(
            json_of(request_on(&app, "art.example", path, None).await).await,
            (StatusCode::NOT_FOUND, json!({"error": "Not found"})),
            "{path}"
        );
    }
    assert_eq!(
        json_of(request_on(&app, "app.example", "/api/health/live", None).await).await,
        (StatusCode::OK, json!({"live": true}))
    );
    let ready = request_on(&app, "app.example", "/api/health/ready", None).await;
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(pg);
}

async fn preflight_on(app: &Router, host: &str, path: &str, origin: &str) -> Response {
    let mut req = Request::builder()
        .method("OPTIONS")
        .uri(path)
        .header(header::HOST, host)
        .header(header::ORIGIN, origin)
        .header(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "x-octipus-workspace",
        )
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    app.clone().oneshot(req).await.unwrap()
}

/// Node's preflight answer with the configured CORS policy: the listed
/// origin is echoed with credentials, another origin gets no allow-origin.
async fn assert_preflight(app: &Router, host: &str, path: &str) {
    let res = preflight_on(app, host, path, "https://ui.example").await;
    let what = format!("OPTIONS {host}{path}");
    assert_eq!(res.status(), StatusCode::NO_CONTENT, "{what}");
    assert_eq!(
        res.extensions().get::<octipus_api::RouteKind>(),
        None,
        "{what} reached Node"
    );
    let h = res.headers();
    assert_eq!(
        h[header::ACCESS_CONTROL_ALLOW_METHODS],
        "GET,POST,PUT,PATCH,DELETE,OPTIONS"
    );
    assert_eq!(
        h[header::ACCESS_CONTROL_ALLOW_HEADERS],
        "x-octipus-workspace"
    );
    assert_eq!(h[header::ACCESS_CONTROL_MAX_AGE], "86400");
    assert_eq!(
        h[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://ui.example",
        "{what}"
    );
    assert_eq!(h[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
    assert_eq!(h[header::VARY], "Origin");
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let other = preflight_on(app, host, path, "https://evil.example").await;
    assert_eq!(other.status(), StatusCode::NO_CONTENT, "{what}");
    assert!(
        other
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "{what}"
    );
}

const PREFLIGHT_PATHS: [&str; 4] = [
    "/api/health/live",
    "/api/health/channels/",
    "/api/metrics",
    "/api/notes",
];

/// A preflight answers in Rust in every front state, ahead of everything
/// that can still refuse or hand over a request: no database, settings not
/// loaded, an artifact host configured (which keeps its 404).
#[tokio::test]
async fn preflights_answer_without_database_or_settings() {
    let vars = [
        ("CORS_ORIGINS", "https://ui.example"),
        ("ARTIFACTS_HOST", "art.example"),
        ("PUBLIC_URL", "https://app.example"),
    ];
    let bare = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_env(env(&vars)),
    ));
    let pool = PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").unwrap();
    pool.close().await;
    let cold = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool, env(&vars))),
    ));
    for app in [&bare, &cold] {
        for path in PREFLIGHT_PATHS {
            assert_preflight(app, "app.example", path).await;
            let res = preflight_on(app, "art.example", path, "https://ui.example").await;
            assert_eq!(res.extensions().get::<octipus_api::RouteKind>(), None);
            assert_eq!(
                json_of(res).await,
                (StatusCode::NOT_FOUND, json!({"error": "Not found"})),
                "OPTIONS art.example{path}"
            );
        }
    }
}

/// A user without a default workspace: Rust creates it like
/// `ensureDefaultWorkspace` (slug `default`, files under `default`) or
/// promotes their `default`-slug workspace, instead of handing to Node.
#[tokio::test]
async fn missing_default_workspace_is_created_natively() {
    let (pg, _, pool) = common::start_pg().await;
    seed_session(&pool, ADMIN, ADMIN_TOKEN, true).await;
    seed_session(&pool, MEMBER, MEMBER_TOKEN, false).await;
    sqlx::query("DELETE FROM workspaces WHERE user_id = $1::uuid")
        .bind(ADMIN)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE workspaces SET is_default = false WHERE user_id = $1::uuid")
        .bind(MEMBER)
        .execute(&pool)
        .await
        .unwrap();
    let app = health_app(pool.clone());
    for token in [ADMIN_TOKEN, MEMBER_TOKEN] {
        let res = request(&app, "/api/health/time", Some(token)).await;
        assert_eq!(
            res.extensions().get::<octipus_api::RouteKind>(),
            None,
            "{token}"
        );
        assert_eq!(res.status(), StatusCode::OK, "{token}");
        // A second request reuses the row.
        assert_eq!(
            request(&app, "/api/health/time", Some(token))
                .await
                .status(),
            StatusCode::OK
        );
    }
    let rows: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT user_id::text, slug, files_dir, is_default FROM workspaces ORDER BY user_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let want = |u: &str| {
        (
            u.to_owned(),
            "default".to_owned(),
            "default".to_owned(),
            true,
        )
    };
    assert_eq!(rows, [want(ADMIN), want(MEMBER)]);
    let name: String = sqlx::query_scalar("SELECT name FROM workspaces WHERE user_id = $1::uuid")
        .bind(ADMIN)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "Default");
    drop(pg);
}
