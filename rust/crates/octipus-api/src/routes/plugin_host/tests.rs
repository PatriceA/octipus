#![allow(clippy::unwrap_used, clippy::expect_used)] // tests: a panic fails the test

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use octipus_core::config::Env;
use octipus_tools::egress_proxy::{EgressKey, HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use super::*;
use crate::pipeline::{ClientAddr, Native};

pub(super) fn grant(plugin: &str, user: &str, scopes: &[&str]) -> HostGrant {
    HostGrant {
        plugin: plugin.into(),
        user_id: user.into(),
        workspace_id: None,
        session_id: None,
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        max_protection: 1,
        data_approval: None,
        tool: "t".into(),
        effect: "write".into(),
        expires_at: 0,
        model_cli_tools: false,
        read_level: AtomicU8::new(1),
        mail_sent: AtomicBool::new(false),
    }
}

#[test]
fn tokens_are_bound_to_their_plugin_and_expire() {
    let now = 1_000_000;
    let (token, exp) = mint_host_token(grant("pa", "u", &[]), MAX_TOKEN_TTL_MS, now).unwrap();
    assert!(token.starts_with("ocph_") && token.len() == 5 + 43);
    assert_eq!(exp, now + 30_000);
    assert!(verify_host_token(&token, "pa", now + 29_999).is_some());
    assert!(
        verify_host_token(&token, "pb", now).is_none(),
        "bound to its plugin"
    );
    assert!(verify_host_token("ocph_nope", "pa", now).is_none());
    assert!(verify_host_token(&token.replace("ocph_", "ocpx_"), "pa", now).is_none());
    assert!(
        verify_host_token(&token, "pa", now + 30_000).is_none(),
        "expired"
    );
    assert!(
        verify_host_token(&token, "pa", now).is_none(),
        "an expired token is dropped"
    );

    let (t1, _) = mint_host_token(grant("pc", "u", &[]), 1000, now).unwrap();
    let (t2, _) = mint_host_token(grant("pd", "u", &[]), 1000, now).unwrap();
    revoke_plugin_tokens("pc");
    assert!(verify_host_token(&t1, "pc", now).is_none());
    assert!(verify_host_token(&t2, "pd", now).is_some());
    drop(HostTokenRelease(Some(t2.clone())));
    assert!(
        verify_host_token(&t2, "pd", now).is_none(),
        "release revokes"
    );
}

#[test]
fn runs_are_tracked_and_stopped_with_their_plugin() {
    let stopped = Arc::new(AtomicBool::new(false));
    let s = Arc::clone(&stopped);
    track_plugin_run(
        "job-1",
        LiveRun {
            plugin: "pr".into(),
            session_id: "sess-r".into(),
            stop: Box::new(move |_| s.store(true, std::sync::atomic::Ordering::SeqCst)),
        },
    );
    assert!(is_plugin_run_session(Some("sess-r")));
    assert!(!is_plugin_run_session(Some("other")));
    revoke_plugin_tokens("pr");
    assert!(stopped.load(std::sync::atomic::Ordering::SeqCst));
    untrack_plugin_run("job-1");
    assert!(!stop_plugin_run("job-1", "x"));
}

#[test]
fn grantable_scopes_follow_the_tool_effect() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    let declared = s(&["notes:read", "notes:write", "mail:send", "store:read"]);
    let approved = s(&["notes:read", "notes:write", "mail:send"]);
    assert_eq!(
        grantable_scopes(&declared, &approved, "read"),
        s(&["notes:read"])
    );
    assert_eq!(
        grantable_scopes(&declared, &approved, "write"),
        s(&["notes:read", "notes:write"])
    );
    assert_eq!(
        grantable_scopes(&declared, &approved, "external"),
        s(&["notes:read", "notes:write", "mail:send"])
    );
    assert_eq!(
        scope_tool_action("documents:write"),
        Some(("documents", "export_document"))
    );
    assert_eq!(scope_tool_action("notify"), None);
}

#[test]
fn approval_stamp_matches_node() {
    // protectionApprovalStamp of this approval, computed with Node 24.
    let a = json!({"contentHash": "sha256:00", "level": 2, "connections": [
        {"id": "b", "origin": "https://b.x", "pathPrefix": "/"},
        {"id": "a", "origin": "https://a.x", "pathPrefix": "/v1/"}],
        "approvedBy": "u", "approvedAt": "2026-01-01T00:00:00.000Z"});
    assert_eq!(
        approval_stamp(Some(&a)).unwrap(),
        sha256_hex(
            r#"["sha256:00",2,[["a","https://a.x","/v1/"],["b","https://b.x","/"]],"u","2026-01-01T00:00:00.000Z"]"#
        )
    );
    assert_eq!(approval_stamp(None), None);
}

pub(super) fn app(pool: PgPool) -> Router {
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool, Env::new()));
    mount()
        .into_iter()
        .fold(Router::new(), |r, (route, h)| {
            r.route(axum_path(route.path), h)
        })
        .with_state(Arc::new(state))
}

/// The contract's `{*}` as axum writes a named catch-all.
pub(super) fn axum_path(p: &str) -> &str {
    if p.ends_with("{*}") {
        Box::leak(p.replace("{*}", "{*key}").into_boxed_str())
    } else {
        p
    }
}

fn dead_pool() -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(10))
        .connect_lazy("postgres://x@127.0.0.1:1/x")
        .unwrap()
}

pub(super) async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<&Value>,
    headers: &[(&str, &str)],
    ip: &str,
) -> (StatusCode, Value, Option<String>) {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    req.extensions_mut().insert(ClientAddr(Some(ip.to_owned())));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let retry = res
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        retry,
    )
}

#[tokio::test]
async fn the_contract_paths_are_all_35_and_mount() {
    let routes = mount();
    assert_eq!(routes.len(), 35);
    assert!(routes.iter().all(|(r, _)| r.group == Some("plugin-host")));
    let _ = app(dead_pool());
}

/// Rows 175–209 of conformance/baseline/57-plugins-recording.json: an
/// unauthenticated request validates first (422) or is refused (401).
#[tokio::test]
async fn unauthenticated_requests_answer_as_recorded() {
    let rec: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../conformance/baseline/57-plugins-recording.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let app = app(dead_pool());
    let rows: Vec<&Value> = rec["http"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["path"].as_str().unwrap().starts_with("/api/plugin-host/"))
        .collect();
    assert_eq!(rows.len(), 35);
    for (i, r) in rows.into_iter().enumerate() {
        let ip = format!("10.9.0.{i}");
        let path = r["path"]
            .as_str()
            .unwrap()
            .replace("<uuid:1>", "6f1c2a4e-0000-4000-8000-000000000001");
        let body = Some(&r["request"]).filter(|b| !b.is_null());
        let (status, got, _) =
            send(&app, r["method"].as_str().unwrap(), &path, body, &[], &ip).await;
        assert_eq!(
            u64::from(status.as_u16()),
            r["status"].as_u64().unwrap(),
            "{path}"
        );
        assert_eq!(got, r["response"], "{path}");
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one router, every refusal in order
async fn authorize_refuses_bad_tokens_rate_limits_and_missing_scopes() {
    let app = app(dead_pool());
    let key = EgressKey::register("demo-plugin");
    let stamp = [
        (HOST_API_EGRESS_HEADER, "demo-plugin"),
        (HOST_API_EGRESS_KEY_HEADER, key.key()),
    ];
    // A wrong stamp key is not the proxy.
    let (s, b, _) = send(
        &app,
        "GET",
        "/api/plugin-host/whoami",
        None,
        &[
            (HOST_API_EGRESS_HEADER, "demo-plugin"),
            (HOST_API_EGRESS_KEY_HEADER, "nope"),
        ],
        "10.9.1.1",
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("not_via_proxy"))
    );
    let (s, b, _) = send(
        &app,
        "GET",
        "/api/plugin-host/whoami",
        None,
        &stamp,
        "10.9.1.1",
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(
        b,
        json!({"error": "A valid host API token for this package is required", "code": "invalid_token"})
    );
    // Another package's token.
    let (other, _) =
        mint_host_token(grant("other-plugin", "u", &["notify"]), 30_000, now_ms()).unwrap();
    let bearer = format!("Bearer {other}");
    let mut h = stamp.to_vec();
    h.push(("authorization", &bearer));
    let (s, b, _) = send(&app, "GET", "/api/plugin-host/whoami", None, &h, "10.9.1.1").await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("invalid_token"))
    );
    // 20 refusals in a burst per address, then 429 with retry-after.
    for _ in 0..17 {
        send(
            &app,
            "GET",
            "/api/plugin-host/whoami",
            None,
            &stamp,
            "10.9.1.1",
        )
        .await;
    }
    let (s, b, retry) = send(
        &app,
        "GET",
        "/api/plugin-host/whoami",
        None,
        &stamp,
        "10.9.1.1",
    )
    .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        b,
        json!({"error": "Too many refused host API requests", "code": "rate_limited"})
    );
    assert_eq!(retry.as_deref(), Some("1"));

    // A live token without the endpoint's scope.
    let (token, _) =
        mint_host_token(grant("demo-plugin", "u", &["notes:read"]), 30_000, now_ms()).unwrap();
    let bearer = format!("Bearer {token}");
    let mut h = stamp.to_vec();
    h.push(("authorization", &bearer));
    let notify = json!({"title": "hi"});
    let (s, b, _) = send(
        &app,
        "POST",
        "/api/plugin-host/notify",
        Some(&notify),
        &h,
        "10.9.2.1",
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(
        b,
        json!({"error": "This call's token does not carry the scope notify", "code": "scope_missing"})
    );
    // 60 requests per package and user in a burst (10 a second after), then 429.
    let mut sent = 1;
    let (s, b, retry) = loop {
        let out = send(
            &app,
            "POST",
            "/api/plugin-host/notify",
            Some(&notify),
            &h,
            "10.9.2.1",
        )
        .await;
        sent += 1;
        if out.0 != StatusCode::FORBIDDEN || sent > 200 {
            break out;
        }
    };
    assert!(sent > 60, "{sent}");
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited"))
    );
    assert_eq!(b["error"], "Too many host API requests");
    assert!(retry.is_some());
}

// ── Against Postgres ─────────────────────────────────────────────────────

pub(super) const USER: &str = "7a000000-0000-4000-8000-000000000001";
pub(super) const WS: &str = "7b000000-0000-4000-8000-000000000001";

/// A throwaway Postgres (label `octipus-rust-test=1`), removed on drop.
pub(super) struct Pg(String);

impl Drop for Pg {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", "-v", &self.0])
            .output();
    }
}

fn docker(args: &[&str]) -> String {
    let out = std::process::Command::new("docker")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

async fn start_pg() -> (Pg, PgPool) {
    start_pg_as("plugin-host").await
}

/// A throwaway Postgres named after `tag` and this process.
pub(super) async fn start_pg_as(tag: &str) -> (Pg, PgPool) {
    let name = format!("octipus-rust-db-test-{tag}-{}", std::process::id());
    let lane = std::env::var("OCTIPUS_LANE_ID").map_or_else(
        |_| "octipus-rust-test=1".to_owned(),
        |l| format!("octipus.lane={l}"),
    );
    docker(&[
        "run",
        "-d",
        "--name",
        &name,
        "--label",
        "octipus-rust-test=1",
        "--label",
        &lane,
        "-e",
        "POSTGRES_PASSWORD=pw",
        "-e",
        "POSTGRES_DB=octipus",
        "-p",
        "127.0.0.1::5432",
        "pgvector/pgvector:pg18",
    ]);
    let pg = Pg(name);
    let port = docker(&["port", &pg.0, "5432/tcp"]);
    let port = port
        .lines()
        .next()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .to_owned();
    let url = format!("postgres://postgres:pw@127.0.0.1:{port}/octipus");
    let deadline = std::time::Instant::now() + std::time::Duration::from_mins(3);
    let pool = loop {
        if let Ok(pool) = PgPool::connect(&url).await
            && sqlx::query("SELECT 1").execute(&pool).await.is_ok()
        {
            break pool;
        }
        assert!(std::time::Instant::now() < deadline, "Postgres not ready");
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    };
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../octipus-db/migrations");
    let migrations = octipus_db::read_migrations(&dir).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    (pg, pool)
}

pub(super) async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{USER}', 'hostuser', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS}', '{USER}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO plugin_packages (name, version, manifest, enabled, settings)
           VALUES ('host-demo', '1.0.0', '{{\"name\":\"host-demo\",\"store\":{{\"quotaBytes\":4096}}}}', true, '{{}}');"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// Success paths of each native family, and the refusals that need the database.
#[tokio::test]
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // one container, every family
async fn native_families_against_postgres() {
    let (_pg, pool) = start_pg().await;
    seed(&pool).await;
    let app = app(pool.clone());
    let key = EgressKey::register("host-demo");
    let all = [
        "notes:read",
        "notes:write",
        "notify",
        "store:read",
        "store:write",
    ];
    let mut g = grant("host-demo", USER, &all);
    g.max_protection = 2;
    let (token, _) = mint_host_token(g, 30_000, now_ms()).unwrap();
    let bearer = format!("Bearer {token}");
    let h = [
        (HOST_API_EGRESS_HEADER, "host-demo"),
        (HOST_API_EGRESS_KEY_HEADER, key.key()),
        ("authorization", bearer.as_str()),
    ];
    let call = |m: &'static str, p: &'static str, b: Option<Value>| {
        let app = app.clone();
        let h = h.to_vec();
        async move { send(&app, m, p, b.as_ref(), &h, "10.9.3.1").await }
    };

    let (s, b, _) = call("GET", "/api/plugin-host/whoami", None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["plugin"], "host-demo");
    assert_eq!(b["workspace"], "personal");

    let (s, b, _) = call(
        "POST",
        "/api/plugin-host/notes",
        Some(json!({"title": "From plugin", "body": "hello", "tags": ["x"]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["id"].is_string() && b["slug"].is_string());
    let (s, b, _) = call(
        "POST",
        "/api/plugin-host/notes",
        Some(json!({"title": "From plugin"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::CONFLICT,
            json!({"error": "A note with this title already exists", "code": "exists"})
        )
    );
    let (s, b, _) = call("GET", "/api/plugin-host/notes?tag=x", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["notes"][0]["title"], "From plugin");
    assert_eq!(b["notes"][0]["kind"], "note");

    let (s, b, _) = call(
        "POST",
        "/api/plugin-host/notify",
        Some(json!({"title": "Done"})),
    )
    .await;
    assert_eq!((s, b), (StatusCode::OK, json!({"ok": true})));
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notifications WHERE type = 'plugin' AND workspace_id = $1::uuid",
    )
    .bind(WS)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1);

    let (s, b, _) = call(
        "PUT",
        "/api/plugin-host/store/a/b",
        Some(json!({"value": {"n": 1}})),
    )
    .await;
    assert_eq!((s, b), (StatusCode::OK, json!({"version": 1})));
    let (s, b, _) = call(
        "PUT",
        "/api/plugin-host/store/a/b",
        Some(json!({"value": 2, "ifVersion": 0})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(b["current"], 1);
    let (s, b, _) = call("GET", "/api/plugin-host/store/a/b", None).await;
    assert_eq!(
        (s, b),
        (StatusCode::OK, json!({"value": {"n": 1}, "version": 1}))
    );
    let (s, b, _) = call("GET", "/api/plugin-host/store?prefix=a/", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["keys"][0]["key"], "a/b");
    assert_eq!(b["truncated"], false);
    let (s, b, _) = call(
        "PUT",
        "/api/plugin-host/store/big",
        Some(json!({"value": "x".repeat(5000)})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, Some("quota"))
    );
    let (s, b, _) = call("DELETE", "/api/plugin-host/store/a/b", None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"deleted": true})));
    let (s, b, _) = call("GET", "/api/plugin-host/store/a/b", None).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({"error": "No such key", "code": "not_found"})
        )
    );
    let usage: (i64, i32) = sqlx::query_as(
        "SELECT bytes, entries FROM plugin_store_usage WHERE package_name = 'host-demo'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(usage, (0, 0));

    // A web read the SSRF guard refuses: 422, nothing about the address.
    let mut g = grant("host-demo", USER, &["tasks:read", "web:read"]);
    g.workspace_id = Some(WS.into());
    let (t2, _) = mint_host_token(g, 30_000, now_ms()).unwrap();
    let b2 = format!("Bearer {t2}");
    let h2 = [
        (HOST_API_EGRESS_HEADER, "host-demo"),
        (HOST_API_EGRESS_KEY_HEADER, key.key()),
        ("authorization", b2.as_str()),
    ];
    let (s, b, _) = send(
        &app,
        "POST",
        "/api/plugin-host/web/read",
        Some(&json!({"url": "http://10.0.0.1/"})),
        &h2,
        "10.9.3.1",
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "This address may not be fetched", "code": "blocked"})
        )
    );

    // Reading above level 1 refuses note writes (launderingRefusal).
    record_read_level(&pool, "host-demo", USER, 2)
        .await
        .unwrap();
    let (s, b, _) = call(
        "POST",
        "/api/plugin-host/notes",
        Some(json!({"title": "Leak"})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("read_level"))
    );

    // A changed data approval invalidates live tokens.
    sqlx::query("INSERT INTO kv_store (key, value) VALUES ('plugin-protection:host-demo', $1)")
        .bind(json!({"contentHash": "sha256:00", "level": 2, "connections": [], "approvedBy": "a", "approvedAt": "b"}).to_string())
        .execute(&pool).await.unwrap();
    let (s, b, _) = call("GET", "/api/plugin-host/whoami", None).await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("data_approval_changed"))
    );

    // A deactivated user: principal_gone.
    sqlx::query("UPDATE users SET is_active = false WHERE id = $1::uuid")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    let (s, b, _) = send(&app, "GET", "/api/plugin-host/tasks", None, &h2, "10.9.3.1").await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("principal_gone"))
    );

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE resource_type = 'plugin_host' AND resource_id = 'host-demo'")
        .fetch_one(&pool).await.unwrap();
    assert!(rows >= 8, "{rows} audit rows");
}

#[test]
fn axum_rejects_an_unnamed_catch_all() {
    let r = std::panic::catch_unwind(|| {
        Router::<()>::new().route("/a/{*}", axum::routing::get(|| async {}))
    });
    assert!(
        r.is_err(),
        "axum accepts {{*}}: the parent may mount the contract path as is"
    );
}

/// A provider stub for the calendar family: Google lists one event and
/// creates `new-1`; Graph lists nothing.
async fn calendar_stub() -> String {
    use axum::routing::get;
    let app = Router::new()
        .route(
            "/google/calendars/primary/events",
            get(|| async {
                axum::Json(json!({"items": [{"id": "g1", "summary": "Standup",
                    "start": {"dateTime": "2026-12-17T09:00:00Z"}, "end": {"dateTime": "2026-12-17T09:15:00Z"}}]}))
            })
            .post(|| async { axum::Json(json!({"id": "new-1"})) }),
        )
        .route("/graph/me/calendarView", get(|| async { axum::Json(json!({"value": []})) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Mail, calendar, agent runs and collector against Postgres: one success and
/// the refusals per family.
#[tokio::test]
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // one container, four families
async fn mail_calendar_agent_collector_against_postgres() {
    let (_pg, pool) = start_pg().await;
    seed(&pool).await;
    let key = EgressKey::register("host-demo");
    let scopes = [
        "mail:read",
        "mail:draft",
        "calendar:read",
        "calendar:write",
        "agent:run",
        "repos:collect",
    ];
    let mut g = grant("host-demo", USER, &scopes);
    g.max_protection = 2;
    let (token, _) = mint_host_token(g, 30_000, now_ms()).unwrap();
    let bearer = format!("Bearer {token}");
    let h = [
        (HOST_API_EGRESS_HEADER, "host-demo"),
        (HOST_API_EGRESS_KEY_HEADER, key.key()),
        ("authorization", bearer.as_str()),
    ];
    let call = |app: &Router, m: &'static str, p: String, b: Option<Value>| {
        let (app, h) = (app.clone(), h.to_vec());
        async move { send(&app, m, &p, b.as_ref(), &h, "10.9.4.1").await }
    };

    // Modules off: the refusals Node gives before any provider or row.
    let off = app(pool.clone());
    let (s, b, _) = call(&off, "GET", "/api/plugin-host/mail/messages".into(), None).await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("module_off")),
        "{b}"
    );
    let q = "/api/plugin-host/calendar/events?from=2026-12-17T00:00:00Z&to=2026-12-18T00:00:00Z";
    let (s, b, _) = call(&off, "GET", q.into(), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");

    // Turn the modules on, configure an environment, the collector and an account.
    let repo_root = std::env::temp_dir().join(format!("octipus-collector-{}", std::process::id()));
    let repo = repo_root.join("demo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@x",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "DEV-1: one",
    ]);
    git(&[
        "remote",
        "add",
        "origin",
        "git@gitlab.example:group/demo.git",
    ]);
    let root = std::fs::canonicalize(&repo_root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let envs =
        json!([{"id": "env1", "name": "Host", "userId": USER, "backend": "host", "roots": [root]}]);
    let account = "7c000000-0000-4000-8000-000000000001";
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES
           ('modules.enabled', '[\"mail\",\"inbox\"]', 'json', 'modules'),
           ('plugins.calendarProtectionLevel', '2', 'number', 'plugins'),
           ('security.executionEnvironments', $1, 'json', 'security')",
    )
    .bind(envs.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE plugin_packages SET settings = $1::jsonb WHERE name = 'host-demo'")
        .bind(json!({"collector_roots": root, "collector_protection_level": "2", "collector_connections": "gitlab, jira"}).to_string())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO mail_accounts (id, user_id, label, address, protocol, incoming, default_protection_level)
           VALUES ($1::uuid, $2::uuid, 'Work', 'me@example.org', 'imap',
             '{"host": "127.0.0.1", "port": 1, "security": "none", "username": "me"}', 1)"#,
    )
    .bind(account)
    .bind(USER)
    .execute(&pool)
    .await
    .unwrap();
    let app = app(pool.clone());

    // ── Mail: a draft of the package, listed, updated; a foreign draft is refused.
    let (s, b, _) = call(&app, "POST", "/api/plugin-host/mail/drafts".into(),
        Some(json!({"source": "mail", "accountId": account, "to": "x@example.org", "subject": "Hi", "body": "Hello"}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let draft = b["id"].as_str().unwrap().to_owned();
    let (s, b, _) = call(
        &app,
        "GET",
        "/api/plugin-host/mail/messages?status=draft".into(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["messages"][0]["subject"], "Hi");
    let (s, b, _) = call(
        &app,
        "PUT",
        format!("/api/plugin-host/mail/drafts/{draft}"),
        Some(json!({"subject": "Hi again"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let foreign: String = sqlx::query_scalar(
        r#"INSERT INTO mail_messages (account_id, user_id, status, from_address, to_addresses, cc_addresses, subject, date)
           VALUES ($1::uuid, $2::uuid, 'draft', '{"address": "me@example.org"}', '[]', '[]', 'Mine', now()) RETURNING id::text"#,
    )
    .bind(account)
    .bind(USER)
    .fetch_one(&pool)
    .await
    .unwrap();
    let (s, b, _) = call(
        &app,
        "PUT",
        format!("/api/plugin-host/mail/drafts/{foreign}"),
        Some(json!({"subject": "x"})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_created_by_plugin")),
        "{b}"
    );

    // ── Calendar against the provider stub.
    *calendar::TEST_PROVIDER.lock().unwrap() = Some((calendar_stub().await, "tok".into()));
    let (s, b, _) = call(&app, "GET", q.into(), None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["events"][0]["title"], "Standup");
    let (s, b, _) = call(
        &app,
        "GET",
        "/api/plugin-host/calendar/events?from=2026-12-18&to=2026-12-17".into(),
        None,
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid")),
        "{b}"
    );
    let event = json!({"provider": "google", "title": "Review", "start": "2026-12-17T10:00:00Z", "end": "2026-12-17T11:00:00Z", "allDay": false});
    let (s, b, _) = call(
        &app,
        "POST",
        "/api/plugin-host/calendar/events".into(),
        Some(event.clone()),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b, _) = call(
        &app,
        "PUT",
        "/api/plugin-host/calendar/events/g1".into(),
        Some(event),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_created_by_plugin")),
        "{b}"
    );

    // ── Agent runs: an unknown role; a finished run read back; cancel refusals.
    let (s, b, _) = call(
        &app,
        "POST",
        "/api/plugin-host/agent/runs".into(),
        Some(json!({"prompt": "p", "role": "nope"})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("role")),
        "{b}"
    );
    let job = |kind: &'static str, status: &'static str, result: Value| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "INSERT INTO background_jobs (kind, user_id, title, status, payload, result)
                   VALUES ($1, $2::uuid, 'T', $3, $4::jsonb, $5::jsonb) RETURNING id::text",
            )
            .bind(kind)
            .bind(USER)
            .bind(status)
            .bind(json!({"plugin": "host-demo", "role": "research", "workspaceId": WS}).to_string())
            .bind((!result.is_null()).then(|| result.to_string()))
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let done = job(
        "agent",
        "done",
        json!({"output": "answer", "protectionLevel": 1, "tokens": 7}),
    )
    .await;
    let (s, b, _) = call(
        &app,
        "GET",
        format!("/api/plugin-host/agent/runs/{done}"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (
            b["status"].as_str(),
            b["output"].as_str(),
            b["tokens"].as_i64()
        ),
        (Some("done"), Some("answer"), Some(7))
    );
    let (s, b, _) = call(
        &app,
        "DELETE",
        format!("/api/plugin-host/agent/runs/{done}"),
        None,
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::CONFLICT, Some("not_running")),
        "{b}"
    );
    let (s, b, _) = call(
        &app,
        "GET",
        "/api/plugin-host/agent/runs/00000000-0000-4000-8000-000000000000".into(),
        None,
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found")),
        "{b}"
    );

    // ── Collector: options, the picker, a run read and cancelled; refusals.
    let (s, b, _) = call(
        &app,
        "GET",
        "/api/plugin-host/collector/environments".into(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // Node concatenates both directions of the intersection: an equal root twice.
    assert_eq!(
        b,
        json!({"environments": [{"id": "env1", "name": "Host", "roots": [root, root]}], "connections": ["gitlab", "jira"]})
    );
    let picker = |extra: &str| {
        format!("/api/plugin-host/collector/repositories?environmentId=env1&root={root}{extra}")
    };
    let (s, b, _) = call(&app, "GET", picker(""), None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["repositories"][0]["name"], "demo");
    let (s, b, _) = call(
        &app,
        "GET",
        picker(&format!("&repository={root}/demo")),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (b["branches"].clone(), b["remotePath"].as_str()),
        (json!(["main"]), Some("/group/demo.git"))
    );
    let (s, b, _) = call(
        &app,
        "GET",
        "/api/plugin-host/collector/repositories?environmentId=env1&root=/".into(),
        None,
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("repo_not_approved")),
        "{b}"
    );
    let running = job("collector", "running", Value::Null).await;
    let (s, b, _) = call(
        &app,
        "GET",
        format!("/api/plugin-host/collector/runs/{running}"),
        None,
    )
    .await;
    assert_eq!(
        (s, b["status"].as_str(), b["evidence"].clone()),
        (StatusCode::OK, Some("running"), Value::Null),
        "{b}"
    );
    let (s, b, _) = call(
        &app,
        "DELETE",
        format!("/api/plugin-host/collector/runs/{running}"),
        None,
    )
    .await;
    assert_eq!(
        (s, b["status"].as_str()),
        (StatusCode::OK, Some("cancelled")),
        "{b}"
    );
    let err: Option<String> =
        sqlx::query_scalar("SELECT error FROM background_jobs WHERE id = $1::uuid")
            .bind(&running)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(err.as_deref(), Some("Cancelled by host-demo"));
    // KI #67: a collector run needs the evidence engine, which is not
    // native; the start fails closed and queues no job.
    let before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM background_jobs WHERE kind = 'collector'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (s, b, _) = call(
        &app,
        "POST",
        "/api/plugin-host/collector/runs".into(),
        Some(json!({"environmentId": "env1", "repositories": [], "connections": []})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "The host API request failed"})
        )
    );
    let after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM background_jobs WHERE kind = 'collector'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after, before);
    // An agent run is not a collector run.
    let (s, b, _) = call(
        &app,
        "GET",
        format!("/api/plugin-host/collector/runs/{done}"),
        None,
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found")),
        "{b}"
    );
    sqlx::query("UPDATE plugin_packages SET settings = '{}' WHERE name = 'host-demo'")
        .execute(&pool)
        .await
        .unwrap();
    let (s, b, _) = call(
        &app,
        "GET",
        "/api/plugin-host/collector/environments".into(),
        None,
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_configured")),
        "{b}"
    );
    let _ = std::fs::remove_dir_all(&repo_root);
}
