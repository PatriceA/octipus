//! C10 native flips (e90fc75b, b25311d0): `/api/contacts` served by Rust over
//! real HTTP against a throwaway Postgres migrated with the repository's SQL
//! migrations. The upstream is a stub that counts every request, so a Node
//! fallback shows up as a hit instead of a silent proxy. Each request's
//! elapsed time is printed for the record; no timing threshold is asserted.
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! at the end of the test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use axum::Router;
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";

/// A Node stand-in: answers 418 and counts the requests it got.
async fn node_stub(hits: Arc<AtomicUsize>) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().fallback(move || {
        let hits = Arc::clone(&hits);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (StatusCode::IM_A_TEAPOT, "node")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

async fn serve(pool: &PgPool, upstream: &str) -> (String, tokio::task::JoinHandle<()>) {
    let state = AppState::new(None, &upstream.parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(
            pool.clone(),
            // Contacts sit behind the `business` module switch.
            [("MODULES_ENABLED".to_owned(), "business".to_owned())]
                .into_iter()
                .collect::<Env>(),
        ));
    let app = router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (url, task)
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');"
    )))
    .execute(pool)
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": ALICE, "username": "alice", "isAdmin": false, "createdAt": iso(now),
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
    http: reqwest::Client,
    base: String,
}

impl Client {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .bearer_auth("alice");
        if let Some(b) = body {
            req = req.json(&b);
        }
        let started = Instant::now();
        let res = req.send().await.unwrap();
        let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
        let bytes = res.bytes().await.unwrap();
        eprintln!(
            "c10 contacts {method} {path} -> {status} in {:?}",
            started.elapsed()
        );
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

#[tokio::test]
async fn contacts_crud_validation_and_missing_record_stay_native() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let (upstream, stub) = node_stub(Arc::clone(&hits)).await;
    let (base, server) = serve(&pool, &upstream).await;
    let c = Client {
        http: reqwest::Client::new(),
        base,
    };

    // Valid personal CRUD.
    let (st, created) = c
        .call(
            "POST",
            "/api/contacts",
            Some(json!({ "name": "  Ada  ", "tags": [" VIP "], "attributes": { "tier": "gold" } })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    assert_eq!(created["name"], "Ada");
    assert_eq!(created["tags"], json!(["vip"]));
    assert_eq!(created["userId"], ALICE);
    assert_eq!(created["workspaceId"], WS_A);
    let id = created["id"].as_str().unwrap().to_owned();
    let one = format!("/api/contacts/{id}");

    let (st, list) = c.call("GET", "/api/contacts", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], id.as_str());

    let (st, got) = c.call("GET", &one, None).await;
    assert_eq!(st, StatusCode::OK);
    // By id, the contact carries its linked cases.
    let mut expected = created.clone();
    expected["cases"] = json!([]);
    assert_eq!(got, expected);

    let (st, patched) = c
        .call(
            "PATCH",
            &one,
            Some(json!({ "name": "Ada L.", "email": "ada@example.org" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{patched}");
    assert_eq!(patched["name"], "Ada L.");
    assert_eq!(patched["email"], "ada@example.org");

    // Invalid input: refused natively, nothing written. Schema failures are
    // Node's 422; a name that trims to nothing is the route's own 400.
    let invalid = json!({ "error": "Invalid request data" });
    for body in [
        json!({ "name": "" }),
        json!({ "name": "A", "kind": "robot" }),
        json!({ "name": "A", "attributes": { "n": 1 } }),
    ] {
        let (st, err) = c.call("POST", "/api/contacts", Some(body)).await;
        assert_eq!((st, &err), (StatusCode::UNPROCESSABLE_ENTITY, &invalid));
    }
    let (st, err) = c.call("PATCH", &one, Some(json!({ "tags": [1] }))).await;
    assert_eq!((st, &err), (StatusCode::UNPROCESSABLE_ENTITY, &invalid));
    let (st, err) = c
        .call("POST", "/api/contacts", Some(json!({ "name": "   " })))
        .await;
    assert_eq!(
        (st, err),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "name cannot be empty" })
        )
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM contacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    // Delete, then the record is missing for every by-id route.
    let (st, deleted) = c.call("DELETE", &one, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(deleted, json!({ "deleted": true }));
    let missing = json!({ "error": "Contact not found" });
    let (st, body) = c.call("GET", &one, None).await;
    assert_eq!((st, &body), (StatusCode::NOT_FOUND, &missing));
    let (st, body) = c.call("PATCH", &one, Some(json!({ "name": "B" }))).await;
    assert_eq!((st, &body), (StatusCode::NOT_FOUND, &missing));
    let (st, list) = c.call("GET", "/api/contacts", None).await;
    assert_eq!((st, list), (StatusCode::OK, json!([])));

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a request fell back to Node"
    );

    // The stub does see a hand-over: a 101-unit attribute key stays with Node.
    let key = "k".repeat(101);
    let (st, _) = c
        .call(
            "POST",
            "/api/contacts",
            Some(json!({ "name": "A", "attributes": { (key): "v" } })),
        )
        .await;
    assert_eq!(st, StatusCode::IM_A_TEAPOT);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    server.abort();
    stub.abort();
    pool.close().await;
    drop(pg);
}
