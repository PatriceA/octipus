//! The dark `artifacts` route group (3j-3b-6) against a throwaway Postgres
//! migrated with the repository's SQL migrations: the store's visibility
//! (`private` for the creator, a space viewer reads but cannot write), the
//! version chain and Node's refresh errors. Byte parity with Node is the
//! conformance scenario `artifacts-recording` (docs/handoffs/e261bee9.md).
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const WS_B: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";

fn app(pool: &PgPool, groups: &[&str]) -> Router {
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_dark_groups(groups.iter().map(|g| (*g).to_owned()).collect())
        .with_native(Native::new(pool.clone(), Env::default()));
    router(Arc::new(state))
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    space: bool,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    if space {
        req = req.header("x-octipus-workspace", SPACE);
    }
    let body = match body {
        Some(b) => {
            // A body without a length goes to Node (`hand_over` buffers only sized bodies).
            let b = b.to_string();
            req = req
                .header("content-type", "application/json")
                .header("content-length", b.len());
            Body::from(b)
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

async fn session(pool: &PgPool, token: &str, user: &str) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": "u", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(token))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
           ('{WS_B}', '{BOB}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
           ('{SPACE}', '{ALICE}', 'owner'), ('{SPACE}', '{BOB}', 'viewer');
         INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"artifacts\"]', 'json', 'modules');"
    )))
    .execute(pool)
    .await
    .unwrap();
    session(pool, "alice", ALICE).await;
    session(pool, "bob", BOB).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: create, read, write refusals, versions, refresh.
async fn dark_artifacts_follow_node_store_rules() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["artifacts"]);
    let a = "/api/artifacts";

    let (st, body) = call(
        &app,
        "POST",
        a,
        "alice",
        false,
        Some(json!({ "slug": "Bad Slug", "title": "x", "type": "html" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    let (st, _) = call(
        &app,
        "POST",
        a,
        "alice",
        false,
        Some(json!({ "slug": "x", "title": "x", "type": "chart" })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let (st, body) = call(&app, "POST", a, "alice", false, Some(json!({
        "slug": "board", "title": "Board", "type": "dashboard", "htmlTemplate": "<h1>{{title}}</h1>",
    }))).await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let board = body["artifact"]["id"].as_str().unwrap().to_owned();
    assert!(body["artifact"]["currentVersionId"].is_string());
    // Node's quirk, kept for parity: a slug clash is a 500 `create failed`.
    let (st, body) = call(
        &app,
        "POST",
        a,
        "alice",
        false,
        Some(json!({ "slug": "board", "title": "x", "type": "html" })),
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "create failed" })
        )
    );
    let (st, body) = call(
        &app,
        "POST",
        a,
        "alice",
        false,
        Some(json!({ "slug": "mine", "title": "Mine", "type": "html", "visibility": "private" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let mine = body["artifact"]["id"].as_str().unwrap().to_owned();

    let (st, body) = call(&app, "GET", a, "alice", false, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["artifacts"].as_array().unwrap().len(), 2);
    assert_eq!(
        body["artifacts"][0]["appUrl"],
        json!(format!("/artifacts/view?id={mine}"))
    );
    assert_eq!(
        body["artifacts"][1]["embedUrl"],
        json!("/__artifacts__/a/board/embed")
    );
    // Another workspace sees nothing; an unknown or malformed id is a 404.
    let (_, body) = call(&app, "GET", a, "bob", false, None).await;
    assert_eq!(body["artifacts"], json!([]));
    for id in [board.as_str(), "not-a-uuid"] {
        let (st, body) = call(&app, "GET", &format!("{a}/{id}"), "bob", false, None).await;
        assert_eq!(
            (st, body),
            (StatusCode::NOT_FOUND, json!({ "error": "not found" }))
        );
    }

    // Versions: an edit adds one, a restore another.
    let (st, body) = call(
        &app,
        "PUT",
        &format!("{a}/{board}"),
        "alice",
        false,
        Some(json!({ "allowedEmbedOrigins": ["ftp://x"] })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    let (st, _) = call(
        &app,
        "PUT",
        &format!("{a}/{board}"),
        "alice",
        false,
        Some(json!({ "css": "h1{}" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (_, body) = call(
        &app,
        "GET",
        &format!("{a}/{board}/versions"),
        "alice",
        false,
        None,
    )
    .await;
    let versions = body["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0]["htmlTemplate"], versions[1]["htmlTemplate"]);
    let first = versions[1]["id"].as_str().unwrap();
    let (st, body) = call(
        &app,
        "POST",
        &format!("{a}/{board}/versions/{first}/restore"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["artifact"]["currentVersionId"], body["versionId"]);

    // Refresh: a source without a URL fails inside the request, as in Node.
    let (st, _) = call(
        &app,
        "POST",
        &format!("{a}/{board}/data-sources"),
        "alice",
        false,
        Some(json!({ "name": "feed", "kind": "rss" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let (_, body) = call(
        &app,
        "POST",
        &format!("{a}/{board}/refresh"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(
        body,
        json!({ "refreshed": 1, "results": [{ "ok": false, "error": "rss source: missing config.url" }] })
    );
    let (_, body) = call(
        &app,
        "GET",
        &format!("{a}/{board}/data/feed"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(body, json!({ "payload": null, "capturedAt": null }));

    // A space: the owner writes, a viewer reads and is refused writes;
    // personal-agent sources and agent refresh are refused in a space.
    let (st, body) = call(
        &app,
        "POST",
        a,
        "alice",
        true,
        Some(json!({ "slug": "team-board", "title": "Team", "type": "html" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let team = body["artifact"]["id"].as_str().unwrap().to_owned();
    let (st, _) = call(&app, "GET", &format!("{a}/{team}"), "bob", true, None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, body) = call(&app, "DELETE", &format!("{a}/{team}"), "bob", true, None).await;
    assert_eq!(
        (st, body),
        (
            StatusCode::FORBIDDEN,
            json!({ "error": "Your role (viewer) cannot write in this space", "code": "forbidden_role" })
        )
    );
    let (st, body) = call(
        &app,
        "POST",
        &format!("{a}/{team}/data-sources"),
        "alice",
        true,
        Some(json!({ "name": "t", "kind": "tool" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    let (st, body) = call(
        &app,
        "PUT",
        &format!("{a}/{team}/agent-refresh"),
        "alice",
        true,
        Some(json!({ "instruction": "x" })),
    )
    .await;
    assert_eq!(
        (st, body["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("refresh_unavailable"))
    );

    // Agent refresh: the instruction first, then the interval queues a run.
    let ar = format!("{a}/{board}/agent-refresh");
    let (st, body) = call(
        &app,
        "PUT",
        &ar,
        "alice",
        false,
        Some(json!({ "intervalMinutes": 60 })),
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "set a refresh instruction first" })
        )
    );
    let (st, body) = call(
        &app,
        "PUT",
        &ar,
        "alice",
        false,
        Some(json!({ "instruction": "  Refresh  ", "intervalMinutes": 120 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        (
            body["refresh"]["instruction"].clone(),
            body["refresh"]["intervalMinutes"].clone()
        ),
        (json!("Refresh"), json!(120))
    );
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM kv_queue WHERE payload LIKE '%artifact:agent-refresh%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued, 1);
    let (st, body) = call(&app, "GET", &ar, "bob", false, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");

    // Not dark: the group stays with Node (the unreachable upstream).
    let node = app_not_dark(&pool);
    let (st, _) = call(&node, "GET", a, "alice", false, None).await;
    assert_ne!(st, StatusCode::OK);
}

fn app_not_dark(pool: &PgPool) -> Router {
    app(pool, &[])
}

async fn create_board(app: &Router, slug: &str, space: bool) -> String {
    let (status, body) = call(
        app,
        "POST",
        "/api/artifacts",
        "alice",
        space,
        Some(json!({ "slug": slug, "title": slug, "type": "html" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["artifact"]["id"].as_str().unwrap().to_owned()
}

#[test]
fn credential_template_guard_checks_nested_values_and_keys() {
    use octipus_artifacts::repository::assert_no_credential_templates;

    for data in [
        json!({ "nested": [{ "url": "${vault.secret}" }] }),
        json!({ "nested": [{ "{{ Secret :key}}": "value" }] }),
    ] {
        assert!(assert_no_credential_templates([], Some(&data)).is_err());
    }
    assert!(assert_no_credential_templates(["prefix ${vault.secret}"], None).is_err());
    for data in [
        Value::Null,
        json!({}),
        json!({ "rows": ["{{data.title}}", 0, false] }),
    ] {
        assert!(assert_no_credential_templates(["{{title}}"], Some(&data)).is_ok());
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn refresh_boundaries_are_atomic_and_schedules_are_idempotent() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["artifacts"]);
    let id = create_board(&app, "refresh-boundaries", false).await;
    let path = format!("/api/artifacts/{id}/agent-refresh");

    // JS counts UTF-16 code units: 2,000 astral characters = 4,000 units.
    for instruction in [" ".to_owned(), "x".repeat(4001), "😀".repeat(2001)] {
        let (status, _) = call(
            &app,
            "PUT",
            &path,
            "alice",
            false,
            Some(json!({ "instruction": instruction })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (_, body) = call(&app, "GET", &path, "alice", false, None).await;
    assert_eq!(body, json!({ "refresh": null }));

    for minutes in [
        json!(59),
        json!(10081),
        json!(60.5),
        json!("60"),
        json!(true),
    ] {
        let (status, _) = call(
            &app,
            "PUT",
            &path,
            "alice",
            false,
            Some(json!({ "instruction": "must not persist", "intervalMinutes": minutes })),
        )
        .await;
        assert!(status.is_client_error(), "{minutes}: {status}");
        let (_, body) = call(&app, "GET", &path, "alice", false, None).await;
        assert_eq!(body, json!({ "refresh": null }), "{minutes}");
    }

    for (index, minutes) in [60, 10080].into_iter().enumerate() {
        let (status, body) = call(
            &app,
            "PUT",
            &path,
            "alice",
            false,
            Some(json!({ "instruction": "😀".repeat(2000), "intervalMinutes": minutes })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["refresh"]["intervalMinutes"], json!(minutes));
        let schedule: (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT schedule_chain, next_run_at::text FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
        ).bind(&id).fetch_one(&pool).await.unwrap();
        assert!(schedule.0.is_some() && schedule.1.is_some());
        let (status, _) = call(
            &app,
            "PUT",
            &path,
            "alice",
            false,
            Some(json!({ "intervalMinutes": minutes })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let repeated: (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT schedule_chain, next_run_at::text FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
        ).bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!(schedule, repeated);
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM kv_queue WHERE payload LIKE '%artifact:agent-refresh%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(queued, i64::try_from(index + 1).unwrap());
    }
    let (status, body) = call(
        &app,
        "PUT",
        &path,
        "alice",
        false,
        Some(json!({ "intervalMinutes": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let disabled: (Option<i32>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT interval_minutes, schedule_chain, next_run_at::text FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
    ).bind(&id).fetch_one(&pool).await.unwrap();
    assert_eq!(disabled, (None, None, None));
}

#[tokio::test]
async fn share_link_revocation_is_scoped_to_its_artifact() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["artifacts"]);
    let first = create_board(&app, "first", false).await;
    let second = create_board(&app, "second", false).await;
    let links = format!("/api/artifacts/{first}/share-links");
    let (status, minted) = call(&app, "POST", &links, "alice", false, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{minted}");
    let link = minted["id"].as_str().unwrap();
    for (artifact, token) in [(&second, "alice"), (&first, "bob")] {
        let (status, _) = call(
            &app,
            "DELETE",
            &format!("/api/artifacts/{artifact}/share-links/{link}"),
            token,
            false,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let (status, body) = call(&app, "GET", &links, "alice", false, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["links"].as_array().unwrap().len(), 1);
    let listed = &body["links"][0];
    assert!(listed.get("token").is_none());
    assert_ne!(listed["tokenHash"], minted["token"]);
    let (status, body) = call(
        &app,
        "DELETE",
        &format!("{links}/{link}"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!((status, body), (StatusCode::OK, json!({ "ok": true })));
    let revoked: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NOT NULL FROM artifact_share_links WHERE id = $1::uuid",
    )
    .bind(link)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(revoked);
}

#[tokio::test]
async fn archived_space_keeps_reads_and_refuses_writes() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["artifacts"]);
    let id = create_board(&app, "archived", true).await;
    sqlx::query("UPDATE workspaces SET archived_at = now() WHERE id = $1::uuid")
        .bind(SPACE)
        .execute(&pool)
        .await
        .unwrap();
    let path = format!("/api/artifacts/{id}");
    let start = std::time::Instant::now();
    // Observational benchmark, no load-sensitive pass/fail threshold.
    for _ in 0..100 {
        let (status, _) = call(&app, "GET", &path, "bob", true, None).await;
        assert_eq!(status, StatusCode::OK);
    }
    eprintln!("100 isolated artifact reads: {:?}", start.elapsed());
    for (method, body) in [
        ("PUT", Some(json!({ "title": "changed" }))),
        ("DELETE", None),
    ] {
        let (status, body) = call(&app, method, &path, "alice", true, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], json!("archived"));
    }
    let (_, body) = call(&app, "GET", &path, "alice", true, None).await;
    assert_eq!(body["artifact"]["title"], json!("archived"));
}

/// A page request: status, body text and the response's CSP.
async fn page(
    app: &Router,
    uri: &str,
    token: Option<&str>,
    entry: bool,
) -> (StatusCode, String, String) {
    let mut req = Request::builder().uri(uri);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    if entry {
        req = req.header("x-octipus-artifact-entry", "1");
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let csp = res
        .headers()
        .get("content-security-policy")
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap(), csp)
}

/// The hosted pages (3j-3b-6c): who sees an artifact, the embed's data bus
/// and viewer token, its revocation, and the requests that stay with Node.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: pages, data reads, revocation, hand-over.
async fn dark_pages_serve_embeds_and_viewer_reads() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    // Node generates the signing secret at first boot.
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('artifacts.tokenSecret', 'conf-test-token-secret-0123456789', 'string', 'artifacts')")
        .execute(&pool)
        .await
        .unwrap();
    let bundles = tempfile::tempdir().unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('artifacts.bundlesDir', $1, 'string', 'artifacts')")
        .bind(bundles.path().to_string_lossy().into_owned())
        .execute(&pool)
        .await
        .unwrap();
    let app = app(&pool, &["artifacts", "a", "__artifacts__"]);
    let (st, body) = call(
        &app,
        "POST",
        "/api/artifacts",
        "alice",
        false,
        Some(json!({
            "slug": "board", "title": "Board <1>", "type": "dashboard",
            "htmlTemplate": "<h1>{{title}}</h1><p>{{data.feed.items.0.title}}</p>",
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let id = body["artifact"]["id"].as_str().unwrap().to_owned();
    let (_, body) = call(&app, "POST", &format!("/api/artifacts/{id}/data-sources"), "alice", false,
        Some(json!({ "name": "feed", "kind": "rss", "config": { "url": "http://127.0.0.1:9/feed" } }))).await;
    let source = body["source"]["id"].as_str().unwrap().to_owned();

    // A loopback feed is refused by the SSRF guard, recorded on the source.
    let (_, body) = call(
        &app,
        "POST",
        &format!("/api/artifacts/{id}/refresh"),
        "alice",
        false,
        None,
    )
    .await;
    let error = body["results"][0]["error"].as_str().unwrap();
    assert!(error.starts_with("URL blocked (SSRF guard)"), "{body}");

    sqlx::query("INSERT INTO artifact_data_snapshots (source_id, payload_json) VALUES ($1::uuid, '{\"items\":[{\"title\":\"First & <b>\"}]}')")
        .bind(&source).execute(&pool).await.unwrap();

    for prefix in ["/a", "/__artifacts__/a"] {
        let (st, html, csp) = page(&app, &format!("{prefix}/board"), Some("alice"), false).await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            html.contains(&format!("src=\"{prefix}/board/embed\"")),
            "{html}"
        );
        assert!(csp.starts_with("default-src 'none'; style-src 'unsafe-inline'; frame-src 'self'"));
        let (st, html, csp) =
            page(&app, &format!("{prefix}/board/embed"), Some("alice"), false).await;
        assert_eq!(st, StatusCode::OK, "{html}");
        assert!(
            html.contains("<h1>Board&#32;&lt;1&gt;</h1><p>First&#32;&amp;&#32;&lt;b&gt;</p>"),
            "{html}"
        );
        assert!(csp.ends_with("; sandbox allow-scripts"));
        let vt = html
            .split("name=\"octipus-artifact-token\" content=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_owned();
        let (st, data, _) = page(
            &app,
            &format!("{prefix}/board/data/feed?vt={vt}"),
            None,
            false,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{data}");
        let data: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(data["payload"]["items"][0]["title"], json!("First & <b>"));
        let (st, _, _) = page(
            &app,
            &format!("{prefix}/board/data/none?vt={vt}"),
            None,
            false,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _, _) = page(
            &app,
            &format!("{prefix}/board/data/feed?vt=a.b.c"),
            None,
            false,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // Anonymous: the entry page, then (retried) nothing; bob is not a member.
        let (st, html, _) = page(&app, &format!("{prefix}/board"), None, false).await;
        assert_eq!(st, StatusCode::OK);
        assert!(html.contains("Open artifact") && !html.contains("Board"));
        assert_eq!(
            page(&app, &format!("{prefix}/board"), None, true).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            page(&app, &format!("{prefix}/board/embed"), Some("bob"), false)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            page(
                &app,
                &format!("{prefix}/board/export/csv"),
                Some("alice"),
                false
            )
            .await
            .1,
            "Export not found"
        );
    }
    let mut viewed = false;
    for _ in 0..50 {
        viewed = sqlx::query_scalar(
            "SELECT last_viewed_at IS NOT NULL FROM artifacts WHERE id = $1::uuid",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        if viewed {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(viewed, "the embed view is recorded");

    // A visibility change revokes every viewer token issued so far.
    let (_, html, _) = page(&app, "/a/board/embed", Some("alice"), false).await;
    let vt = html
        .split("name=\"octipus-artifact-token\" content=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (st, _) = call(
        &app,
        "PUT",
        &format!("/api/artifacts/{id}"),
        "alice",
        false,
        Some(json!({ "visibility": "public" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        page(&app, &format!("/a/board/data/feed?vt={vt}"), None, false)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    // Public now: anyone gets the embed.
    assert_eq!(
        page(&app, "/a/board/embed", None, false).await.0,
        StatusCode::OK
    );

    // A widget renders here (the toolbox is native). The template places no
    // `<x-widget>`, so only the layout CSS reaches the page, as in Node.
    sqlx::query("INSERT INTO artifact_widgets (artifact_id, slot, tool_id) VALUES ($1::uuid, 'w', 'art_widget_table')")
        .bind(&id).execute(&pool).await.unwrap();
    let (st, html, _) = page(&app, "/a/board/embed", Some("alice"), false).await;
    assert_eq!(st, StatusCode::OK, "{html}");
    assert!(html.contains(".aw-grid {"), "{html}");
    assert_eq!(
        page(&app, "/a/board", Some("alice"), false).await.0,
        StatusCode::OK
    );
    // A script is bundled here and inlined into the embed.
    let (st, body) = call(
        &app,
        "PUT",
        &format!("/api/artifacts/{id}"),
        "alice",
        false,
        Some(json!({ "htmlTemplate": "<p>x</p><script>window.x = 1;</script>" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["warnings"], json!([]), "{body}");
    let (st, html, _) = page(&app, "/a/board/embed", Some("alice"), false).await;
    assert_eq!(st, StatusCode::OK, "{html}");
    assert!(html.contains("window.x=1"), "{html}");
    // D14: an agent refresh run is Rust's; without an instruction Node's
    // `refresh_unavailable` 400.
    let (st, body) = call(
        &app,
        "POST",
        &format!("/api/artifacts/{id}/agent-refresh/run"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "refresh_unavailable", "{body}");
}

/// A share link grants anonymous embeds, but neither a different artifact's
/// data nor continued access after revocation. Each test owns its database.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn page_share_tokens_isolate_artifacts_and_revoke_live_reads() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('artifacts.tokenSecret', 'conf-test-token-secret-0123456789', 'string', 'artifacts')")
        .execute(&pool).await.unwrap();
    let app = app(&pool, &["artifacts", "a", "__artifacts__"]);
    let first = create_board(&app, "shared-first", false).await;
    let second = create_board(&app, "private-second", false).await;
    for id in [&first, &second] {
        let (status, body) = call(
            &app, "POST", &format!("/api/artifacts/{id}/data-sources"), "alice", false,
            Some(json!({"name": "rows", "kind": "http", "config": {"url": "https://example.invalid/"}})),
        ).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let links = format!("/api/artifacts/{first}/share-links");
    let (status, link) = call(&app, "POST", &links, "alice", false, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{link}");
    let share = link["token"].as_str().unwrap();
    let viewer = |html: &str| {
        html.split("name=\"octipus-artifact-token\" content=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    let (_, owner_html, _) = page(&app, "/a/private-second/embed", Some("alice"), false).await;
    let other_viewer = viewer(&owner_html);
    let mut issued = Vec::new();
    for prefix in ["/a", "/__artifacts__/a"] {
        let (status, html, _) = page(
            &app,
            &format!("{prefix}/shared-first/embed?t={share}"),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{html}");
        let vt = viewer(&html);
        let (status, body, _) = page(
            &app,
            &format!("{prefix}/shared-first/data/rows?vt={vt}"),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"payload": null, "capturedAt": null})
        );
        for uri in [
            format!("{prefix}/private-second/data/rows?vt={vt}"),
            format!("{prefix}/shared-first/data/rows?vt={other_viewer}"),
            format!("{prefix}/shared-first/data/rows"),
            format!("{prefix}/shared-first/data/rows?vt={vt}&vt={vt}"),
        ] {
            let (status, body, _) = page(&app, &uri, None, false).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {body}");
        }
        issued.push((prefix, vt));
    }
    let (status, body) = call(
        &app,
        "DELETE",
        &format!("{links}/{}", link["id"].as_str().unwrap()),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (prefix, vt) in issued {
        assert_eq!(
            page(
                &app,
                &format!("{prefix}/shared-first/data/rows?vt={vt}"),
                None,
                false
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            page(
                &app,
                &format!("{prefix}/shared-first/embed?t={share}"),
                None,
                false
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            page(
                &app,
                &format!("{prefix}/private-second/data/rows?vt={other_viewer}"),
                None,
                false
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    pool.close().await;
}

#[tokio::test]
async fn artifact_tool_snapshot_preserves_data_and_respects_the_source_owner() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    sqlx::query("INSERT INTO tasks (user_id, title) VALUES ($1::uuid, 'Alice work'), ($2::uuid, 'Bob work')")
        .bind(ALICE).bind(BOB).execute(&pool).await.unwrap();
    let app = app(&pool, &["artifacts"]);
    let artifact = create_board(&app, "native-tool-snapshot", false).await;
    let path = format!("/api/artifacts/{artifact}");
    let (status, source) = call(
        &app,
        "POST",
        &format!("{path}/data-sources"),
        "alice",
        false,
        Some(json!({
            "name": "tasks", "kind": "tool",
            "config": {"tool": "tasks__list_tasks", "params": {}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{source}");
    let (status, refresh) = call(
        &app,
        "POST",
        &format!("{path}/refresh"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refresh}");
    assert_eq!(refresh["results"][0]["ok"], true, "{refresh}");
    let payload: String = sqlx::query_scalar(
        "SELECT payload_json::text FROM artifact_data_snapshots WHERE source_id = $1::uuid",
    )
    .bind(source["source"]["id"].as_str().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    let payload: Value = serde_json::from_str(&payload).unwrap();
    let tasks = payload["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["title"], "Alice work");
    pool.close().await;
}

#[tokio::test]
async fn failed_http_refresh_preserves_snapshot_and_paused_source_status() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["artifacts"]);
    let id = create_board(&app, "http-failure", false).await;
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/artifacts/{id}/data-sources"),
        "alice",
        false,
        Some(json!({"name": "rows", "kind": "http", "config": {"url": "http://127.0.0.1:9/"}})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let source = body["source"]["id"].as_str().unwrap();
    sqlx::query("INSERT INTO artifact_data_snapshots (source_id, payload_json) VALUES ($1::uuid, '{\"saved\":false}')")
        .bind(source).execute(&pool).await.unwrap();
    let path = format!("/api/artifacts/{id}/refresh");
    let (status, body) = call(&app, "POST", &path, "alice", false, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["refreshed"], json!(1));
    assert_eq!(body["results"][0]["ok"], json!(false));
    let error = body["results"][0]["error"].as_str().unwrap();
    assert!(error.starts_with("URL blocked (SSRF guard)"), "{error}");
    let recorded: (String, String, String) = sqlx::query_as(
        "SELECT last_status::text, last_error, last_run_at::text FROM artifact_data_sources WHERE id = $1::uuid",
    ).bind(source).fetch_one(&pool).await.unwrap();
    assert_eq!(recorded.0, "error");
    assert_eq!(recorded.1, error);
    sqlx::query("UPDATE artifact_data_sources SET paused_at = now(), paused_reason = 'membership' WHERE id = $1::uuid")
        .bind(source).execute(&pool).await.unwrap();
    let (status, body) = call(&app, "POST", &path, "alice", false, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"refreshed": 1, "results": [{"ok": false, "error": "source paused (membership)"}]})
    );
    let unchanged: (String, String, String) = sqlx::query_as(
        "SELECT last_status::text, last_error, last_run_at::text FROM artifact_data_sources WHERE id = $1::uuid",
    ).bind(source).fetch_one(&pool).await.unwrap();
    assert_eq!(unchanged, recorded);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM artifact_data_snapshots WHERE source_id = $1::uuid",
    )
    .bind(source)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    let (status, body) = call(
        &app,
        "GET",
        &format!("/api/artifacts/{id}/data/rows"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["payload"], json!({"saved": false}));
    pool.close().await;
}

/// Exercise the real guarded transport without external network access. The
/// test bridge is public-addressed so both backends' SSRF guards permit it.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn http_and_rss_refresh_store_payloads_and_prune_history() {
    let (_pg, url, pool) = common::start_pg().await;
    seed(&pool).await;
    let net = common::PublicNet::create(237);
    let listener = tokio::net::TcpListener::bind((net.gateway, 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let sources = Router::new()
        .route("/json", axum::routing::get(|| async {
            ([("content-type", "application/json; charset=utf-8")], r#"{"rows":[{"value":false}]}"#)
        }))
        .route("/rss", axum::routing::get(|| async {
            ([("content-type", "application/rss+xml")], "<rss><channel><item><title><![CDATA[ A & B ]]></title><link>https://example.invalid/a</link><description> summary </description></item></channel></rss>")
        }));
    // Dropping the sender on panic also shuts down the listener.
    let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, sources)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });
    let app = app(&pool, &["artifacts"]);
    let id = create_board(&app, "source-success", false).await;
    let (status, body) = call(
        &app, "POST", &format!("/api/artifacts/{id}/data-sources"), "alice", false,
        Some(json!({"name": "rows", "kind": "http", "config": {"url": format!("{base}/json"), "jsonpath": "rows.0"}})),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let source = body["source"]["id"].as_str().unwrap();
    sqlx::query("INSERT INTO artifact_data_snapshots (source_id, payload_json, captured_at) SELECT $1::uuid, '{}'::jsonb, now() - make_interval(secs => n) FROM generate_series(1, 50) n")
        .bind(source).execute(&pool).await.unwrap();
    sqlx::query("UPDATE artifact_data_sources SET last_status = 'error', last_error = 'old failure' WHERE id = $1::uuid")
        .bind(source).execute(&pool).await.unwrap();
    let refresh = format!("/api/artifacts/{id}/refresh");
    let (status, body) = call(&app, "POST", &refresh, "alice", false, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["refreshed"], json!(1));
    assert_eq!(body["results"][0]["ok"], json!(true));
    assert_eq!(body["results"][0]["payload"], json!({"value": false}));
    let snapshot = body["results"][0]["snapshotId"].clone();
    let recorded: (String, Option<String>, bool) = sqlx::query_as(
        "SELECT last_status::text, last_error, last_run_at IS NOT NULL FROM artifact_data_sources WHERE id = $1::uuid",
    ).bind(source).fetch_one(&pool).await.unwrap();
    assert_eq!(recorded, ("ok".into(), None, true));
    let (status, data) = call(
        &app,
        "GET",
        &format!("/api/artifacts/{id}/data/rows"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["payload"], json!({"value": false}));
    assert_eq!(data["snapshotId"], snapshot);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM artifact_data_snapshots WHERE source_id = $1::uuid",
        )
        .bind(source)
        .fetch_one(&pool)
        .await
        .unwrap();
        if count == 50 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "history not pruned: {count}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/artifacts/{id}/data-sources"),
        "alice",
        false,
        Some(json!({"name": "feed", "kind": "rss", "config": {"url": format!("{base}/rss")}})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(&app, "POST", &refresh, "alice", false, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["refreshed"], json!(2));
    assert!(
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["ok"] == true),
        "{body}"
    );
    let (status, data) = call(
        &app,
        "GET",
        &format!("/api/artifacts/{id}/data/feed"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(
        data["payload"],
        json!({"items": [{"title": "A & B", "link": "https://example.invalid/a", "pubDate": null, "summary": "summary"}]})
    );
    // Compare the successful guarded fetches with the live Node reference,
    // not only expected parser shapes. Snapshot IDs are intentionally fresh.
    let node = common::Node::start(&url, Some("off"));
    let response = reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/api/artifacts/{id}/refresh",
            node.port
        ))
        .bearer_auth("alice")
        .send()
        .await
        .unwrap();
    let node_status = response.status();
    let node_body: Value = response.json().await.unwrap();
    assert_eq!(node_status, StatusCode::OK, "{node_body}");
    assert_eq!(node_body["refreshed"], body["refreshed"]);
    let payloads = |value: &Value| {
        let mut rows: Vec<String> = value["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                assert_eq!(r["ok"], json!(true), "{r}");
                r["payload"].to_string()
            })
            .collect();
        rows.sort();
        rows
    };
    assert_eq!(payloads(&node_body), payloads(&body));
    drop(node);
    let _ = shutdown.send(());
    server.await.unwrap().unwrap();
    drop(app);
    pool.close().await;
    drop(net);
}

/// Review fix: a `jsonpath` that misses (and a JSON `null` body) makes Node's
/// snapshot insert fail (`payload_json` NOT NULL): a 500, no snapshot and an
/// unchanged source status. Compared with the live Node reference.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn null_http_payload_fails_like_node() {
    let (_pg, url, pool) = common::start_pg().await;
    seed(&pool).await;
    let net = common::PublicNet::create(238);
    let listener = tokio::net::TcpListener::bind((net.gateway, 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let sources = Router::new()
        .route(
            "/json",
            axum::routing::get(|| async {
                ([("content-type", "application/json")], r#"{"rows":[]}"#)
            }),
        )
        .route(
            "/null",
            axum::routing::get(|| async { ([("content-type", "application/json")], "null") }),
        );
    let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, sources)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });
    let app = app(&pool, &["artifacts"]);
    let node = common::Node::start(&url, Some("off"));
    let node_refresh = |id: String| {
        let port = node.port;
        async move {
            let res = reqwest::Client::new()
                .post(format!(
                    "http://127.0.0.1:{port}/api/artifacts/{id}/refresh"
                ))
                .bearer_auth("alice")
                .send()
                .await
                .unwrap();
            let status = res.status();
            (status, res.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    for (slug, config) in [
        (
            "missing-path",
            json!({"url": format!("{base}/json"), "jsonpath": "rows.0.value"}),
        ),
        ("null-body", json!({"url": format!("{base}/null")})),
    ] {
        let id = create_board(&app, slug, false).await;
        let (status, body) = call(
            &app,
            "POST",
            &format!("/api/artifacts/{id}/data-sources"),
            "alice",
            false,
            Some(json!({"name": "rows", "kind": "http", "config": config})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let source = body["source"]["id"].as_str().unwrap().to_owned();
        let state = || async {
            sqlx::query_as::<_, (Option<String>, i64)>(
                "SELECT s.last_status::text, (SELECT count(*) FROM artifact_data_snapshots WHERE source_id = s.id)
                 FROM artifact_data_sources s WHERE s.id = $1::uuid",
            )
            .bind(&source)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let before = state().await;
        let rust = call(
            &app,
            "POST",
            &format!("/api/artifacts/{id}/refresh"),
            "alice",
            false,
            None,
        )
        .await;
        assert_eq!(
            state().await,
            before,
            "{slug}: Rust wrote a snapshot or status"
        );
        let node = node_refresh(id.clone()).await;
        assert_eq!(
            state().await,
            before,
            "{slug}: Node wrote a snapshot or status"
        );
        assert_eq!(
            rust.0,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{slug}: {}",
            rust.1
        );
        assert_eq!(rust, node, "{slug}");

        // A failed snapshot must not short-circuit the remaining sources.
        // Use the same database and fixture for both runtimes, then compare
        // the successful sibling's payload and number of appended snapshots.
        let (status, body) = call(
            &app,
            "POST",
            &format!("/api/artifacts/{id}/data-sources"),
            "alice",
            false,
            Some(
                json!({"name": "valid", "kind": "http", "config": {"url": format!("{base}/json")}}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let sibling = body["source"]["id"].as_str().unwrap();
        let sibling_state = || async {
            sqlx::query_as::<_, (Option<String>, i64, bool)>(
                "SELECT s.last_status::text,
                        (SELECT count(*) FROM artifact_data_snapshots WHERE source_id = s.id),
                        (SELECT payload_json = '{\"rows\": []}'::jsonb FROM artifact_data_snapshots WHERE source_id = s.id
                         ORDER BY captured_at DESC LIMIT 1)
                 FROM artifact_data_sources s WHERE s.id = $1::uuid",
            )
            .bind(sibling)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let rust = call(
            &app,
            "POST",
            &format!("/api/artifacts/{id}/refresh"),
            "alice",
            false,
            None,
        )
        .await;
        assert_eq!(rust.0, StatusCode::INTERNAL_SERVER_ERROR, "{rust:?}");
        assert_eq!(state().await, before, "failed source changed: {slug}");
        assert_eq!(
            sibling_state().await,
            (Some("ok".to_owned()), 1, true),
            "Rust did not refresh the valid sibling: {slug}"
        );
        let node = node_refresh(id).await;
        assert_eq!(rust, node, "mixed source result: {slug}");
        assert_eq!(state().await, before, "failed source changed: {slug}");
        // Node's Promise.all rejects before its successful sibling finishes.
        // Wait for that write rather than depending on request timing.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while sibling_state().await.1 < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Node did not finish the valid sibling: {slug}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            sibling_state().await,
            (Some("ok".to_owned()), 2, true),
            "Node did not refresh the valid sibling: {slug}"
        );
    }
    drop(node);
    let _ = shutdown.send(());
    server.await.unwrap().unwrap();
    drop(app);
    pool.close().await;
    drop(net);
}

/// Review fix: an update whose template carries a script (once handed to
/// Node, now bundled here) must refuse the viewer tokens the dark pages
/// issued when its visibility changes.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn handed_over_visibility_change_revokes_rust_viewers() {
    let (_pg, url, pool) = common::start_pg().await;
    seed(&pool).await;
    let bundles = tempfile::tempdir().unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('artifacts.bundlesDir', $1, 'string', 'artifacts')")
        .bind(bundles.path().to_string_lossy().into_owned())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('artifacts.tokenSecret', 'conf-test-token-secret-0123456789', 'string', 'artifacts')")
        .execute(&pool).await.unwrap();
    let node = common::Node::start(&url, Some("off"));
    let state = AppState::new(
        None,
        &format!("http://127.0.0.1:{}", node.port).parse().unwrap(),
        None,
    )
    .unwrap()
    .with_dark_groups(
        ["artifacts", "a", "__artifacts__"]
            .iter()
            .map(|g| (*g).to_owned())
            .collect(),
    )
    .with_native(Native::new(pool.clone(), Env::default()));
    let app = router(Arc::new(state));
    let id = create_board(&app, "handed-public", false).await;
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/artifacts/{id}/data-sources"),
        "alice",
        false,
        Some(
            json!({"name": "rows", "kind": "http", "config": {"url": "https://example.invalid/"}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // Public without a revocation cutoff in this second.
    sqlx::query("UPDATE artifacts SET visibility = 'public' WHERE id = $1::uuid")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let (status, html, _) = page(&app, "/a/handed-public/embed", None, false).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let vt = html
        .split("name=\"octipus-artifact-token\" content=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    let data = format!("/a/handed-public/data/rows?vt={vt}");
    assert_eq!(page(&app, &data, None, false).await.0, StatusCode::OK);
    // A title-only script update keeps the token.
    let script =
        "<div id=\"x\"></div><script>document.getElementById('x').textContent = 'hi';</script>";
    let (status, body) = call(
        &app,
        "PUT",
        &format!("/api/artifacts/{id}"),
        "alice",
        false,
        Some(json!({"title": "renamed", "htmlTemplate": script})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(page(&app, &data, None, false).await.0, StatusCode::OK);
    let (status, body) = call(
        &app,
        "PUT",
        &format!("/api/artifacts/{id}"),
        "alice",
        false,
        Some(json!({"visibility": "private", "htmlTemplate": script})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["artifact"]["visibility"], json!("private"), "{body}");
    assert_eq!(
        page(&app, "/a/handed-public/embed", None, false).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, body, _) = page(&app, &data, None, false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    drop(app);
    drop(node);
    pool.close().await;
}

/// QA (criterion 2): a successful agent refresh run. Rust hands
/// `POST /agent-refresh/run` to Node, whose research worker runs against a
/// fake OpenAI-compatible provider. One artifact is refreshed through the
/// dark Rust front, a twin straight at Node: the answers, the owner's views
/// of the run and the landed versions must be equal, and the dark Rust page
/// must serve the version Node landed.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn handed_over_agent_refresh_run_lands_like_node() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PAGE: &str = "<h1 id=\"r\">refreshed by the agent</h1>";
    const CSS: &str = "h1 { color: teal; }";
    let (_pg, url, pool) = common::start_pg().await;
    seed(&pool).await;

    // Fake provider: every chat call answers with the deliverable, as JSON
    // or as one SSE chunk; anything else is a 404 the run would fail on.
    let calls = Arc::new(AtomicUsize::new(0));
    let reply = format!("Here is the page.\n```html\n{PAGE}\n```\n```css\n{CSS}\n```\n");
    let counted = calls.clone();
    let provider = Router::new()
        .route(
            "/v1/models",
            axum::routing::get(|| async { axum::Json(json!({"object": "list", "data": [{"id": "fake-model", "object": "model"}]})) }),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let reply = reply.clone();
                counted.fetch_add(1, Ordering::SeqCst);
                async move {
                    let usage = json!({"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20});
                    if body["stream"] == json!(true) {
                        let chunk = |delta: Value, finish: Value| {
                            json!({"id": "c1", "object": "chat.completion.chunk", "created": 0, "model": "fake-model",
                                   "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                        };
                        let mut usage_chunk = chunk(json!({}), Value::Null);
                        usage_chunk["choices"] = json!([]);
                        usage_chunk["usage"] = usage;
                        let sse = [
                            chunk(json!({"role": "assistant", "content": reply}), Value::Null),
                            chunk(json!({}), json!("stop")),
                            usage_chunk,
                        ]
                        .iter()
                        .map(|c| format!("data: {c}\n\n"))
.collect::<Vec<_>>()
.concat()
+ "data: [DONE]\n\n";
                        ([("content-type", "text/event-stream")], sse).into_response()
                    } else {
                        axum::Json(json!({"id": "c1", "object": "chat.completion", "created": 0, "model": "fake-model",
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": reply}, "finish_reason": "stop"}],
                            "usage": usage}))
                        .into_response()
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, provider)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });
    let v1 = format!("{fake}/v1");
    let searx = format!("{fake}/searxng");
    let node = common::Node::start_with(
        &url,
        Some("off"),
        &[
            ("BOOTSTRAP_PROVIDER", "custom-openai"),
            ("BOOTSTRAP_MODEL", "fake-model"),
            ("BOOTSTRAP_API_KEY", "fake-key"),
            ("BOOTSTRAP_BASE_URL", &v1),
            ("OLLAMA_URL", &fake),
            ("LITELLM_URL", &v1),
            ("LITELLM_PROXY_URL", &v1),
            ("SEARXNG_URL", &searx),
        ],
    );
    // The bootstrap row needs the custom-provider metadata to be callable
    // (conformance's `model-setup` PATCH, written directly here).
    let patched = sqlx::query(
        "UPDATE model_config SET metadata = '{\"customProvider\":{\"auth\":{\"type\":\"bearer\"},\"pathOverride\":\"/chat/completions\"}}'::jsonb
         WHERE model_id = 'fake-model'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(patched.rows_affected(), 1, "{}", node.log_text());
    let node_url = format!("http://127.0.0.1:{}", node.port);
    let state = AppState::new(None, &node_url.parse().unwrap(), None)
        .unwrap()
        .with_dark_groups(
            ["artifacts", "a", "__artifacts__", "agents"]
                .iter()
                .map(|g| (*g).to_owned())
                .collect(),
        )
        // The same provider and search endpoints the Node reference gets.
        .with_native(Native::new(
            pool.clone(),
            Env::from(
                [
                    ("OLLAMA_URL", fake.as_str()),
                    ("LITELLM_URL", v1.as_str()),
                    ("LITELLM_PROXY_URL", v1.as_str()),
                    ("SEARXNG_URL", searx.as_str()),
                    (
                        "MASTER_KEY",
                        "test-only-master-key-0123456789abcdef0123456789abcdef",
                    ),
                ]
                .map(|(k, v)| (k.to_owned(), v.to_owned())),
            ),
        ));
    let app = router(Arc::new(state));

    let mut ids = Vec::new();
    for slug in ["refresh-rust", "refresh-node"] {
        let id = create_board(&app, slug, false).await;
        let (status, body) = call(
            &app,
            "PUT",
            &format!("/api/artifacts/{id}/agent-refresh"),
            "alice",
            false,
            Some(json!({"instruction": "Write a heading saying the page was refreshed."})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        ids.push(id);
    }
    let (rust_status, rust_body) = call(
        &app,
        "POST",
        &format!("/api/artifacts/{}/agent-refresh/run", ids[0]),
        "alice",
        false,
        None,
    )
    .await;
    let res = reqwest::Client::new()
        .post(format!(
            "{node_url}/api/artifacts/{}/agent-refresh/run",
            ids[1]
        ))
        .bearer_auth("alice")
        .send()
        .await
        .unwrap();
    let node_answer = (res.status(), res.json::<Value>().await.unwrap());
    assert_eq!(rust_status, StatusCode::ACCEPTED, "{rust_body}");
    assert_eq!((rust_status, rust_body), node_answer);

    // The owner's view through the native GET once the run has finished,
    // with its clocks dropped.
    let mut views = Vec::new();
    for id in &ids {
        let deadline = std::time::Instant::now() + std::time::Duration::from_mins(2);
        let view = loop {
            let (status, body) = call(
                &app,
                "GET",
                &format!("/api/artifacts/{id}/agent-refresh"),
                "alice",
                false,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let view = body["refresh"].clone();
            if !view["lastOutcome"].is_null() && view["running"] == json!(false) {
                break view;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "run did not finish: {view}\n{}",
                node.log_text()
            );
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        };
        assert_eq!(
            view["lastOutcome"],
            json!("success"),
            "{view}\n{}",
            node.log_text()
        );
        let mut view = view.as_object().unwrap().clone();
        for clock in [
            "runStartedAt",
            "lastAttemptAt",
            "lastSuccessAt",
            "nextRunAt",
        ] {
            assert!(view.remove(clock).is_some(), "{clock}");
        }
        views.push(view);
    }
    assert_eq!(views[0], views[1]);
    assert!(calls.load(Ordering::SeqCst) >= 2);

    // Landed versions: same page, css and change summary, made current.
    let mut landed = Vec::new();
    for id in &ids {
        landed.push(
            sqlx::query_as::<_, (String, String, String, i64)>(
                "SELECT v.html_template, v.css, v.change_summary,
                        (SELECT count(*) FROM artifact_versions WHERE artifact_id = a.id)
                 FROM artifacts a JOIN artifact_versions v ON v.id = a.current_version_id
                 WHERE a.id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        );
    }
    assert_eq!(landed[0], landed[1]);
    assert_eq!(landed[0].0, PAGE);
    assert_eq!(landed[0].1, CSS);
    assert_eq!(
        landed[0].3, 1,
        "an empty create has no version; the refresh lands the first"
    );

    // The dark Rust page serves the version Node landed.
    let (status, html, _) = page(&app, "/a/refresh-rust", Some("alice"), false).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let (status, html, _) = page(&app, "/a/refresh-rust/embed", Some("alice"), false).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("refreshed by the agent"), "{html}");
    assert!(html.contains("color: teal"), "{html}");

    drop(app);
    drop(node);
    let _ = shutdown.send(());
    server.await.unwrap().unwrap();
    pool.close().await;
}
