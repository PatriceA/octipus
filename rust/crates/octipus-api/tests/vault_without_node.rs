//! `/api/vault*` and odd request bodies with the Node reference unreachable
//! (`127.0.0.1:1`): every request is answered natively, none is a 502 from
//! the proxy (67921d0e, D14).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const USER: &str = "22222222-2222-4222-8222-222222222222";
const MISSING: &str = "33333333-3333-4333-8333-333333333333";

async fn seed(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, 'vault-qa', false)")
        .bind(USER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000002', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(USER).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": USER, "username": "vault-qa", "isAdmin": false,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("vault-qa"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    kind: &str,
    body: Body,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer vault-qa")
        .header("content-type", kind)
        .body(body)
        .unwrap();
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
async fn vault_answers_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default())),
    ));
    let json_kind = "application/json";
    let cases: Vec<(&str, String, &str, Body)> = vec![
        ("GET", "/api/vault".into(), json_kind, Body::empty()),
        (
            "GET",
            "/api/vault?workspaceId=aaaaaaaa-0000-4000-8000-00000000000%32".into(),
            json_kind,
            Body::empty(),
        ),
        (
            "POST",
            "/api/vault".into(),
            json_kind,
            Body::from(r#"{"name":"a\u0000b","value":"x"}"#),
        ),
        (
            "POST",
            "/api/vault".into(),
            "application/x-www-form-urlencoded",
            Body::from("name=FORM_KEY&value=v"),
        ),
        (
            "POST",
            "/api/vault".into(),
            "text/plain",
            Body::from("not json"),
        ),
        (
            "PUT",
            "/api/vault/not-a-uuid/login".into(),
            json_kind,
            Body::from("{}"),
        ),
        (
            "PUT",
            format!("/api/vault/{MISSING}/login"),
            json_kind,
            Body::from(
                r#"{"name":"L","username":"u","password":"p","domain":"https://example.com"}"#,
            ),
        ),
        (
            "PUT",
            format!("/api/vault/{MISSING}/api-connection"),
            json_kind,
            Body::from("null"),
        ),
        (
            "POST",
            format!("/api/vault/{MISSING}/api-certificate"),
            json_kind,
            Body::from("{}"),
        ),
        (
            "POST",
            format!("/api/vault/{MISSING}/rotate"),
            json_kind,
            Body::from(r#"{"value":"n"}"#),
        ),
        (
            "DELETE",
            format!("/api/vault/{MISSING}"),
            json_kind,
            Body::empty(),
        ),
    ];
    for (method, path, kind, body) in cases {
        let (status, body) = call(&app, method, &path, kind, body).await;
        assert_ne!(
            status,
            StatusCode::BAD_GATEWAY,
            "{method} {path} reached Node: {body}"
        );
        // A 503 is native too: without a vault key Node also answers "Could not save Login settings".
        eprintln!("{method} {path}: {status} {body}");
    }
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn vault_persists_streamed_form_and_rejects_an_interrupted_write() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let home = tempfile::tempdir().unwrap();
    let env: Env = [
        ("MASTER_KEY".into(), uuid::Uuid::new_v4().to_string()),
        ("HOME".into(), home.path().to_str().unwrap().to_owned()),
    ]
    .into_iter()
    .collect();
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));

    // Unknown length, above the old 1 MiB cutoff and axum's 2 MiB extractor
    // default, with an encoded character split across chunks and the final
    // form field replacing its first value.
    let form = Body::from_stream(futures_util::stream::iter([
        Ok::<_, io::Error>(Bytes::from_static(b"name=old&name=streamed%")),
        Ok(Bytes::from_static(
            b"2Bform&credentialType=api_key&value=fixture&expiresAt=2026-12-05T10%3A20%2B0200&padding=",
        )),
        Ok(Bytes::from(vec![b'x'; 3 * 1024 * 1024])),
    ]));
    let started = Instant::now();
    let (status, created) = call(
        &app,
        "POST",
        "/api/vault",
        "application/x-www-form-urlencoded",
        form,
    )
    .await;
    eprintln!(
        "3 MiB streamed vault form write: {:?} (observational)",
        started.elapsed()
    );
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["name"], "streamed+form");
    assert_eq!(created["credentialType"], "api_key");
    assert_eq!(created["expiresAt"], "2026-12-05T08:20:00.000Z");
    assert!(created.get("value").is_none());
    let id = created["id"].as_str().unwrap();

    let interrupted = Body::from_stream(futures_util::stream::iter([
        Ok(Bytes::from_static(
            br#"{"name":"interrupted","credentialType":"api_key","value":"fixture"}"#,
        )),
        Err(io::Error::other("fixture stream interrupted")),
    ]));
    let (status, _) = call(&app, "POST", "/api/vault", "application/json", interrupted).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, rejected) = call(
        &app,
        "PATCH",
        &format!("/api/vault/{id}"),
        "application/json",
        Body::from(r#"{"expiresAt":"2026-12-05T24:00:00.0001Z"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{rejected}");

    let (status, listed) = call(&app, "GET", "/api/vault", "application/json", Body::empty()).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let credentials = listed["credentials"].as_array().unwrap();
    assert_eq!(credentials.len(), 1);
    assert_eq!(credentials[0]["id"], id);
    assert_eq!(credentials[0]["name"], "streamed+form");
    assert_eq!(credentials[0]["expiresAt"], created["expiresAt"]);

    // The same size with a known length.
    let fixed = format!(
        "name=fixed&credentialType=api_key&value=fixture&padding={}",
        "x".repeat(3 * 1024 * 1024)
    );
    let (status, body) = call(
        &app,
        "POST",
        "/api/vault",
        "application/x-www-form-urlencoded",
        Body::from(fixed),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "fixed");
    pool.close().await;
    drop(pg);
}

/// A user row with `metadata`, inserted directly (no vault key needed: the
/// connection routes never decrypt).
async fn insert_row(pool: &PgPool, id: &str, kind: &str, metadata: &Value) {
    sqlx::query(
        "INSERT INTO vault (id, user_id, scope, name, credential_type, encrypted_value,
           encryption_iv, encryption_auth_tag, metadata)
         VALUES ($1::uuid, $2, 'user', $3, $4::credential_type, 'x', 'x', 'x', $5::jsonb)",
    )
    .bind(id)
    .bind(USER)
    .bind(format!("ROW_{}", &id[..8]))
    .bind(kind)
    .bind(metadata.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn metadata(pool: &PgPool, id: &str) -> Value {
    let text: String = sqlx::query_scalar("SELECT metadata::text FROM vault WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn native_app(pool: &PgPool) -> Router {
    router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default())),
    ))
}

#[tokio::test]
async fn removing_an_existing_connection_clears_its_approval() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let id = "44444444-4444-4444-8444-444444444444";
    let connection = json!({"id": "crm", "origin": "https://api.example.com", "pathPrefix": "/",
        "auth": {"type": "bearer"}, "methods": ["GET"], "allowInsecureHttp": false});
    insert_row(
        &pool,
        id,
        "api_key",
        &json!({"apiConnection": connection, "apiConnectionNetwork": "operator", "keep": 1}),
    )
    .await;
    let app = native_app(&pool);
    let (status, body) = call(
        &app,
        "PUT",
        &format!("/api/vault/{id}/api-connection"),
        "application/json",
        Body::from("null"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"connection": null}));
    assert_eq!(metadata(&pool, id).await, json!({"keep": 1}));
    pool.close().await;
    drop(pg);
}

/// A connection save that races a Login domain change must not write an
/// approval for the old domain onto the Login's new one.
#[tokio::test]
async fn connection_save_waits_for_a_login_domain_change() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let id = "55555555-5555-4555-8555-555555555555";
    insert_row(
        &pool,
        id,
        "login",
        &json!({"login": {"origin": "https://old.example.com", "allowInsecureHttp": false}}),
    )
    .await;
    let app = native_app(&pool);

    // The Login save of the new domain holds the row (`save_login`: FOR UPDATE).
    let mut login = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM vault WHERE id = $1::uuid FOR UPDATE")
        .bind(id)
        .execute(&mut *login)
        .await
        .unwrap();
    let save = tokio::spawn({
        let app = app.clone();
        let path = format!("/api/vault/{id}/api-connection");
        async move {
            call(
                &app,
                "PUT",
                &path,
                "application/json",
                Body::from(
                    r#"{"id":"crm","origin":"https://old.example.com","auth":{"type":"login"},"methods":["GET"]}"#,
                ),
            )
            .await
        }
    });
    let deadline = Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE NOT granted")
            .fetch_one(&pool)
            .await
            .unwrap();
        if waiting > 0 {
            break;
        }
        assert!(
            Instant::now() < deadline && !save.is_finished(),
            "the connection save did not wait for the Login row"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    sqlx::query(
        "UPDATE vault SET metadata = '{\"login\":{\"origin\":\"https://new.example.com\",\"allowInsecureHttp\":false}}'::jsonb
          WHERE id = $1::uuid",
    )
    .bind(id)
    .execute(&mut *login)
    .await
    .unwrap();
    login.commit().await.unwrap();

    let (status, body) = save.await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"],
        "Use the login\u{2019}s saved domain and Login authentication"
    );
    assert_eq!(
        metadata(&pool, id).await,
        json!({"login": {"origin": "https://new.example.com", "allowInsecureHttp": false}})
    );
    pool.close().await;
    drop(pg);
}
