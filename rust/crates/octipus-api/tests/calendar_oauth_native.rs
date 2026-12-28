//! `/api/calendar/*` and the OAuth account routes with the Node reference
//! unreachable (`127.0.0.1:1`): answered natively (67921d0e chunk a, D14),
//! with Node's statuses and bodies for the paths that need no provider.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, native_route_table, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const USER: &str = "44444444-4444-4444-8444-444444444444";

#[test]
fn email_mail_calendar_and_oauth_mounts_match_contract() {
    let contract: Value =
        serde_json::from_str(include_str!("../../../../contract/openapi.json")).unwrap();
    let group = |path: &str| {
        [
            ("/api/email/", "email"),
            ("/api/mail/", "mail"),
            ("/api/calendar/", "calendar"),
            ("/api/auth/oauth/", "auth"),
        ]
        .into_iter()
        .find_map(|(prefix, tag)| path.starts_with(prefix).then_some(tag))
    };
    let mut expected = Vec::new();
    for (path, operations) in contract["paths"].as_object().unwrap() {
        let Some(tag) = group(path) else { continue };
        for (method, operation) in operations.as_object().unwrap() {
            if operation.get("operationId").is_some() {
                assert_eq!(operation["tags"], json!([tag]), "{method} {path}");
                expected.push((method.to_ascii_uppercase(), path.as_str(), Some(tag)));
            }
        }
    }
    let mut mounted: Vec<_> = native_route_table()
        .into_iter()
        .filter(|r| group(r.path).is_some())
        // For the sign-in to MCP servers, newer than the frozen contract.
        .filter(|r| r.path != "/api/auth/oauth/{provider}/client.json")
        .map(|r| (r.method.to_owned(), r.path, r.group))
        .collect();
    expected.sort_unstable();
    mounted.sort_unstable();
    assert_eq!(expected.len(), 73);
    assert_eq!(mounted, expected);
}

async fn seed(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, is_admin, preferences) VALUES ($1::uuid, 'cal-qa', false, $2::jsonb)")
        .bind(USER)
        .bind(json!({ "calendar": { "visible": ["google:primary", "google:b@x.org:c2", "microsoft:m1"] } }).to_string())
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000004', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(USER).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": USER, "username": "cal-qa", "isAdmin": false,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("cal-qa"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"inbox\"]', 'json', 'modules')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, username) VALUES ('49494949-4949-4949-8949-494949494949', 'cal-other')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO email_index_state (user_id, provider)
         VALUES ($1::uuid, 'microsoft'), ($1::uuid, 'google'),
                ('49494949-4949-4949-8949-494949494949', 'microsoft')",
    )
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
    // Two Microsoft accounts with stored addresses: no token is decrypted on these paths.
    for (name, account, default, age) in [
        ("oauth_microsoft", "a@x.org", true, "2 days"),
        ("oauth_microsoft_2", "b@x.org", false, "1 day"),
    ] {
        sqlx::query(
            "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, metadata, created_at)
             VALUES ($1, 'user', $2, 'oauth_token', 'x', 'x', 'x', $3::jsonb, now() - $4::interval)",
        )
        .bind(USER)
        .bind(name)
        .bind(json!({ "oauthConfig": { "provider": "microsoft", "account": account, "isDefault": default, "scopes": ["Calendars.ReadWrite.Shared"] } }).to_string())
        .bind(age)
        .execute(pool)
        .await
        .unwrap();
    }
    for (provider, id) in [("microsoft", "m-default"), ("microsoft:b@x.org", "m-other")] {
        sqlx::query("INSERT INTO email_triage_labels (user_id, provider, message_id, from_email, subject, snippet) VALUES ($1::uuid, $2, $3, 'f@x', 's', 'n')")
            .bind(USER).bind(provider).bind(id).execute(pool).await.unwrap();
    }
}

async fn call(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer cal-qa")
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into())),
    )
}

#[tokio::test]
async fn calendar_and_oauth_accounts_answer_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let env: Env = [("MASTER_KEY".into(), uuid::Uuid::new_v4().to_string())]
        .into_iter()
        .collect();
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));

    // ── OAuth accounts ──
    let (s, b) = call(&app, "GET", "/api/auth/oauth/microsoft/accounts", None).await;
    assert_eq!(
        (s, b.clone()),
        (
            StatusCode::OK,
            json!({ "provider": "microsoft", "accounts": [{ "account": "a@x.org", "isDefault": true }, { "account": "b@x.org", "isDefault": false }] })
        )
    );
    let (s, b) = call(&app, "GET", "/api/auth/oauth/yahoo/accounts", None).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unsupported provider: yahoo" })
        )
    );
    let (s, _) = call(
        &app,
        "POST",
        "/api/auth/oauth/microsoft/accounts/default",
        Some(json!({ "account": "ab" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, b) = call(
        &app,
        "POST",
        "/api/auth/oauth/microsoft/accounts/default",
        Some(json!({ "account": "not an address" })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "account must be an email address" })
        )
    );
    let (s, b) = call(
        &app,
        "POST",
        "/api/auth/oauth/microsoft/accounts/default",
        Some(json!({ "account": "c@x.org" })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "That account is not connected." })
        )
    );
    let (s, b) = call(
        &app,
        "POST",
        "/api/auth/oauth/microsoft/accounts/default",
        Some(json!({ "account": " B@x.org " })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({ "success": true, "provider": "microsoft", "account": "b@x.org" })
        )
    );
    let (_, b) = call(&app, "GET", "/api/auth/oauth/microsoft/accounts", None).await;
    assert_eq!(
        b["accounts"][0],
        json!({ "account": "b@x.org", "isDefault": true })
    );
    let index_states: Vec<(bool, String)> = sqlx::query_as(
        "SELECT user_id = $1::uuid, provider FROM email_index_state ORDER BY provider",
    )
    .bind(USER)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        index_states,
        [(true, "google".into()), (false, "microsoft".into())]
    );

    // The default's data moved: triage keys swapped, calendar choices rekeyed.
    let keys: Vec<(String, String)> =
        sqlx::query_as("SELECT message_id, provider FROM email_triage_labels ORDER BY message_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        keys,
        [
            ("m-default".into(), "microsoft:a@x.org".into()),
            ("m-other".into(), "microsoft".into())
        ]
    );
    let visible: String = sqlx::query_scalar::<_, String>(
        "SELECT (preferences -> 'calendar' -> 'visible')::text FROM users WHERE id = $1::uuid",
    )
    .bind(USER)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&visible).unwrap(),
        json!([
            "google:primary",
            "google:b@x.org:c2",
            "microsoft:a@x.org:m1"
        ])
    );

    // ── calendar refusals and preferences ──
    let (s, b) = call(
        &app,
        "GET",
        "/api/calendar/events?from=2026-01-01&to=2026-06-01",
        None,
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Choose a valid calendar range of at most 93 days." })
        )
    );
    let (s, _) = call(&app, "GET", "/api/calendar/events?from=2026-01-01", None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let write = json!({ "provider": "google", "confirm": false, "title": "T", "start": "2026-01-01T09:00:00Z", "end": "2026-01-01T10:00:00Z", "allDay": false });
    let (s, b) = call(&app, "POST", "/api/calendar/events", Some(write.clone())).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::CONFLICT,
            json!({ "error": "Confirm the event change before saving." })
        )
    );
    let mut w = write.clone();
    w["confirm"] = true.into();
    w["account"] = "zz@x.org".into();
    w["provider"] = "microsoft".into();
    let (s, b) = call(&app, "POST", "/api/calendar/events", Some(w.clone())).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "zz@x.org is not one of your connected accounts." })
        )
    );
    w["provider"] = "google".into();
    w.as_object_mut().unwrap().remove("account");
    let (s, b) = call(&app, "POST", "/api/calendar/events", Some(w.clone())).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "This calendar is not connected. Connect it in Settings → Integrations." })
        )
    );
    w["recurrence"] = json!({ "frequency": "hourly" });
    let (s, b) = call(&app, "POST", "/api/calendar/events", Some(w)).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "recurrence.frequency is daily, weekly, monthly or yearly" })
        )
    );
    let (s, b) = call(
        &app,
        "PUT",
        "/api/calendar/preferences",
        Some(json!({ "visible": ["apple:x"] })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "each visible calendar is \"google:<id>\" or \"microsoft:<id>\"" })
        )
    );
    let (s, b) = call(
        &app,
        "PUT",
        "/api/calendar/preferences",
        Some(json!({ "hideDeclined": true })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({ "preferences": { "visible": ["google:primary", "google:b@x.org:c2", "microsoft:a@x.org:m1"], "hideDeclined": true } })
        )
    );
    let (s, b) = call(&app, "GET", "/api/calendar/calendars", None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["microsoftSharedAccess"], true);
    let (s, b) = call(&app, "POST", "/api/calendar/freebusy", Some(json!({ "provider": "google", "attendees": [], "from": "2026-01-01T00:00:00Z", "to": "2026-01-20T00:00:00Z" }))).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Choose a free/busy range of at most 8 days." })
        )
    );

    // ── disconnect ──
    let (s, b) = call(
        &app,
        "POST",
        "/api/auth/oauth/microsoft/disconnect",
        Some(json!({ "account": "c@x.org" })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "That account is not connected." })
        )
    );
    let (s, b) = call(
        &app,
        "POST",
        "/api/auth/oauth/microsoft/disconnect",
        Some(json!({ "account": "b@x.org" })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({ "success": true, "provider": "microsoft", "account": "b@x.org" })
        )
    );
    let (_, b) = call(&app, "GET", "/api/auth/oauth/microsoft/accounts", None).await;
    assert_eq!(
        b["accounts"],
        json!([{ "account": "a@x.org", "isDefault": true }])
    );
    let (s, b) = call(&app, "POST", "/api/auth/oauth/microsoft/disconnect", None).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({ "success": true, "provider": "microsoft" })
        )
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM vault WHERE is_active")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);

    // ── callback (public) ──
    let req = Request::builder()
        .uri("/api/auth/oauth/google/callback?code=c&state=nope")
        .body(Body::empty())
        .unwrap();
    let mut req = req;
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(
        res.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .starts_with("default-src 'none'; script-src 'nonce-")
    );
    let html = String::from_utf8(
        to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains("<h2>Connection Failed</h2>\n<p>Invalid or expired OAuth state</p>"),
        "{html}"
    );
    let (s, b) = call(
        &app,
        "GET",
        "/api/auth/oauth/google/callback?error=access_denied",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        b.as_str()
            .unwrap()
            .contains("Authorization denied: access_denied")
    );

    pool.close().await;
    drop(pg);
}
