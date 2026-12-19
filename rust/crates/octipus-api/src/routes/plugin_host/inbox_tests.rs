#![allow(clippy::unwrap_used, clippy::expect_used)] // tests: a panic fails the test

//! KI #67: the connected inbox (`source: "inbox"`) lists, reads, drafts and
//! sends through the user's Gmail account natively, against a recording
//! Gmail API stub; before, all four answered a thrown "no native service".

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use base64::Engine as _;
use octipus_security::vault::VaultKeyRow;
use octipus_tools::egress_proxy::{EgressKey, HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER};
use serde_json::{Value, json};

use super::tests::{USER, axum_path, grant, seed, send, start_pg_as};
use super::{mint_host_token, mount, now_ms};
use crate::AppState;
use crate::pipeline::Native;

type Posts = Arc<Mutex<Vec<(String, Value)>>>;

fn b64(s: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s)
}

fn unb64(s: &str) -> String {
    String::from_utf8(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s)
            .unwrap(),
    )
    .unwrap()
}

fn message(id: &str) -> Value {
    json!({
        "id": id, "threadId": "t1", "snippet": "hello", "labelIds": ["INBOX", "UNREAD"],
        "internalDate": "1765000000000",
        "payload": {
            "mimeType": "text/plain",
            "headers": [
                {"name": "From", "value": "Ann <ann@example.org>"},
                {"name": "To", "value": "me@example.org"},
                {"name": "Subject", "value": "Hi"},
                {"name": "Date", "value": "Sat, 06 Dec 2025 10:00:00 +0000"},
                {"name": "Message-ID", "value": "<m1@example.org>"}
            ],
            "body": {"data": b64("hello body")}
        }
    })
}

async fn fake_gmail(posts: Posts) -> String {
    let base = "/gmail/v1/users/me";
    let app = Router::new()
        .route(
            &format!("{base}/messages"),
            get(|| async {
                axum::Json(json!({"messages": [{"id": "m1"}], "nextPageToken": "p2"}))
            }),
        )
        .route(
            &format!("{base}/messages/{{id}}"),
            get(|Path(id): Path<String>| async move { axum::Json(message(&id)) }),
        )
        .route(
            &format!("{base}/drafts"),
            post(
                |State(p): State<Posts>, axum::Json(b): axum::Json<Value>| async move {
                    p.lock().unwrap().push(("draft".into(), b));
                    axum::Json(json!({"id": "d1"}))
                },
            ),
        )
        .route(
            &format!("{base}/messages/send"),
            post(
                |State(p): State<Posts>, axum::Json(b): axum::Json<Value>| async move {
                    p.lock().unwrap().push(("send".into(), b));
                    axum::Json(json!({"id": "s1"}))
                },
            ),
        )
        .with_state(posts);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    root
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // one container, four operations
async fn connected_inbox_lists_reads_drafts_and_sends_natively() {
    let (_pg, pool) = start_pg_as("plugin-inbox").await;
    seed(&pool).await;
    let posts: Posts = Arc::default();
    *crate::routes::email::TEST_ROOT.lock().unwrap() = Some(fake_gmail(posts.clone()).await);
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES
           ('modules.enabled', '[\"mail\",\"inbox\"]', 'json', 'modules')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let native = Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    );
    let keys = native.vault_keys().await.unwrap();
    let row = VaultKeyRow {
        scope: crate::routes::vault::infer_scope(USER),
        user_id: USER,
        workspace_id: None,
    };
    let ct = crate::routes::vault::sealed(&keys, row, "google-access", true).unwrap();
    sqlx::query(
        "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv,
           encryption_auth_tag, key_version, metadata)
         VALUES ($1, 'user', 'oauth_google', 'oauth_token', $2, $3, $4, $5, $6::jsonb)",
    )
    .bind(USER)
    .bind(ct.encrypted_value)
    .bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag)
    .bind(ct.key_version)
    .bind(json!({ "oauthConfig": { "provider": "google", "isDefault": true } }).to_string())
    .execute(&pool)
    .await
    .unwrap();
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(native));
    let app = mount()
        .into_iter()
        .fold(Router::new(), |r, (route, h)| {
            r.route(axum_path(route.path), h)
        })
        .with_state(state);

    let key = EgressKey::register("host-demo");
    let mut g = grant("host-demo", USER, &["mail:read", "mail:draft", "mail:send"]);
    g.max_protection = 4;
    let (token, _) = mint_host_token(g, 30_000, now_ms()).unwrap();
    let bearer = format!("Bearer {token}");
    let h = [
        (HOST_API_EGRESS_HEADER, "host-demo"),
        (HOST_API_EGRESS_KEY_HEADER, key.key()),
        ("authorization", bearer.as_str()),
    ];
    let call = |m: &'static str, p: &'static str, b: Option<Value>| {
        let (app, h) = (app.clone(), h.to_vec());
        async move { send(&app, m, p, b.as_ref(), &h, "10.9.4.1").await }
    };

    let (s, list, _) = call(
        "GET",
        "/api/plugin-host/mail/messages?source=inbox&limit=5",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list["next"], "p2", "{list}");
    let first = &list["messages"][0];
    assert_eq!(
        (
            &first["id"],
            &first["source"],
            &first["provider"],
            &first["subject"],
            &first["unread"],
            &first["protectionLevel"]
        ),
        (
            &json!("m1"),
            &json!("inbox"),
            &json!("google"),
            &json!("Hi"),
            &json!(true),
            &json!(4)
        ),
        "{list}"
    );

    let (s, read, _) = call(
        "GET",
        "/api/plugin-host/mail/messages/m1?source=inbox",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{read}");
    assert_eq!(read["text"], "hello body", "{read}");
    assert_eq!(read["truncated"], false);
    assert_eq!(read["provider"], "google");

    let (s, reply, _) = call(
        "POST",
        "/api/plugin-host/mail/drafts",
        Some(json!({"source": "inbox", "replyTo": "m1", "body": "Thanks!"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{reply}");
    assert_eq!(
        (&reply["id"], &reply["source"]),
        (&json!("d1"), &json!("inbox"))
    );

    let (s, fresh, _) = call(
        "POST",
        "/api/plugin-host/mail/drafts",
        Some(json!({"source": "inbox", "to": "bob@example.org", "subject": "Plan", "body": "Draft body"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{fresh}");
    assert_eq!(fresh["provider"], "google");

    let (s, sent, _) = call(
        "POST",
        "/api/plugin-host/mail/send",
        Some(json!({"source": "inbox", "to": "carol@example.org", "subject": "Now", "body": "Sent body"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{sent}");
    assert_eq!(
        sent,
        json!({"id": null, "source": "inbox", "provider": "google"})
    );

    let posts = posts.lock().unwrap().clone();
    let raws: Vec<(String, String)> = posts
        .iter()
        .map(|(k, b)| {
            let raw = b
                .pointer("/message/raw")
                .or_else(|| b.get("raw"))
                .and_then(Value::as_str)
                .unwrap();
            (k.clone(), unb64(raw))
        })
        .collect();
    assert_eq!(raws.len(), 3, "{raws:?}");
    assert!(
        raws[0].0 == "draft"
            && raws[0].1.contains("To: ann@example.org")
            && raws[0].1.contains("Thanks!"),
        "{raws:?}"
    );
    assert!(
        raws[1].0 == "draft"
            && raws[1].1.contains("To: bob@example.org")
            && raws[1].1.contains("Subject: Plan"),
        "{raws:?}"
    );
    assert!(
        raws[2].0 == "send"
            && raws[2].1.contains("carol@example.org")
            && raws[2].1.contains("Sent body"),
        "{raws:?}"
    );
    pool.close().await;
}
