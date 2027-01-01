//! The dark `scim` route group (3j-3b-8d) against a throwaway Postgres
//! migrated with the repository's SQL migrations: the per-org bearer, the
//! upsert and its 409, PATCH/DELETE deprovisioning with the user lifecycle
//! of `setUserActive` (sessions revoked, impersonations ended, space work
//! paused, the user's gateway connections closed with 4004), and every op
//! proxied to Node without the switch. Byte parity with Node is the
//! conformance scenario `admin-recording` (docs/handoffs/39d40ef0.md).
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! at the end (and by the reaper when the process dies).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use futures_util::{SinkExt, StreamExt};
use octipus_agent::permissions::ApprovalRequest;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::{session_cache_key, user_sessions_key};
use octipus_security::vault::{VaultKeyRow, VaultKeys};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;

const MASTER: &str = "test-only-master-key-0123456789abcdef";
const TOKEN: &str = "scim-bearer-0001";
const ORG: &str = "0e0e0e0e-0000-4000-8000-000000000001";
const OTHER_ORG: &str = "0e0e0e0e-0000-4000-8000-000000000002";
const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const CAROL: &str = "33333333-3333-4333-8333-333333333333";
const ADMIN: &str = "44444444-4444-4444-8444-444444444444";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const UNKNOWN: &str = "99999999-9999-4999-8999-999999999999";

fn app(pool: &PgPool, groups: &[&str]) -> (Router, Arc<AppState>) {
    let env: Env = [("MASTER_KEY".to_owned(), MASTER.to_owned())].into();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(groups.iter().map(|g| (*g).to_owned()).collect())
            .with_native(Native::new(pool.clone(), env)),
    );
    (router(Arc::clone(&state)), state)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"));
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/scim+json");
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

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// A login session of `user`, listed in the user's session index.
async fn session(pool: &PgPool, token: &str, user: &str) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": "u", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    let key = session_cache_key(token);
    let hash = key.strip_prefix("session:").unwrap().to_owned();
    for (k, v) in [
        (key, value.to_string()),
        (user_sessions_key(user), json!([hash]).to_string()),
    ] {
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(k)
            .bind(v)
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn seed(pool: &PgPool) {
    exec(pool, &format!(
        "INSERT INTO users (id, username, is_admin, password_hash) VALUES
           ('{ALICE}', 'alice', false, NULL), ('{CAROL}', 'carol', false, NULL), ('{ADMIN}', 'admin', true, 'x');
         INSERT INTO organizations (id, slug, name) VALUES ('{ORG}', 'acme', 'Acme'), ('{OTHER_ORG}', 'other', 'Other');
         INSERT INTO org_members (org_id, user_id, role) VALUES
           ('{ORG}', '{ALICE}', 'member'), ('{ORG}', '{CAROL}', 'org_admin'), ('{OTHER_ORG}', '{CAROL}', 'member');
         INSERT INTO org_sso_config (org_id, scim_enabled, scim_token_vault_ref) VALUES ('{ORG}', true, 'scim_tok');
         INSERT INTO workspaces (id, slug, name, files_dir, kind, sponsor_user_id) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared', '{ALICE}');
         INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES ('{ALICE}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');
         INSERT INTO background_jobs (kind, title, status, user_id, workspace_id) VALUES ('test', 'Job', 'queued', '{ALICE}', '{SPACE}');
         INSERT INTO impersonation_sessions (actor_user_id, target_user_id, actor_session_hash, expires_at)
           VALUES ('{ADMIN}', '{ALICE}', 'h', now() + interval '1 hour');"
    ))
    .await;
    let keys = VaultKeys::new(MASTER).unwrap();
    let ct = keys
        .encrypt_for_row(
            VaultKeyRow {
                scope: "system",
                user_id: "system",
                workspace_id: None,
            },
            TOKEN,
        )
        .unwrap();
    sqlx::query(
        "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, key_version)
         VALUES ('system', 'system', 'scim_tok', 'api_key', $1, $2, $3, $4)",
    )
    .bind(ct.encrypted_value)
    .bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag)
    .bind(ct.key_version)
    .execute(pool)
    .await
    .unwrap();
    session(pool, "alice", ALICE).await;
}

const OPS: [(&str, &str); 6] = [
    ("GET", "/api/scim/v2/Users"),
    ("POST", "/api/scim/v2/Users"),
    ("GET", "/api/scim/v2/Users/x"),
    ("PATCH", "/api/scim/v2/Users/x"),
    ("DELETE", "/api/scim/v2/Users/x"),
    ("GET", "/api/scim/v2/Groups"),
];

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn dark_scim_boundaries_isolate_tenants_and_replayed_changes() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let (app, _) = app(&pool, &["scim"]);
    let users = "/api/scim/v2/Users";
    let patch = |ops: Value| json!({ "schemas": [], "Operations": ops });

    // Clamp negative bounds, preserve parseInt prefixes, and allow empty pages.
    for (query, start, count) in [
        ("startIndex=-1&count=-1", 1, 0),
        ("startIndex=0&count=201", 1, 2),
        ("startIndex=1x&count=1x", 1, 1),
        ("startIndex=999&count=200", 999, 0),
        ("count=0", 1, 0),
    ] {
        let (status, body) = call(&app, "GET", &format!("{users}?{query}"), TOKEN, None).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(body["startIndex"], start, "{query}");
        assert_eq!(body["itemsPerPage"], count, "{query}");
        assert_eq!(body["totalResults"], count, "Node reports page size");
        assert_eq!(
            body["Resources"].as_array().unwrap().len(),
            usize::try_from(count).unwrap()
        );
    }

    // Pagination uses membership order even when user IDs sort differently.
    exec(
        &pool,
        &format!(
            "UPDATE org_members SET joined_at = now() - interval '1 day'
             WHERE org_id = '{ORG}' AND user_id = '{CAROL}'"
        ),
    )
    .await;
    for (offset, id) in [(1, CAROL), (2, ALICE)] {
        let (status, page) = call(
            &app,
            "GET",
            &format!("{users}?startIndex={offset}&count=1"),
            TOKEN,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["Resources"][0]["id"], id);
    }

    // A real account outside this org is hidden exactly like an unknown id.
    for id in [ADMIN, UNKNOWN] {
        for method in ["GET", "PATCH", "DELETE"] {
            let body = (method == "PATCH")
                .then(|| patch(json!([{ "op": "replace", "path": "active", "value": false }])));
            let (status, body) = call(&app, method, &format!("{users}/{id}"), TOKEN, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}: {body}");
            assert_eq!(body["detail"], "User not found");
        }
    }

    // A mixed PATCH must fail before removing a shared account's membership.
    let (status, _) = call(
        &app,
        "PATCH",
        &format!("{users}/{CAROL}"),
        TOKEN,
        Some(patch(json!([
            { "op": "replace", "path": "active", "value": false },
            { "op": "replace", "path": "userName", "value": "stolen" }
        ]))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = call(&app, "GET", &format!("{users}/{CAROL}"), TOKEN, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["userName"], "carol");
    assert_eq!(body["active"], true);

    // Replayed deactivation/reactivation must not duplicate lifecycle audits.
    for active in [false, false, true, true] {
        let (status, body) = call(
            &app,
            "PATCH",
            &format!("{users}/{ALICE}"),
            TOKEN,
            Some(patch(
                json!([{ "op": "replace", "path": "active", "value": active }]),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["active"], active);
    }
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'user_updated' AND resource_id = $1",
    )
    .bind(ALICE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audits, 2);

    // More than 200 rows make the maximum page size observable.
    exec(
        &pool,
        &format!(
            "WITH added AS (
                INSERT INTO users (username) SELECT 'bulk-' || n FROM generate_series(1, 205) n
                RETURNING id
             ) INSERT INTO org_members (org_id, user_id, role)
               SELECT '{ORG}', id, 'member' FROM added"
        ),
    )
    .await;
    for (query, expected) in [("count=201", 200), ("startIndex=201&count=200", 7)] {
        let (status, body) = call(&app, "GET", &format!("{users}?{query}"), TOKEN, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["Resources"].as_array().unwrap().len(), expected);
        assert_eq!(body["itemsPerPage"], expected);
    }

    // Disabled provisioning revokes the existing bearer immediately.
    exec(&pool, "UPDATE org_sso_config SET scim_enabled = false").await;
    let (status, _) = call(&app, "GET", users, TOKEN, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    exec(&pool, "UPDATE org_sso_config SET scim_enabled = true").await;

    // Observe authenticated read cost; no wall-clock threshold to make CI flaky.
    let started = std::time::Instant::now();
    for _ in 0..20 {
        let (status, _) = call(&app, "GET", users, TOKEN, None).await;
        assert_eq!(status, StatusCode::OK);
    }
    println!(
        "SCIM authenticated list: 20 reads in {:?}",
        started.elapsed()
    );
    pool.close().await;
    drop(pg);
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: auth, CRUD, lifecycle, close frames, proxying.
async fn dark_scim_deprovisions_through_the_lifecycle_and_stays_with_node_without_the_switch() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;

    // Without the switch every op is Node's (502: no upstream here).
    let (off, _) = app(&pool, &[]);
    for (method, path) in OPS {
        let (st, _) = call(
            &off,
            method,
            path,
            TOKEN,
            (method != "GET" && method != "DELETE").then(|| json!({})),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "{method} {path} without the switch"
        );
    }

    let (app, state) = app(&pool, &["scim", "gateway"]);
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = Arc::clone(&events);
    state
        .gateway()
        .expect("a dark gateway")
        .hub()
        .bus()
        .subscribe(
            "*",
            Arc::new(move |e| sink.lock().unwrap().push(e.to_json())),
        );
    let u = "/api/scim/v2/Users";

    // The bearer.
    let (st, body) = call(&app, "GET", u, "nope", None).await;
    assert_eq!(
        (st, body["detail"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("Invalid bearer token"))
    );
    let (st, body) = call(&app, "GET", u, TOKEN, None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["totalResults"], 2);
    assert_eq!(body["startIndex"], 1);
    let (_, page) = call(
        &app,
        "GET",
        &format!("{u}?startIndex=2&count=5"),
        TOKEN,
        None,
    )
    .await;
    assert_eq!(
        (page["totalResults"].as_i64(), page["startIndex"].as_i64()),
        (Some(1), Some(2))
    );
    let (st, _) = call(&app, "GET", &format!("{u}?count=abc"), TOKEN, None).await;
    assert_eq!(
        st,
        StatusCode::INTERNAL_SERVER_ERROR,
        "NaN limit is Postgres' error in Node"
    );

    // Body schemas run before the bearer check (Elysia), then 400/409/201/200.
    let (st, _) = call(&app, "POST", u, "nope", Some(json!({ "schemas": [] }))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let new = |name: &str| {
        json!({ "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"], "userName": name,
        "emails": [{ "value": "e@x" }, { "value": "p@x", "primary": true }] })
    };
    let (st, body) = call(&app, "POST", u, TOKEN, Some(new(" ~remote"))).await;
    assert_eq!(
        (st, body["scimType"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalidValue"))
    );
    let (st, body) = call(&app, "POST", u, TOKEN, Some(new("admin"))).await;
    assert_eq!(
        (st, body["scimType"].as_str()),
        (StatusCode::CONFLICT, Some("uniqueness"))
    );
    let (st, erin) = call(&app, "POST", u, TOKEN, Some(new("erin"))).await;
    assert_eq!(st, StatusCode::CREATED, "{erin}");
    assert_eq!(erin["emails"], json!([{ "value": "p@x", "primary": true }]));
    let erin_id = erin["id"].as_str().unwrap().to_owned();
    let (st, again) = call(&app, "POST", u, TOKEN, Some(new("erin"))).await;
    assert_eq!((st, &again["id"]), (StatusCode::OK, &erin["id"]));
    let (st, got) = call(&app, "GET", &format!("{u}/{erin_id}"), TOKEN, None).await;
    assert_eq!((st, got), (StatusCode::OK, erin.clone()));
    let (st, _) = call(&app, "GET", &format!("{u}/{UNKNOWN}"), TOKEN, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // PATCH: rename only the org's own account; carol is also in another org.
    let patch = |ops: Value| json!({ "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"], "Operations": ops });
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{u}/{erin_id}"),
        TOKEN,
        Some(patch(
            json!([{ "op": "Replace", "path": "userName", "value": "erin2" }]),
        )),
    )
    .await;
    assert_eq!(
        (st, body["userName"].as_str()),
        (StatusCode::OK, Some("erin2"))
    );
    let (st, _) = call(
        &app,
        "PATCH",
        &format!("{u}/{CAROL}"),
        TOKEN,
        Some(patch(
            json!([{ "op": "replace", "path": "emails", "value": [{ "value": "c@x" }] }]),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = call(
        &app,
        "PATCH",
        &format!("{u}/{erin_id}"),
        TOKEN,
        Some(json!({ "Operations": "x" })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // Alice holds a gateway connection; her deactivation closes it (4004).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let front = app.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            front.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    ws.send(WsMessage::Text(
        json!({"type": "auth", "method": "session_token", "clientType": "webchat",
            "clientVersion": "1.0.0", "credentials": {"token": "alice"}})
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(WsMessage::Text(t)))
                if serde_json::from_str::<Value>(&t).unwrap()["type"] == "auth_ok" =>
            {
                break;
            }
            Some(Ok(_)) => {}
            other => panic!("no auth_ok: {other:?}"),
        }
    }
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{u}/{ALICE}"),
        TOKEN,
        Some(patch(
            json!([{ "op": "replace", "path": "active", "value": false }]),
        )),
    )
    .await;
    assert_eq!(
        (st, &body["active"]),
        (StatusCode::OK, &json!(false)),
        "{body}"
    );
    let close = loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(WsMessage::Close(f))) => {
                break f.map(|f| (u16::from(f.code), f.reason.to_string()));
            }
            Some(Ok(_)) => {}
            other => panic!("socket ended without a close frame: {other:?}"),
        }
    };
    assert_eq!(close, Some((4004, "Account changed".to_owned())));
    server.abort();

    // The consequences in the database, as Node's `applyDeactivation` leaves them.
    let one = |sql: &str| {
        let sql = sql.to_owned();
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        one(&format!(
            "SELECT is_active::text || coalesce(deactivated_by, '') FROM users WHERE id = '{ALICE}'"
        ))
        .await,
        format!("falsescim:{ORG}")
    );
    assert_eq!(
        one(&format!(
            "SELECT count(*)::text FROM kv_store WHERE key IN ('{}', '{}')",
            session_cache_key("alice"),
            user_sessions_key(ALICE)
        ))
        .await,
        "0"
    );
    assert_eq!(
        one("SELECT ended_reason FROM impersonation_sessions").await,
        "target_inactive"
    );
    assert_eq!(
        one("SELECT status::text FROM background_jobs").await,
        "cancelled"
    );
    assert_eq!(one("SELECT string_agg(action::text || ':' || resource_type || ':' || user_id, ',' ORDER BY created_at)
         FROM audit_log WHERE resource_type IN ('user', 'impersonation_session', 'space')").await,
        // Node's order: the flag's row, then the impersonation, then the space.
        format!("user_updated:user:{ALICE},logout:impersonation_session:{ADMIN},space_updated:space:{ALICE}"));
    assert_eq!(
        one("SELECT details->>'reason' FROM audit_log WHERE action = 'space_updated'").await,
        "sponsor_deactivated"
    );
    // The membership stays while the account is the org's alone.
    assert_eq!(
        one(&format!(
            "SELECT count(*)::text FROM org_members WHERE user_id = '{ALICE}'"
        ))
        .await,
        "1"
    );

    // Re-activation by the same org's SCIM token is allowed; an admin's
    // deactivation is not undone by SCIM (409).
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{u}/{ALICE}"),
        TOKEN,
        Some(patch(
            json!([{ "op": "add", "path": "active", "value": true }]),
        )),
    )
    .await;
    assert_eq!(
        (st, &body["active"]),
        (StatusCode::OK, &json!(true)),
        "{body}"
    );
    exec(
        &pool,
        &format!(
            "UPDATE users SET is_active = false, deactivated_by = 'admin' WHERE id = '{ALICE}'"
        ),
    )
    .await;
    let (st, _) = call(
        &app,
        "PATCH",
        &format!("{u}/{ALICE}"),
        TOKEN,
        Some(patch(
            json!([{ "op": "replace", "path": "active", "value": true }]),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    // Carol belongs to another org: deactivation only removes this membership.
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{u}/{CAROL}"),
        TOKEN,
        Some(patch(
            json!([{ "op": "replace", "path": "active", "value": 0 }]),
        )),
    )
    .await;
    assert_eq!(
        (st, &body["active"]),
        (StatusCode::OK, &json!(false)),
        "{body}"
    );
    assert_eq!(
        one(&format!(
            "SELECT is_active::text FROM users WHERE id = '{CAROL}'"
        ))
        .await,
        "true"
    );

    // Groups, then DELETE: 204 without a body, the user row stays.
    let (st, groups) = call(&app, "GET", "/api/scim/v2/Groups", TOKEN, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        groups["Resources"][0]["id"],
        json!(format!("{ORG}:org_admin"))
    );
    assert_eq!(
        groups["Resources"][0]["members"],
        json!([]),
        "carol left the org"
    );
    let (st, body) = call(&app, "DELETE", &format!("{u}/{erin_id}"), TOKEN, None).await;
    assert_eq!((st, body), (StatusCode::NO_CONTENT, Value::Null));
    let (st, _) = call(&app, "DELETE", &format!("{u}/{erin_id}"), TOKEN, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(
        one(&format!(
            "SELECT is_active::text FROM users WHERE id = '{erin_id}'"
        ))
        .await,
        "false"
    );

    // SCIM itself publishes nothing on the hub (Node: no `publishEvent` on
    // this path); the hub only carries the gateway's own audit of the
    // connection: its auth, then its close by `onUserChanged`.
    let seen: Vec<(String, String)> = events
        .lock()
        .unwrap()
        .iter()
        .map(|e| {
            assert_eq!(
                (e["type"].as_str(), e["source"].as_str()),
                (Some("audit"), Some("gateway")),
                "{e}"
            );
            (
                e["payload"]["originalType"].as_str().unwrap().to_owned(),
                e["payload"]["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("gateway.auth.success".to_owned(), String::new()),
            (
                "gateway.connection.close".to_owned(),
                "Account changed".to_owned()
            )
        ]
    );

    pool.close().await;
    drop(pg);
}

/// Review fix: the deactivation expires the user's pending requests through
/// the process's shared manager, so the waiting agent is released and the
/// Hub carries Node's `permission.resolved` frame.
#[tokio::test]
async fn dark_scim_deactivation_releases_pending_permission_waits_on_the_hub() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let (app, state) = app(&pool, &["scim", "gateway"]);
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = Arc::clone(&events);
    state
        .gateway()
        .expect("a dark gateway")
        .hub()
        .bus()
        .subscribe(
            "*",
            Arc::new(move |e| sink.lock().unwrap().push(e.to_json())),
        );
    let pm = Arc::clone(state.gateway_handler().expect("a dispatcher").permissions());
    let request = pm
        .request_approval(ApprovalRequest {
            user_id: ALICE.into(),
            agent_id: "agent-1".into(),
            tool_id: "shell".into(),
            action: "execute".into(),
            args: json!({"command": "pwd"}),
            ..ApprovalRequest::default()
        })
        .await
        .unwrap();
    let waiter = {
        let pm = Arc::clone(&pm);
        let request = request.clone();
        tokio::spawn(async move {
            pm.wait_for_approval(&request, Some("agent-1"), None, None)
                .await
        })
    };

    let (st, body) = call(
        &app,
        "PATCH",
        &format!("/api/scim/v2/Users/{ALICE}"),
        TOKEN,
        Some(
            json!({ "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
            "Operations": [{ "op": "replace", "path": "active", "value": false }] }),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("the wait was released")
            .unwrap(),
        (false, None)
    );
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM permission_requests WHERE id = $1::uuid")
            .bind(&request)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "expired");
    let resolved: Vec<(Value, Value, Value)> = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "permission.resolved")
        .map(|e| {
            (
                e["source"].clone(),
                e["userId"].clone(),
                e["payload"].clone(),
            )
        })
        .collect();
    assert_eq!(
        resolved,
        [(
            json!("agent:agent-1"),
            json!(ALICE),
            json!({ "requestId": request, "status": "expired" })
        )]
    );

    pool.close().await;
    drop(pg);
}

const ADMIN_OPS: [(&str, &str); 3] = [
    ("GET", "/api/admin/users"),
    ("POST", "/api/admin/users"),
    ("PATCH", "/api/admin/users/x"),
];

/// The dark `admin` user writes (3j-3b-8g): `isAdmin` reconnects the user's
/// gateway sockets (4004, `onUserChanged`), `isActive: false` runs the user
/// lifecycle, neither publishes a Hub event of its own (Node calls no
/// `publishEvent` on these paths), and without the switch every op is Node's.
/// Byte parity is the conformance scenario `admin-recording`.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: proxying, CRUD, refusals, sockets, audit.
async fn dark_admin_user_writes_reconnect_sockets_and_stay_with_node_without_the_switch() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    session(&pool, "root", ADMIN).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO users (username, kind, remote_instance_id, remote_user_ref)
               VALUES ('~bob@peer', 'remote', 'peer', 'bob');
             INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
               VALUES ('{ADMIN}', 'admin-default', 'Default', 'admin-default', true, 'personal')"
        ),
    )
    .await;

    let (off, _) = app(&pool, &[]);
    for (method, path) in ADMIN_OPS {
        let (st, _) = call(
            &off,
            method,
            path,
            "root",
            (method != "GET").then(|| json!({})),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "{method} {path} without the switch"
        );
    }

    let (app, state) = app(&pool, &["admin", "gateway"]);
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = Arc::clone(&events);
    state
        .gateway()
        .expect("a dark gateway")
        .hub()
        .bus()
        .subscribe(
            "*",
            Arc::new(move |e| sink.lock().unwrap().push(e.to_json())),
        );
    let users = "/api/admin/users";

    // Refusals: a non-admin, the schema before the role, a reserved name.
    let (st, body) = call(&app, "GET", users, "alice", None).await;
    assert_eq!(
        (st, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("Admin access required"))
    );
    let (st, _) = call(&app, "POST", users, "alice", Some(json!({"password": "x"}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    for bad in [
        json!({"username": ""}),
        json!({"username": "d", "password": "short"}),
        json!({"username": "d", "email": null}),
    ] {
        let (st, _) = call(&app, "POST", users, "root", Some(bad.clone())).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let (st, body) = call(&app, "POST", users, "root", Some(json!({"username": "~x"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");

    // Create, then the duplicate (the unique index's 409).
    let (st, dave) = call(
        &app,
        "POST",
        users,
        "root",
        Some(json!({"username": "dave", "password": "longenough", "isActive": false})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{dave}");
    assert_eq!(
        (
            &dave["username"],
            &dave["isActive"],
            &dave["isAdmin"],
            &dave["installModels"],
            &dave["totpEnabled"],
            &dave["lastLoginAt"]
        ),
        (
            &json!("dave"),
            &json!(false),
            &json!(false),
            &json!(true),
            &json!(false),
            &Value::Null
        )
    );
    assert!(dave.get("passwordHash").is_none());
    let (st, _) = call(
        &app,
        "POST",
        users,
        "root",
        Some(json!({"username": "dave"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    // The list: local accounts only.
    let (st, list) = call(&app, "GET", users, "root", None).await;
    assert_eq!(st, StatusCode::OK);
    let mut names: Vec<&str> = list["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["username"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["admin", "alice", "carol", "dave"]);
    let remote: String = sqlx::query_scalar("SELECT id::text FROM users WHERE kind = 'remote'")
        .fetch_one(&pool)
        .await
        .unwrap();

    // PATCH refusals.
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{users}/{ADMIN}"),
        "root",
        Some(json!({"isAdmin": false})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    for id in [UNKNOWN, remote.as_str()] {
        let (st, body) = call(
            &app,
            "PATCH",
            &format!("{users}/{id}"),
            "root",
            Some(json!({"isAdmin": false})),
        )
        .await;
        assert_eq!(
            (st, &body["error"]),
            (StatusCode::NOT_FOUND, &json!("User not found"))
        );
    }

    // Alice holds a gateway connection; promoting her reconnects it (4004).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let front = app.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            front.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    ws.send(WsMessage::Text(
        json!({"type": "auth", "method": "session_token", "clientType": "webchat",
            "clientVersion": "1.0.0", "credentials": {"token": "alice"}})
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(WsMessage::Text(t)))
                if serde_json::from_str::<Value>(&t).unwrap()["type"] == "auth_ok" =>
            {
                break;
            }
            Some(Ok(_)) => {}
            other => panic!("no auth_ok: {other:?}"),
        }
    }
    // An unchanged flag reconnects nobody; the email edit is still applied.
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{users}/{ALICE}"),
        "root",
        Some(json!({"isAdmin": false, "email": "a@x.test"})),
    )
    .await;
    assert_eq!(
        (st, &body["email"]),
        (StatusCode::OK, &json!("a@x.test")),
        "{body}"
    );
    // A round trip proves the unchanged flag did not queue a close frame.
    // The later promotion alone cannot distinguish which PATCH closed it.
    ws.send(WsMessage::Ping(vec![1, 2, 3].into()))
        .await
        .unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(WsMessage::Pong(bytes))) => {
                assert_eq!(bytes.as_ref(), &[1, 2, 3]);
                break;
            }
            Some(Ok(WsMessage::Text(_))) => {}
            other => panic!("unchanged admin flag closed the socket: {other:?}"),
        }
    }
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{users}/{ALICE}"),
        "root",
        Some(json!({"isAdmin": true})),
    )
    .await;
    assert_eq!(
        (st, &body["isAdmin"]),
        (StatusCode::OK, &json!(true)),
        "{body}"
    );
    let close = loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(WsMessage::Close(f))) => {
                break f.map(|f| (u16::from(f.code), f.reason.to_string()));
            }
            Some(Ok(_)) => {}
            other => panic!("socket ended without a close frame: {other:?}"),
        }
    };
    assert_eq!(close, Some((4004, "Account changed".to_owned())));
    server.abort();

    // Deactivation runs the lifecycle: Alice's sessions are revoked.
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{users}/{ALICE}"),
        "root",
        Some(json!({"isActive": false, "installModels": false})),
    )
    .await;
    assert_eq!(
        (st, &body["isActive"], &body["installModels"]),
        (StatusCode::OK, &json!(false), &json!(false)),
        "{body}"
    );
    assert!(body.get("warnings").is_none(), "{body}");
    let one = |sql: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        one(format!(
            "SELECT coalesce(deactivated_by, '') FROM users WHERE id = '{ALICE}'"
        ))
        .await,
        "admin"
    );
    assert_eq!(
        one(format!(
            "SELECT count(*)::text FROM kv_store WHERE key = '{}'",
            user_sessions_key(ALICE)
        ))
        .await,
        "0"
    );

    // The audit rows, in Node's order and shape.
    let audits = one(format!(
        "SELECT json_agg(json_build_object('a', action, 'by', user_id, 'd', details) ORDER BY created_at, id)::text
         FROM audit_log WHERE resource_type = 'user' AND action IN ('user_created', 'user_updated')
           AND (resource_id = '{ALICE}' OR details->>'username' = 'dave')"
    ))
    .await;
    let audits: Vec<Value> = serde_json::from_str(&audits).unwrap();
    let shapes: Vec<(Value, Value)> = audits
        .iter()
        .map(|a| (a["a"].clone(), a["d"]["changes"].clone()))
        .collect();
    assert_eq!(
        shapes,
        [
            (json!("user_created"), Value::Null),
            (json!("user_updated"), json!(["email", "isAdmin"])),
            (json!("user_updated"), json!(["isAdmin"])),
            // `setUserActive`'s own row, then the handler's.
            (json!("user_updated"), Value::Null),
            (json!("user_updated"), json!(["installModels", "isActive"])),
        ],
        "{audits:?}"
    );
    assert_eq!(
        audits[0]["d"],
        json!({"username": "dave", "isAdmin": false, "byAdmin": ADMIN})
    );
    assert_eq!(audits[4]["d"]["targetUser"], "alice");
    assert!(audits.iter().all(|a| a["by"] == ADMIN));

    // No Hub publication of its own: only the gateway's audit of the socket.
    let seen: Vec<(String, String)> = events
        .lock()
        .unwrap()
        .iter()
        .map(|e| {
            assert_eq!(
                (e["type"].as_str(), e["source"].as_str()),
                (Some("audit"), Some("gateway")),
                "{e}"
            );
            (
                e["payload"]["originalType"].as_str().unwrap().to_owned(),
                e["payload"]["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("gateway.auth.success".to_owned(), String::new()),
            (
                "gateway.connection.close".to_owned(),
                "Account changed".to_owned()
            )
        ]
    );
    pool.close().await;
    drop(pg);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn dark_admin_boundaries_reject_writes_and_preserve_replayed_state() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    session(&pool, "root", ADMIN).await;
    exec(
        &pool,
        &format!("INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
                  VALUES ('{ADMIN}', 'admin-default', 'Default', 'admin-default', true, 'personal')"),
    ).await;
    let (app, _) = app(&pool, &["admin"]);
    let users = "/api/admin/users";
    let target = format!("{users}/{ALICE}");
    let snapshot = || async {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT (SELECT json_agg(u ORDER BY id)::text FROM users u),
                    (SELECT count(*) FROM audit_log WHERE resource_type = 'user' AND action IN ('user_created', 'user_updated'))",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = snapshot().await;

    // Valid schemas must reach auth; rejected writes leave users and audit untouched.
    for (token, expected) in [
        ("missing-session", StatusCode::UNAUTHORIZED),
        ("alice", StatusCode::FORBIDDEN),
    ] {
        for (method, path, body) in [
            ("GET", users.to_owned(), None),
            (
                "POST",
                users.to_owned(),
                Some(json!({"username": "denied"})),
            ),
            ("PATCH", target.clone(), Some(json!({"email": "denied"}))),
        ] {
            let (st, _) = call(&app, method, &path, token, body).await;
            assert_eq!(st, expected, "{method} {token}");
        }
    }
    for body in [
        Value::Null,
        json!([]),
        json!({"username": "x".repeat(65)}),
        json!({"username": "😀".repeat(33)}),
        json!({"username": "x", "isAdmin": "true"}),
        json!({"username": "x", "isActive": null}),
        json!({"username": "x", "installModels": 0}),
    ] {
        let (st, _) = call(&app, "POST", users, "root", Some(body.clone())).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    for body in [
        json!({"email": null}),
        json!({"password": "1234567"}),
        json!({"isAdmin": 1}),
        json!({"isActive": "false"}),
        json!({"installModels": null}),
    ] {
        let (st, _) = call(&app, "PATCH", &target, "root", Some(body.clone())).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    for body in [
        json!({"isActive": false, "email": "must-not-write"}),
        json!({"isAdmin": false, "installModels": false}),
    ] {
        let (st, body) = call(
            &app,
            "PATCH",
            &format!("{users}/{ADMIN}"),
            "root",
            Some(body),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["error"],
            "You cannot demote or disable yourself. Use a different admin account."
        );
    }
    let (st, _) = call(
        &app,
        "POST",
        users,
        "root",
        Some(json!({"username": "\u{feff} ~remote"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        snapshot().await,
        before,
        "rejected requests mutated users or audit"
    );

    // Inclusive upper bound, non-BMP UTF-16 bound, and omitted-password defaults.
    for name in ["x".repeat(64), "😀".repeat(32)] {
        let (st, user) = call(&app, "POST", users, "root", Some(json!({"username": name}))).await;
        assert_eq!(st, StatusCode::OK, "{user}");
        assert_eq!(user["isActive"], true);
        assert_eq!(user["isAdmin"], false);
        assert_eq!(user["installModels"], true);
        assert!(user["email"].is_null());
        let hash: Option<String> =
            sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1::uuid")
                .bind(user["id"].as_str().unwrap())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(hash.is_none());
        assert!(user.get("passwordHash").is_none());
    }

    // Empty PATCH preserves timestamps and fields, while auditing an empty change list.
    let before_user: String =
        sqlx::query_scalar("SELECT row_to_json(u)::text FROM users u WHERE id = $1::uuid")
            .bind(ALICE)
            .fetch_one(&pool)
            .await
            .unwrap();
    let (st, _) = call(&app, "PATCH", &target, "root", Some(json!({}))).await;
    assert_eq!(st, StatusCode::OK);
    let after_user: String =
        sqlx::query_scalar("SELECT row_to_json(u)::text FROM users u WHERE id = $1::uuid")
            .bind(ALICE)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after_user, before_user);
    let empty_changes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE resource_id = $1 AND details->'changes' = '[]'::jsonb"
    ).bind(ALICE).fetch_one(&pool).await.unwrap();
    assert_eq!(empty_changes, 1);

    // Eight-character password succeeds, stays private, and works after hashing.
    let (st, user) = call(
        &app,
        "PATCH",
        &target,
        "root",
        Some(json!({"password": "12345678", "email": "", "installModels": false})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{user}");
    assert_eq!(user["email"], "");
    assert_eq!(user["installModels"], false);
    assert!(user.get("passwordHash").is_none());
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1::uuid")
        .bind(ALICE)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(octipus_security::password::verify_password(
        "12345678", &hash
    ));
    assert!(!octipus_security::password::verify_password(
        "12345679", &hash
    ));

    // Replayed flags must not repeat lifecycle work. Admin can restore SCIM-disabled users.
    exec(
        &pool,
        &format!(
            "UPDATE users SET is_active = false, deactivated_by = 'scim:{ORG}' WHERE id = '{ALICE}'"
        ),
    )
    .await;
    for active in [false, false, true, true] {
        let (st, user) = call(
            &app,
            "PATCH",
            &target,
            "root",
            Some(json!({"isActive": active})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{user}");
        assert_eq!(user["isActive"], active);
        assert!(user.get("warnings").is_none(), "{user}");
        let by: Option<String> =
            sqlx::query_scalar("SELECT deactivated_by FROM users WHERE id = $1::uuid")
                .bind(ALICE)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(by.as_deref(), if active { None } else { Some("admin") });
    }
    let lifecycle_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE resource_id = $1 AND details->>'source' = 'admin'",
    )
    .bind(ALICE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(lifecycle_rows, 2, "claim and reactivation only");

    // Observational benchmark: assert responses, never a flaky timing threshold.
    let started = std::time::Instant::now();
    for _ in 0..20 {
        let (st, list) = call(&app, "GET", users, "root", None).await;
        assert_eq!(st, StatusCode::OK);
        let entries = list["users"].as_array().unwrap();
        assert_eq!(entries.len(), 5);
        assert!(entries.iter().all(|u| u.get("passwordHash").is_none()));
    }
    println!(
        "admin authenticated list: 20 reads in {:?}",
        started.elapsed()
    );
    pool.close().await;
    drop(pg);
}

const GROUP: &str = "6a6a6a6a-0000-4000-8000-000000000001";

/// The rest of admin.ts (ac4f80c9): quotas (and the front's rate-limit cap
/// cache), spend budgets with their statuses, a user's workspaces, group
/// channels (a bound channel's removal ends its space binding and takes its
/// budget), notification destinations and a native impersonation window.
#[tokio::test]
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // One database: every remaining admin.ts op.
async fn dark_admin_console_rest_matches_node_and_stays_with_node_without_the_switch() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    session(&pool, "root", ADMIN).await;
    exec(
        &pool,
        &format!(
            "UPDATE impersonation_sessions SET ended_at = now(), ended_reason = 'explicit';
             INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
               VALUES ('{ADMIN}', 'admin-default', 'Default', 'admin-default', true, 'personal');
             INSERT INTO group_channels (id, channel_type, channel_id, label, owner_user_id, workspace_id)
               VALUES ('{GROUP}', 'slack', 'C1', '#release', '{ALICE}', '{SPACE}');
             INSERT INTO settings (key, value, value_type, category)
               VALUES ('modules.enabled', '[\"channels\"]', 'json', 'modules');"
        ),
    )
    .await;

    let ops = [
        ("GET", "/api/admin/quotas".to_owned()),
        ("PATCH", format!("/api/admin/quotas/{ALICE}")),
        ("PUT", "/api/admin/spend-budgets".to_owned()),
        ("DELETE", format!("/api/admin/group-channels/{GROUP}")),
        ("POST", "/api/admin/notification-destinations".to_owned()),
        ("POST", format!("/api/admin/impersonate/{ALICE}")),
        ("GET", "/api/admin/impersonate".to_owned()),
    ];
    let (off, _) = app(&pool, &[]);
    for (method, path) in &ops {
        let body = (*method != "GET" && *method != "DELETE").then(|| json!({}));
        let (st, _) = call(&off, method, path, "root", body).await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "{method} {path} without the switch"
        );
    }

    let (app, _) = app(&pool, &["admin"]);
    for (method, path) in &ops {
        let body = (*method != "GET" && *method != "DELETE").then(|| json!({}));
        let (st, res) = call(&app, method, path, "alice", body).await;
        // A schema failure (422) precedes the admin check, as in Node.
        assert!(
            st == StatusCode::FORBIDDEN || st == StatusCode::UNPROCESSABLE_ENTITY,
            "{method} {path} as a member: {st} {res}"
        );
    }

    // ── Quotas ──
    let one = format!("/api/admin/quotas/{ALICE}");
    let (st, q) = call(&app, "GET", &one, "root", None).await;
    assert_eq!(st, StatusCode::OK, "{q}");
    assert_eq!(q["quota"]["overrides"]["maxConcurrentAgents"], json!(false));
    assert_eq!(q["usage"]["concurrentAgents"], json!(0));
    let (st, _) = call(
        &app,
        "GET",
        &format!("/api/admin/quotas/{UNKNOWN}"),
        "root",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, e) = call(
        &app,
        "PATCH",
        &one,
        "root",
        Some(json!({ "maxTokensPerDay": 0 })),
    )
    .await;
    assert_eq!(
        (st, e),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "maxTokensPerDay must be a positive integer or null" })
        )
    );
    let (st, _) = call(
        &app,
        "PATCH",
        &one,
        "root",
        Some(json!({ "maxTokensPerDay": "1" })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, row) = call(
        &app,
        "PATCH",
        &one,
        "root",
        Some(json!({ "maxConcurrentAgents": 2, "x": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{row}");
    assert_eq!(
        (
            row["maxConcurrentAgents"].clone(),
            row["maxTokensPerDay"].clone()
        ),
        (json!(2), Value::Null)
    );
    // A second patch keeps the stored value it does not name; null clears.
    let (_, row) = call(
        &app,
        "PATCH",
        &one,
        "root",
        Some(json!({ "maxTokensPerDay": 500, "maxApiCallsPerMinute": null })),
    )
    .await;
    assert_eq!(
        (
            row["maxConcurrentAgents"].clone(),
            row["maxTokensPerDay"].clone()
        ),
        (json!(2), json!(500))
    );
    let (_, q) = call(&app, "GET", &one, "root", None).await;
    assert_eq!(q["quota"]["maxConcurrentAgents"], json!(2));
    assert_eq!(
        q["quota"]["overrides"]["maxApiCallsPerMinute"],
        json!(false)
    );
    let changes: Vec<String> = sqlx::query_scalar(
        "SELECT (details->'changes')::text FROM audit_log WHERE resource_type = 'user_quota' ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        changes,
        [
            r#"["maxConcurrentAgents", "x"]"#,
            r#"["maxTokensPerDay", "maxApiCallsPerMinute"]"#
        ]
    );
    let (st, c) = call(&app, "DELETE", &one, "root", None).await;
    assert_eq!((st, c), (StatusCode::OK, json!({ "cleared": true })));
    let (st, _) = call(&app, "DELETE", &one, "root", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (_, list) = call(&app, "GET", "/api/admin/quotas", "root", None).await;
    assert_eq!(
        list["quotas"].as_array().unwrap().len(),
        3,
        "local users only"
    );

    // ── Spend budgets ──
    let put = |b: Value| call(&app, "PUT", "/api/admin/spend-budgets", "root", Some(b));
    let (st, e) =
        put(json!({ "userId": ALICE, "scopeKind": "role", "period": "day", "limitUsd": 5 })).await;
    assert_eq!(
        (st, e),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "scopeRef is required for a role budget" })
        )
    );
    let (st, e) =
        put(json!({ "userId": ALICE, "scopeKind": "user", "period": "day", "limitUsd": 0 })).await;
    assert_eq!(
        (st, e["error"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!("limitUsd must be a positive number")
        )
    );
    let (st, e) = put(json!({ "userId": ALICE, "scopeKind": "group_channel", "scopeRef": UNKNOWN, "period": "day", "limitUsd": 5 })).await;
    assert_eq!(
        (st, e["error"].clone()),
        (StatusCode::NOT_FOUND, json!("Group channel not found"))
    );
    let (st, b) = put(json!({ "userId": ALICE, "scopeKind": "user", "period": "month", "limitUsd": 5.5, "warnRatio": 0.5 })).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        (
            b["limitUsd"].clone(),
            b["warnRatio"].clone(),
            b["scopeRef"].clone()
        ),
        (json!("5.5"), json!(0.5), Value::Null)
    );
    let (_, again) =
        put(json!({ "userId": ALICE, "scopeKind": "user", "period": "month", "limitUsd": 6 }))
            .await;
    assert_eq!(
        (again["id"].clone(), again["warnRatio"].clone()),
        (b["id"].clone(), json!(0.5)),
        "upsert keeps the warn ratio"
    );
    // Filed under the channel's owner, whoever the request names.
    let (_, g) = put(json!({ "userId": CAROL, "scopeKind": "group_channel", "scopeRef": format!(" {GROUP} "), "period": "day", "limitUsd": 1 })).await;
    assert_eq!(
        (g["userId"].clone(), g["scopeRef"].clone()),
        (json!(ALICE), json!(GROUP))
    );
    exec(
        &pool,
        &format!(
            "INSERT INTO cost_log (user_id, model_name, input_tokens, output_tokens, total_cost)
           VALUES ('{ALICE}', 'm', 1, 1, 0.75)"
        ),
    )
    .await;
    let (st, l) = call(
        &app,
        "GET",
        &format!("/api/admin/spend-budgets?userId={ALICE}"),
        "root",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{l}");
    assert_eq!(l["budgets"].as_array().unwrap().len(), 2);
    let statuses = l["statuses"].as_array().unwrap();
    assert_eq!(
        statuses[0]["scopeKind"],
        json!("user"),
        "user before group_channel"
    );
    assert_eq!(
        (
            statuses[0]["spentUsd"].clone(),
            statuses[0]["percent"].clone(),
            statuses[0]["state"].clone()
        ),
        (json!(0.75), json!(12.5), json!("ok"))
    );
    assert_eq!(
        (
            statuses[1]["scopeName"].clone(),
            statuses[1]["spentUsd"].clone()
        ),
        (json!("#release"), json!(0))
    );
    let (st, _) = call(
        &app,
        "GET",
        "/api/admin/spend-budgets?userId=x",
        "root",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    exec(
        &pool,
        "UPDATE spend_budgets SET paused_at = now() WHERE scope_kind = 'user'",
    )
    .await;
    let id = b["id"].as_str().unwrap();
    let (st, r) = call(
        &app,
        "POST",
        &format!("/api/admin/spend-budgets/{id}/resume"),
        "root",
        None,
    )
    .await;
    assert_eq!((st, r["pausedAt"].clone()), (StatusCode::OK, Value::Null));
    let (st, d) = call(
        &app,
        "DELETE",
        &format!("/api/admin/spend-budgets/{id}"),
        "root",
        None,
    )
    .await;
    assert_eq!((st, d), (StatusCode::OK, json!({ "deleted": true })));
    let (st, _) = call(
        &app,
        "DELETE",
        &format!("/api/admin/spend-budgets/{id}"),
        "root",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, w) = call(
        &app,
        "GET",
        &format!("/api/admin/users/{ALICE}/workspaces"),
        "root",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(w["workspaces"][0]["isDefault"], json!(true));
    let (st, _) = call(&app, "GET", "/api/admin/users/x/workspaces", "root", None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // ── Group channels ──
    let gpath = format!("/api/admin/group-channels/{GROUP}");
    let (_, gl) = call(&app, "GET", "/api/admin/group-channels", "root", None).await;
    let view = &gl["groupChannels"][0];
    assert_eq!(
        (view["ownerName"].clone(), view["spaceName"].clone()),
        (json!("alice"), json!("Team"))
    );
    assert_eq!(view["budgets"][0]["limitUsd"], json!(1));
    let (st, e) = call(
        &app,
        "PATCH",
        &gpath,
        "root",
        Some(json!({ "quietHoursStart": 1 })),
    )
    .await;
    assert_eq!(
        (st, e["error"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!("Set both quiet-hour bounds, or clear both")
        )
    );
    let (st, e) = call(
        &app,
        "PATCH",
        &gpath,
        "root",
        Some(json!({ "timezone": "Mars/Base" })),
    )
    .await;
    assert_eq!(
        (st, e["error"].clone()),
        (StatusCode::BAD_REQUEST, json!("Unknown time zone"))
    );
    let (st, e) = call(&app, "PATCH", &gpath, "root", Some(json!({}))).await;
    assert_eq!(
        (st, e["error"].clone()),
        (StatusCode::BAD_REQUEST, json!("Nothing to change"))
    );
    let (st, _) = call(
        &app,
        "PATCH",
        &gpath,
        "root",
        Some(json!({ "ownerUserId": ADMIN })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, p) = call(&app, "PATCH", &gpath, "root", Some(json!({ "mode": "listen", "timezone": "Europe/Berlin", "quietHoursStart": 22, "quietHoursEnd": 6 }))).await;
    assert_eq!(st, StatusCode::OK, "{p}");
    assert_eq!(
        (
            p["groupChannel"]["mode"].clone(),
            p["groupChannel"]["quietHoursEnd"].clone()
        ),
        (json!("listen"), json!(6))
    );
    let (st, d) = call(&app, "DELETE", &gpath, "root", None).await;
    assert_eq!((st, d), (StatusCode::OK, json!({ "deleted": true })));
    let (st, _) = call(&app, "DELETE", &gpath, "root", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM spend_budgets WHERE scope_kind = 'group_channel'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0, "the channel's budget goes with it");
    let audits: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT action::text, workspace_id::text, details::text FROM audit_log
         WHERE resource_type = 'group_channel' ORDER BY created_at, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audits.len(), 3, "{audits:?}");
    assert!(
        audits[0].2.contains(r#""settings": {"mode": "listen""#),
        "{audits:?}"
    );
    assert_eq!(audits[1].0, "space_updated");
    assert_eq!(audits[1].1.as_deref(), Some(SPACE));
    assert!(audits[1].2.contains(r#""reason": "channel_removed""#));
    assert!(
        audits[2].2.contains(r#""deleted": true"#) && audits[2].2.contains(r#""byAdmin": true"#)
    );

    // ── Notification destinations ──
    let dest = "/api/admin/notification-destinations";
    let (st, e) = call(
        &app,
        "POST",
        dest,
        "root",
        Some(json!({ "channelType": "irc", "channelId": "x" })),
    )
    .await;
    assert_eq!(
        (st, e["error"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!(
                "channelType must be one of telegram, slack, discord, mattermost, teams, whatsapp"
            )
        )
    );
    let (st, e) = call(
        &app,
        "POST",
        dest,
        "root",
        Some(json!({ "channelType": "slack", "channelId": "  " })),
    )
    .await;
    assert_eq!(
        (st, e["error"].clone()),
        (StatusCode::BAD_REQUEST, json!("channelId is required"))
    );
    let (st, e) = call(
        &app,
        "POST",
        dest,
        "root",
        Some(json!({ "channelType": "slack", "channelId": "C", "orgId": UNKNOWN })),
    )
    .await;
    assert_eq!(
        (st, e["error"].clone()),
        (StatusCode::NOT_FOUND, json!("Organization not found"))
    );
    let (st, made) = call(
        &app,
        "POST",
        dest,
        "root",
        Some(json!({ "channelType": " Slack ", "channelId": " C0 ", "label": "  " })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{made}");
    assert_eq!(
        (
            made["channelType"].clone(),
            made["channelId"].clone(),
            made["label"].clone(),
            made["createdBy"].clone()
        ),
        (json!("slack"), json!("C0"), Value::Null, json!(ADMIN))
    );
    let (st, _) = call(
        &app,
        "POST",
        dest,
        "root",
        Some(json!({ "channelType": "slack", "channelId": "C0" })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let (_, all) = call(&app, "GET", dest, "root", None).await;
    assert_eq!(all["destinations"].as_array().unwrap().len(), 1);
    let did = made["id"].as_str().unwrap();
    let (st, _) = call(&app, "DELETE", &format!("{dest}/{did}"), "root", None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(&app, "DELETE", &format!("{dest}/{did}"), "root", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // ── Impersonation ──
    let (st, e) = call(
        &app,
        "POST",
        &format!("/api/admin/impersonate/{ADMIN}"),
        "root",
        None,
    )
    .await;
    assert_eq!(
        (st, e["error"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!("Cannot impersonate yourself")
        )
    );
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/admin/impersonate/{UNKNOWN}"),
        "root",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/admin/impersonate/{CAROL}"),
        "root",
        Some(json!({ "reason": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, e) = call(&app, "POST", "/api/admin/impersonate/stop", "root", None).await;
    assert_eq!(
        (st, e["error"].clone()),
        (
            StatusCode::NOT_FOUND,
            json!("No active impersonation session")
        )
    );
    let (st, s) = call(
        &app,
        "POST",
        &format!("/api/admin/impersonate/{CAROL}"),
        "root",
        Some(json!({ "reason": "check" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{s}");
    assert_eq!(s["targetUsername"], json!("carol"));
    let (st, _) = call(&app, "GET", "/api/admin/impersonate", "root", None).await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "the actor's token has the non-admin target's privileges"
    );
    let logins: Vec<(String, String)> = sqlx::query_as(
        "SELECT user_id, details::text FROM audit_log WHERE resource_type = 'impersonation_session' ORDER BY created_at, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        logins.iter().map(|(u, _)| u.as_str()).collect::<Vec<_>>(),
        [ADMIN, CAROL]
    );
    assert!(logins[0].1.contains(r#""reason": "check""#) && logins[0].1.contains("expiresAt"));
    let (st, stopped) = call(&app, "POST", "/api/admin/impersonate/stop", "root", None).await;
    assert_eq!(
        (st, stopped["stopped"].clone()),
        (StatusCode::OK, json!(true))
    );
    let audit = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let rows: Vec<(String, bool)> = sqlx::query_as(
                "SELECT user_id, details ? 'mirroredFromTarget' FROM audit_log
                 WHERE action = 'api_request' AND details->>'path' = '/api/admin/impersonate/stop'
                   AND details->'impersonate'->>'actorUserId' = $1
                   AND details->'impersonate'->>'targetUserId' = $2
                 ORDER BY user_id",
            )
            .bind(ADMIN)
            .bind(CAROL)
            .fetch_all(&pool)
            .await
            .unwrap();
            if rows.len() == 2 {
                break rows;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(audit, [(CAROL.to_owned(), false), (ADMIN.to_owned(), true)]);
    let (st, list) = call(&app, "GET", "/api/admin/impersonate?limit=1", "root", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["ipAddress"], json!("127.0.0.1"));
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn native_impersonation_protects_preferences_and_audits_both_users() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    session(&pool, "root", ADMIN).await;
    exec(
        &pool,
        &format!(
            "UPDATE users SET preferences = '{{
                \"timezone\": \"Europe/Berlin\", \"timezoneSource\": \"user\", \"distillNudge\": true
             }}' WHERE id = '{CAROL}'"
        ),
    )
    .await;
    let (app, _) = app(&pool, &["admin", "auth"]);
    let (status, _) = call(
        &app,
        "POST",
        &format!("/api/admin/impersonate/{CAROL}"),
        "root",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, me) = call(&app, "GET", "/api/auth/me", "root", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["id"], CAROL);
    assert_eq!(me["isAdmin"], false);
    assert_eq!(me["actorUserId"], ADMIN);
    assert_eq!(me["actorUsername"], "admin");

    for (path, body) in [
        (
            "/api/auth/timezone",
            json!({ "timezone": "UTC", "source": "user" }),
        ),
        ("/api/auth/distill-nudge", json!({ "enabled": false })),
    ] {
        let (status, response) = call(&app, "PUT", path, "root", Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            response,
            json!({ "error": "Not available while acting as another user." })
        );
    }

    let preferences: String =
        sqlx::query_scalar("SELECT preferences::text FROM users WHERE id = $1::uuid")
            .bind(CAROL)
            .fetch_one(&pool)
            .await
            .unwrap();
    let preferences: Value = serde_json::from_str(&preferences).unwrap();
    assert_eq!(preferences["timezone"], "Europe/Berlin");
    assert_eq!(preferences["distillNudge"], true);

    let audit = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let rows: Vec<(String, i32, bool)> = sqlx::query_as(
                "SELECT user_id, (details->>'status')::int, details ? 'mirroredFromTarget'
                 FROM audit_log
                 WHERE action = 'api_request' AND details->>'path' = '/api/auth/timezone'
                   AND details->'impersonate'->>'actorUserId' = $1
                   AND details->'impersonate'->>'targetUserId' = $2
                 ORDER BY user_id",
            )
            .bind(ADMIN)
            .bind(CAROL)
            .fetch_all(&pool)
            .await
            .unwrap();
            if rows.len() == 2 {
                break rows;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        audit,
        [
            (CAROL.to_owned(), 403, false),
            (ADMIN.to_owned(), 403, true)
        ]
    );

    let (status, _) = call(&app, "POST", "/api/admin/impersonate/stop", "root", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, me) = call(&app, "GET", "/api/auth/me", "root", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["id"], ADMIN);
    assert_eq!(me["actorUserId"], Value::Null);
    assert_eq!(me["actorUsername"], Value::Null);

    pool.close().await;
    drop(pg);
}

/// Boundary rejections must leave both stored state and mutation audits alone.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn dark_admin_rest_boundaries_preserve_state_and_audits() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    session(&pool, "root", ADMIN).await;
    exec(
        &pool,
        &format!(
            "UPDATE impersonation_sessions SET ended_at = now();
             INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
               VALUES ('{ADMIN}', 'admin-default', 'Default', 'admin-default', true, 'personal');
             INSERT INTO settings (key, value, value_type, category)
               VALUES ('modules.enabled', '[\"channels\"]', 'json', 'modules')"
        ),
    )
    .await;
    let (app, _) = app(&pool, &["admin"]);
    let quota = format!("/api/admin/quotas/{ALICE}");
    let (status, original) = call(
        &app,
        "PATCH",
        &quota,
        "root",
        Some(json!({ "maxConcurrentAgents": 1, "maxTokensPerDay": 2_147_483_647 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{original}");
    for key in [
        "maxConcurrentAgents",
        "maxTokensPerDay",
        "maxApiCallsPerMinute",
    ] {
        for value in [json!(-1), json!(0), json!(1.5), json!("1"), json!(true)] {
            let expected = if value.is_number() {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            let (status, body) =
                call(&app, "PATCH", &quota, "root", Some(json!({ key: value }))).await;
            assert_eq!(status, expected, "{key}={value}: {body}");
        }
    }
    // Schema-valid overflow reaches Postgres, but must not partially update.
    let (status, _) = call(
        &app,
        "PATCH",
        &quota,
        "root",
        Some(json!({
            "maxConcurrentAgents": 3, "maxTokensPerDay": 2_147_483_648_i64
        })),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let stored: (i32, i32) = sqlx::query_as(
        "SELECT max_concurrent_agents, max_tokens_per_day FROM user_quotas WHERE user_id = $1::uuid"
    ).bind(ALICE).fetch_one(&pool).await.unwrap();
    assert_eq!(stored, (1, i32::MAX));
    let quota_audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE resource_type = 'user_quota'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(quota_audits, 1);

    let budget_path = "/api/admin/spend-budgets";
    let budget = |ratio: Value| {
        json!({
            "userId": ALICE, "scopeKind": "user", "period": "day",
            "limitUsd": 2, "warnRatio": ratio
        })
    };
    let (status, saved) = call(&app, "PUT", budget_path, "root", Some(budget(json!(1)))).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["warnRatio"], 1);
    for ratio in [json!(-0.1), json!(0), json!(1.01), json!(null), json!("1")] {
        let expected = if ratio.is_number() {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNPROCESSABLE_ENTITY
        };
        let (status, body) = call(
            &app,
            "PUT",
            budget_path,
            "root",
            Some(budget(ratio.clone())),
        )
        .await;
        assert_eq!(status, expected, "ratio={ratio}: {body}");
    }
    let stored: (String, f32) =
        sqlx::query_as("SELECT limit_usd::text, warn_ratio FROM spend_budgets WHERE id = $1::uuid")
            .bind(saved["id"].as_str().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, ("2".into(), 1.0));
    let budget_audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE resource_type = 'spend_budget'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(budget_audits, 1);

    let destinations = "/api/admin/notification-destinations";
    let boundary =
        json!({ "channelType": "slack", "channelId": "C-boundary", "label": "😀".repeat(100) });
    // Valid write denied to ordinary members; no record or mutation audit.
    let (status, _) = call(&app, "POST", destinations, "alice", Some(boundary.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, saved) = call(&app, "POST", destinations, "root", Some(boundary)).await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["label"], "😀".repeat(100));
    for (field, value) in [
        ("label", "😀".repeat(101)),
        ("channelId", "x".repeat(513)),
        ("channelType", "x".repeat(33)),
    ] {
        let mut body = json!({ "channelType": "slack", "channelId": "C-rejected" });
        body[field] = json!(value);
        let (status, reply) = call(&app, "POST", destinations, "root", Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {reply}");
    }
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM notification_destinations),
                (SELECT count(*) FROM audit_log WHERE resource_type = 'notification_destination')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));

    // Observe authenticated route cost without a flaky wall-clock assertion.
    let started = std::time::Instant::now();
    for _ in 0..20 {
        let (status, body) = call(&app, "GET", &quota, "root", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["quota"]["maxConcurrentAgents"], 1);
    }
    println!(
        "Admin authenticated quota: 20 reads in {:?}",
        started.elapsed()
    );
    pool.close().await;
    drop(pg);
}

/// Who leaves an organization by SCIM loses the choices of its skills and is
/// told, as when an administrator removes them.
#[tokio::test]
async fn scim_takes_the_choices_of_the_organizations_skills_along() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skills (id, name, description, org_id) VALUES ('ours', 'Ours', 'd', '{ORG}'), ('theirs', 'Theirs', 'd', '{OTHER_ORG}');
             INSERT INTO skill_selections (user_id, skill_id, mode) VALUES
               ('{CAROL}', 'ours', 'always'), ('{CAROL}', 'theirs', 'always'), ('{ALICE}', 'ours', 'always');"
        ),
    )
    .await;
    let (app, _) = app(&pool, &["scim"]);
    let uri = format!("/api/scim/v2/Users/{CAROL}");
    let (status, body) = call(&app, "DELETE", &uri, TOKEN, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let left: Vec<(String, String)> =
        sqlx::query_as("SELECT user_id, skill_id FROM skill_selections ORDER BY 2")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        left,
        [
            (ALICE.to_owned(), "ours".to_owned()),
            (CAROL.to_owned(), "theirs".to_owned())
        ]
    );
    let told: Vec<(String, String)> =
        sqlx::query_as("SELECT user_id::text, title FROM notifications")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        told,
        [(
            CAROL.to_owned(),
            "The skill \"Ours\" is no longer available to you".to_owned()
        )]
    );
    pool.close().await;
    drop(pg);
}
