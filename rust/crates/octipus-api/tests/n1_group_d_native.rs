//! N1 group (d) against the tracked contract and a router without a Node peer.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::common;

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode, header};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, native_route_table, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const GROUPS: [&str; 4] = ["channels", "documents", "scan-folders", "media"];
const OWNER: &str = "91aae777-e3dd-4128-ab23-a7975c6383d9";
const OTHER: &str = "8f00ed44-20ab-4392-a3b6-a6075552864d";

#[test]
fn native_mounts_cover_group_d_contract() {
    let contract: Value =
        serde_json::from_str(include_str!("../../../../contract/openapi.json")).unwrap();
    let mut expected = BTreeSet::new();
    for (path, methods) in contract["paths"].as_object().unwrap() {
        for (method, operation) in methods.as_object().unwrap() {
            if let Some(tags) = operation["tags"].as_array() {
                for tag in tags.iter().filter_map(Value::as_str) {
                    if GROUPS.contains(&tag) {
                        expected.insert((method.to_ascii_uppercase(), path.clone(), tag));
                    }
                }
            }
        }
    }
    let actual = native_route_table()
        .into_iter()
        .filter_map(|route| {
            let group = route.group.filter(|group| GROUPS.contains(group))?;
            Some((
                route.method.to_owned(),
                route.path.trim_end_matches('/').to_owned(),
                group,
            ))
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(expected.len(), 24);
    assert_eq!(actual, expected);
}

async fn seed(pool: &PgPool, user: &str, token: &str, is_admin: bool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, $2, $3)")
        .bind(user)
        .bind(token)
        .bind(is_admin)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES ($1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(user).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let session = json!({
        "userId": user, "username": token, "isAdmin": is_admin,
        "createdAt": now.to_rfc3339(), "lastActivityAt": now.to_rfc3339(),
        "expiresAt": (now + chrono::Duration::hours(1)).to_rfc3339()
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
) -> (StatusCode, Bytes) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
    let reply = app.clone().oneshot(request).await.unwrap();
    (
        reply.status(),
        to_bytes(reply.into_body(), usize::MAX).await.unwrap(),
    )
}

async fn get(app: &Router, path: &str, token: &str) -> Value {
    let (status, bytes) = call(app, Method::GET, path, Some(token)).await;
    assert_eq!(status, StatusCode::OK, "{path}");
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn group_d_auth_and_personal_scope_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, OWNER, "group-d-owner", true).await;
    seed(&pool, OTHER, "group-d-other", false).await;
    let app = router(Arc::new(AppState::new(None, None).unwrap().with_native(
        Native::new(
            pool.clone(),
            Env::from([(
                "MODULES_ENABLED".to_owned(),
                "channels,scan-folders".to_owned(),
            )]),
        ),
    )));

    for path in [
        "/api/me/group-channels",
        "/api/documents",
        "/api/scan-folders",
    ] {
        let (status, _) = call(&app, Method::GET, path, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (status, _) = call(&app, Method::POST, "/api/channels/teams/webhook", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = call(
        &app,
        Method::GET,
        "/api/media/public/00000000000000000000000000000000",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"error": "Not found"})
    );

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("owner.txt");
    std::fs::write(&file, "private file").unwrap();
    let document: String = sqlx::query_scalar(
        "INSERT INTO documents (user_id, filename, original_name, mime_type, size, storage_path)
         VALUES ($1, 'owner.txt', 'owner.txt', 'text/plain', 12, $2) RETURNING id::text",
    )
    .bind(OWNER)
    .bind(file.to_str().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scan_folders (user_id, path, label) VALUES ($1::uuid, $2, 'Owner only')",
    )
    .bind(OWNER)
    .bind(dir.path().to_str().unwrap())
    .execute(&pool)
    .await
    .unwrap();

    assert_eq!(
        get(&app, "/api/documents", "group-d-owner").await["documents"][0]["id"],
        document
    );
    let reason = "Spreadsheet \"Finance.xlsx\" is incomplete. Unreadable sheets: \"Actuals\".";
    sqlx::query(
        "UPDATE documents SET status = 'failed', metadata = jsonb_build_object('error', $2::text, 'other', 'details') WHERE id = $1::uuid",
    )
    .bind(&document)
    .bind(reason)
    .execute(&pool)
    .await
    .unwrap();
    let listed = get(&app, "/api/documents", "group-d-owner").await;
    assert_eq!(listed["documents"][0]["processingError"], reason);
    assert!(listed["documents"][0].get("metadata").is_none());
    assert_eq!(
        get(&app, "/api/documents", "group-d-other").await["documents"],
        json!([])
    );
    assert_eq!(
        get(&app, "/api/scan-folders", "group-d-owner").await[0]["label"],
        "Owner only"
    );
    let (status, _) = call(
        &app,
        Method::GET,
        "/api/scan-folders",
        Some("group-d-other"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let raw = format!("/api/documents/{document}/raw");
    let (status, body) = call(&app, Method::GET, &raw, Some("group-d-owner")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"private file");
    let (status, _) = call(&app, Method::GET, &raw, Some("group-d-other")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    drop(pg);
}
