//! N1 chunk (d): the caller's group channels, the channel webhooks,
//! documents, scan folders and media public links served by Rust over real
//! HTTP against a throwaway Postgres migrated with the repository's SQL
//! migrations. The upstream is a stub that counts every request, so a Node
//! hand-over shows up as a hit. Needs Docker; the container carries
//! `octipus-rust-test=1` and is removed at the end of the test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const SPACE: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
const GROUP: &str = "cccccccc-0000-4000-8000-00000000000c";
const BOB_GROUP: &str = "dddddddd-0000-4000-8000-00000000000d";

async fn node_stub(hits: Arc<AtomicUsize>) -> String {
    let app = Router::new().fallback(move || {
        let hits = Arc::clone(&hits);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (StatusCode::IM_A_TEAPOT, "node")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn serve(pool: &PgPool, upstream: &str) -> String {
    let state = AppState::new(None, &upstream.parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::new()));
    let app = router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    url
}

async fn seed(pool: &PgPool, docs: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.documentsPath', '{docs}', 'string', 'workspace'),
           ('modules.enabled', '[\"channels\",\"scan-folders\"]', 'json', 'modules');
         INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', true), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
                  ('{SPACE}', NULL, 'team', 'Team', 'team', false, 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');
         INSERT INTO group_channels (id, channel_type, channel_id, label, owner_user_id)
           VALUES ('{GROUP}', 'slack', 'C1', 'General', '{ALICE}'),
                  ('{BOB_GROUP}', 'slack', 'C2', 'Bobs', '{BOB}');"
    )))
    .execute(pool)
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": ALICE, "username": "alice", "isAdmin": true, "createdAt": iso(now),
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
}

struct Client {
    base: String,
    http: reqwest::Client,
}

impl Client {
    async fn send(&self, req: reqwest::RequestBuilder) -> (StatusCode, Value, Vec<u8>) {
        let res = req.send().await.unwrap();
        let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
        let bytes = res.bytes().await.unwrap().to_vec();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json, bytes)
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .bearer_auth("alice");
        if let Some(b) = body {
            req = req.json(&b);
        }
        let (s, v, _) = self.send(req).await;
        (s, v)
    }
}

#[tokio::test]
async fn chunk_d_routes_stay_native() {
    let (pg, _url, pool) = common::start_pg().await;
    let docs = tempfile::tempdir().unwrap();
    seed(&pool, docs.path().to_str().unwrap()).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let upstream = node_stub(Arc::clone(&hits)).await;
    let c = Client {
        base: serve(&pool, &upstream).await,
        http: reqwest::Client::new(),
    };

    // ── group channels ──
    let (st, v) = c.call("GET", "/api/me/group-channels", None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let list = v["groupChannels"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["ownerName"], "alice");
    assert_eq!(list[0]["feedback"], json!({ "up": 0, "down": 0 }));
    let path = format!("/api/me/group-channels/{GROUP}");
    let (st, v) = c
        .call("PATCH", &path, Some(json!({ "mode": "listen" })))
        .await;
    assert_eq!(
        (st, &v["groupChannel"]["mode"]),
        (StatusCode::OK, &json!("listen")),
        "{v}"
    );
    let (st, v) = c.call("PATCH", &path, Some(json!({}))).await;
    assert_eq!(
        (st, v),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Nothing to change" })
        )
    );
    let (st, _) = c
        .call("PATCH", &path, Some(json!({ "mode": "loud" })))
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let bobs = format!("/api/me/group-channels/{BOB_GROUP}");
    let (st, _) = c
        .call("PATCH", &bobs, Some(json!({ "mode": "listen" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let bind = format!("{path}/bind");
    let (st, v) = c
        .call(
            "POST",
            &bind,
            Some(json!({ "workspaceId": SPACE, "acknowledged": false })),
        )
        .await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_input")),
        "{v}"
    );
    let (st, v) = c
        .call(
            "POST",
            &bind,
            Some(json!({ "workspaceId": SPACE, "acknowledged": true })),
        )
        .await;
    assert_eq!(
        (st, &v["groupChannel"]["workspaceId"]),
        (StatusCode::OK, &json!(SPACE)),
        "{v}"
    );
    let (st, v) = c
        .call(
            "POST",
            &bind,
            Some(json!({ "workspaceId": SPACE, "acknowledged": true })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    let (st, v) = c.call("DELETE", &bind, None).await;
    assert_eq!(
        (st, &v["groupChannel"]["workspaceId"]),
        (StatusCode::OK, &Value::Null),
        "{v}"
    );
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE resource_type = 'group_channel' AND action = 'space_updated'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audits, 2);
    let (st, v) = c.call("DELETE", &path, None).await;
    assert_eq!((st, v), (StatusCode::OK, json!({ "deleted": true })));
    let (st, _) = c.call("DELETE", &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // ── webhooks: no adapter registered ──
    let (st, _, body) = c
        .send(
            c.http
                .post(format!("{}/api/channels/whatsapp/webhook", c.base))
                .body("{}"),
        )
        .await;
    assert_eq!((st, body.as_slice()), (StatusCode::OK, b"OK".as_slice()));
    let (st, _, body) = c
        .send(c.http.get(format!(
            "{}/api/channels/whatsapp/webhook?hub.mode=subscribe",
            c.base
        )))
        .await;
    assert_eq!(
        (st, body.as_slice()),
        (StatusCode::NOT_FOUND, b"Channel not configured".as_slice())
    );
    let (st, _) = c
        .call("POST", "/api/channels/teams/webhook", Some(json!({})))
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

    // ── documents ──
    let form = "--XB\r\nContent-Disposition: form-data; name=\"files\"; filename=\"note.txt\"\r\n\
                Content-Type: text/plain\r\n\r\nhello world\r\n\
                --XB\r\nContent-Disposition: form-data; name=\"protectionLevel\"\r\n\r\n2\r\n--XB--\r\n";
    let (st, v, _) = c
        .send(
            c.http
                .post(format!("{}/api/documents/upload", c.base))
                .bearer_auth("alice")
                .header("content-type", "multipart/form-data; boundary=XB")
                .body(form),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let doc = v["uploaded"][0].clone();
    assert_eq!(
        (&doc["filename"], &doc["status"]),
        (&json!("note.txt"), &json!("queued"))
    );
    let id = doc["id"].as_str().unwrap().to_owned();
    let (st, v) = c.call("GET", "/api/documents", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["documents"][0]["protectionLevel"], 2);
    let (unbounded_status, unbounded) = c.call("GET", "/api/documents?limit=abc", None).await;
    assert_eq!(
        (unbounded_status, &unbounded["documents"]),
        (StatusCode::OK, &v["documents"])
    );
    assert_eq!(
        v["queue"],
        json!({ "queueLength": 1, "isProcessing": false })
    );
    let (st, v) = c.call("GET", &format!("/api/documents/{id}"), None).await;
    assert_eq!((st, &v["mimeType"]), (StatusCode::OK, &json!("text/plain")));
    let stored = v["storagePath"].as_str().unwrap().to_owned();
    assert!(
        stored.starts_with(docs.path().to_str().unwrap()),
        "{stored}"
    );
    for (query, disposition) in [
        ("", "inline"),
        ("?download=1", "attachment"),
        ("?download=0", "inline"),
    ] {
        let response = c
            .http
            .get(format!("{}/api/documents/{id}/raw{query}", c.base))
            .bearer_auth("alice")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{query}");
        assert_eq!(response.headers()["content-type"], "text/plain");
        assert_eq!(
            response.headers()["content-disposition"],
            format!("{disposition}; filename=\"note.txt\"; filename*=UTF-8''note.txt")
        );
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"hello world");
    }
    let (st, _) = c
        .call(
            "GET",
            "/api/documents/00000000-0000-4000-8000-000000000000/raw",
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = c
        .call("POST", &format!("/api/documents/{id}/cancel"), None)
        .await;
    assert_eq!(
        (st, v),
        (
            StatusCode::OK,
            json!({ "success": true, "action": "removed_from_queue" })
        )
    );
    let (st, v) = c
        .call("POST", &format!("/api/documents/{id}/cancel"), None)
        .await;
    assert_eq!(
        (st, v),
        (
            StatusCode::OK,
            json!({ "success": false, "error": "Document is already failed" })
        )
    );
    let (st, v) = c
        .call("DELETE", &format!("/api/documents/{id}"), None)
        .await;
    assert_eq!((st, v), (StatusCode::OK, json!({ "success": true })));
    assert!(!std::path::Path::new(&stored).exists());
    let (st, _) = c.call("GET", &format!("/api/documents/{id}"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // ── scan folders ──
    // A scan folder may not sit in a hidden directory, as scratch roots often do.
    let folder = tempfile::Builder::new()
        .prefix("scanf")
        .tempdir_in("/tmp")
        .unwrap();
    let dir = folder.path().to_str().unwrap();
    let (st, v) = c
        .call(
            "POST",
            "/api/scan-folders",
            Some(json!({ "path": "relative" })),
        )
        .await;
    assert_eq!(
        (st, v),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "The path must be absolute" })
        )
    );
    let (st, v) = c
        .call(
            "POST",
            "/api/scan-folders",
            Some(json!({ "path": dir, "label": "  In  " })),
        )
        .await;
    assert_eq!(
        (st, &v["label"]),
        (StatusCode::CREATED, &json!("In")),
        "{v}"
    );
    let fid = v["id"].as_str().unwrap().to_owned();
    let (st, duplicate) = c
        .call("POST", "/api/scan-folders", Some(json!({ "path": dir })))
        .await;
    assert_eq!(
        (st, duplicate),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "The scan folder could not be changed"})
        )
    );
    let (st, v) = c.call("GET", "/api/scan-folders", None).await;
    assert_eq!((st, v.as_array().map(Vec::len)), (StatusCode::OK, Some(1)));
    std::fs::write(folder.path().join("fresh.txt"), b"not settled").unwrap();
    let (st, v) = c
        .call("POST", &format!("/api/scan-folders/{fid}/scan"), None)
        .await;
    assert_eq!(
        (st, v),
        (StatusCode::OK, json!({ "filed": 0, "failed": 0 }))
    );
    let (st, v) = c
        .call(
            "PATCH",
            &format!("/api/scan-folders/{fid}"),
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!((st, &v["enabled"]), (StatusCode::OK, &json!(false)));
    let (st, _) = c
        .call("POST", &format!("/api/scan-folders/{fid}/scan"), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let (st, v) = c
        .call("DELETE", &format!("/api/scan-folders/{fid}"), None)
        .await;
    assert_eq!((st, v), (StatusCode::OK, json!({ "deleted": true })));

    // ── media public links ──
    let (st, _, _) = c
        .send(
            c.http
                .get(format!("{}/api/media/public/{}", c.base, "a".repeat(32))),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    assert_eq!(hits.load(Ordering::SeqCst), 0, "a request reached Node");
    drop(pg);
}

/// Accepted conformance deviation (R1, known issue #79): Node's Teams route
/// returns a bare 503 `Response` without `set.status`, so its audit row says
/// 200. Rust records the status it actually sends.
#[tokio::test]
async fn unconfigured_teams_callback_audits_the_status_it_sends() {
    let (pg, _url, pool) = common::start_pg().await;
    let docs = tempfile::tempdir().unwrap();
    seed(&pool, docs.path().to_str().unwrap()).await;
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category)
         VALUES ('multiuser.auditShadow', 'true', 'boolean', 'multiuser')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let upstream = node_stub(Arc::clone(&hits)).await;
    let c = Client {
        base: serve(&pool, &upstream).await,
        http: reqwest::Client::new(),
    };

    let (st, _) = c
        .call("POST", "/api/channels/teams/webhook", Some(json!({})))
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    // The audit insert is asynchronous.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        let row: Option<String> = sqlx::query_scalar(
            "SELECT details->>'status' FROM audit_log
              WHERE action = 'api_request' AND details->>'path' = '/api/channels/teams/webhook'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        if let Some(s) = row {
            break s;
        }
        assert!(std::time::Instant::now() < deadline, "no audit row");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(status, "503");
    assert_eq!(hits.load(Ordering::SeqCst), 0, "a request reached Node");
    drop(pg);
}
