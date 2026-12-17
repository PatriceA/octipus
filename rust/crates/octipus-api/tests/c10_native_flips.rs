//! C10 native flips (e90fc75b): `/api/contacts` (b25311d0) and the skill
//! proposal approval (2f82d1dd) served by Rust over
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
        } else if method == "POST" {
            // As a browser sends a bodyless POST; without a length the front
            // cannot buffer and hands the request to Node.
            req = req.header("content-length", "0");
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

async fn assert_rejected_patches_are_atomic(c: &Client, one: &str, mut expected: Value) {
    expected["cases"] = json!([]);
    for tags in [json!([1]), json!(vec!["x"; 21])] {
        let (st, err) = c
            .call(
                "PATCH",
                one,
                Some(json!({ "name": "Changed", "tags": tags })),
            )
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err, json!({ "error": "Invalid request data" }));
        let (st, saved) = c.call("GET", one, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(saved, expected);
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
    assert_rejected_patches_are_atomic(&c, &one, patched).await;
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

    // A 101-unit attribute key: TypeBox's `t.Record` ignores the key's
    // `maxLength`, so Node stores it, and so does Rust (no stub hit).
    let key = "k".repeat(101);
    let (st, made) = c
        .call(
            "POST",
            "/api/contacts",
            Some(json!({ "name": "A", "attributes": { (key.clone()): "v" } })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(made["attributes"], json!({ (key): "v" }));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    server.abort();
    stub.abort();
    pool.close().await;
    drop(pg);
}

/// 2f82d1dd: `POST /api/skills/proposals/{id}/approve` answers natively for
/// every outcome Node's route has (promote with overrides, merge refused by
/// the owner-edit lock, patch applied, patch override refused, not open).
#[tokio::test]
async fn skill_proposal_approve_stays_native() {
    use sha2::Digest;
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let base = format!("{:x}", sha2::Sha256::digest("Push it.\nTag it."));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO skills (id, name, description, content, category, user_id, owner_edited_at) VALUES
           ('sk-learned', 'Deploy Steps', 'How to deploy', 'Push it.\nTag it.', 'general', '{ALICE}', NULL),
           ('sk-edited', 'Locked One', 'Edited by hand', 'mine', 'general', '{ALICE}', '2026-01-02T03:04:05Z');
         INSERT INTO skill_proposals (id, user_id, fingerprint, name, description, draft_prompt_template,
             exemplar_count, last_exemplar_at, status, kind, target_skill_id, patch_old_text, patch_new_text,
             base_content_hash) VALUES
           ('a0000000-0000-4000-8000-000000000001', '{ALICE}', 'f1', 'Release Notes', 'Write notes', 'Collect PRs.',
             3, now(), 'pending', 'skill', NULL, NULL, NULL, NULL),
           ('a0000000-0000-4000-8000-000000000002', '{ALICE}', 'f2', 'Deploy Steps', 'Sharpen', '',
             1, now(), 'pending', 'patch', 'sk-learned', 'Push it.', 'Push it to main.', '{base}'),
           ('a0000000-0000-4000-8000-000000000004', '{ALICE}', 'f4', 'Locked One', 'Would overwrite', 'theirs',
             1, now(), 'candidate', 'skill', NULL, NULL, NULL, NULL);"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let (upstream, stub) = node_stub(Arc::clone(&hits)).await;
    let (base_url, server) = serve(&pool, &upstream).await;
    let c = Client {
        http: reqwest::Client::new(),
        base: base_url,
    };
    let path =
        |n: u8| format!("/api/skills/proposals/a0000000-0000-4000-8000-00000000000{n}/approve");

    // A schema failure is Node's 422, before anything is read.
    let (st, _) = c.call("POST", &path(1), Some(json!({ "name": 7 }))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // The owner renames on approval: their own words lock the new skill.
    let (st, body) = c
        .call("POST", &path(1), Some(json!({ "name": "Release Steps" })))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["promoted"], true);
    assert_eq!(body["kind"], "skill");
    assert_eq!(body["name"], "Release Steps");
    assert_eq!(body["skill"]["id"], body["id"]);
    assert_eq!(body["skill"]["content"], "Collect PRs.");
    assert_eq!(body["skill"]["userId"], ALICE);
    assert!(body["skill"]["ownerEditedAt"].is_string(), "{body}");
    assert_eq!(body["skill"]["descriptionEmbedding"], Value::Null);
    let (st, again) = c.call("POST", &path(1), None).await;
    assert_eq!(
        (st, again),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "proposal not found or not open" })
        )
    );

    // A patch takes no override (400), then applies as proposed (no body).
    let (st, body) = c
        .call("POST", &path(2), Some(json!({ "systemPrompt": "x" })))
        .await;
    assert_eq!(
        (st, &body["code"]),
        (StatusCode::BAD_REQUEST, &json!("override"))
    );
    let (st, body) = c.call("POST", &path(2), None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "sk-learned");
    assert_eq!(body["skill"]["content"], "Push it to main.\nTag it.");

    // A candidate merging into an owner-edited skill is refused (409) and
    // stays open.
    let (st, body) = c.call("POST", &path(4), Some(json!({}))).await;
    assert_eq!(
        (st, &body["code"]),
        (StatusCode::CONFLICT, &json!("locked")),
        "{body}"
    );
    let status: String = sqlx::query_scalar(
        "SELECT status::text FROM skill_proposals WHERE id = 'a0000000-0000-4000-8000-000000000004'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "candidate");

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a request fell back to Node"
    );
    server.abort();
    stub.abort();
    pool.close().await;
    drop(pg);
}
