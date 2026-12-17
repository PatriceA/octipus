//! `/api/email/*` with the Node reference unreachable (`127.0.0.1:1`):
//! answered natively (67921d0e, D14), with Node's statuses and bodies for
//! the paths that need no provider call.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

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

const USER: &str = "55555555-5555-4555-8555-555555555555";

async fn seed(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, is_admin, preferences) VALUES ($1::uuid, 'mail-qa', false, '{}'::jsonb)")
        .bind(USER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000005', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(USER).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": USER, "username": "mail-qa", "isAdmin": false,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("mail-qa"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"inbox\"]', 'json', 'modules')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO email_triage_labels (user_id, provider, message_id, from_email, subject, snippet) VALUES ($1::uuid, 'google', 'g1', 'f@x', 's', 'n')")
        .bind(USER)
        .execute(pool)
        .await
        .unwrap();
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    auth: bool,
    ctype: &str,
    body: Body,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", ctype);
    if auth {
        b = b.header("authorization", "Bearer mail-qa");
    }
    let mut req = b.body(body).unwrap();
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

async fn call(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    send(
        app,
        method,
        path,
        true,
        "application/json",
        body.map_or_else(Body::empty, |b| Body::from(b.to_string())),
    )
    .await
}

fn no_mailbox() -> (StatusCode, Value) {
    (
        StatusCode::BAD_REQUEST,
        json!({ "error": "No mailbox connected" }),
    )
}

#[tokio::test]
async fn email_answers_without_node() {
    let (_pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let env: Env = [("MASTER_KEY".into(), uuid::Uuid::new_v4().to_string())]
        .into_iter()
        .collect();
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));

    // Sign-in first (the pipeline's guard answers before the route).
    let (s, b) = send(
        &app,
        "GET",
        "/api/email/categories",
        false,
        "application/json",
        Body::empty(),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" })
        )
    );

    // Categories.
    let (s, b) = call(&app, "GET", "/api/email/categories", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["categories"], b["defaults"]);
    assert_eq!(b["categories"]["other"], json!("none of the above"));
    let (s, b) = call(
        &app,
        "PUT",
        "/api/email/categories",
        Some(json!({ "categories": { "Bad": "x" } })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        b["error"]
            .as_str()
            .unwrap()
            .starts_with("invalid category name \"Bad\"")
    );
    let (s, b) = call(
        &app,
        "PUT",
        "/api/email/categories",
        Some(json!({ "categories": { "work": "  my   job " } })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({ "categories": { "work": "my job", "other": "none of the above" } })
        )
    );
    let (_, b) = call(&app, "GET", "/api/email/categories", None).await;
    assert_eq!(
        b["categories"],
        json!({ "work": "my job", "other": "none of the above" })
    );

    // The owner's label: unknown category, then a mail triage has seen, then one it has not.
    let (s, b) = call(
        &app,
        "PUT",
        "/api/email/triage/label/g1",
        Some(json!({ "priority": "high", "category": "spam" })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unknown category: spam" })
        )
    );
    let (s, b) = call(
        &app,
        "PUT",
        "/api/email/triage/label/g1",
        Some(json!({ "priority": "high", "category": "work" })),
    )
    .await;
    assert_eq!((s, b), (StatusCode::OK, json!({ "ok": true })));
    let (s, b) = call(
        &app,
        "PUT",
        "/api/email/triage/label/zz",
        Some(json!({ "priority": "high", "category": "work" })),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Triage has not seen this mail yet" })
        )
    );
    let (s, _) = call(
        &app,
        "PUT",
        "/api/email/triage/label/g1",
        Some(json!({ "priority": "x", "category": "work" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let label: (String, String) = sqlx::query_as(
        "SELECT label_source, label_priority FROM email_triage_labels WHERE message_id = 'g1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(label, ("user".into(), "high".into()));

    // The index switch.
    let (s, b) = call(&app, "GET", "/api/email/index", None).await;
    assert_eq!(
        (s, b),
        (StatusCode::OK, json!({ "enabled": true, "mailboxes": [] }))
    );
    let (s, _) = call(
        &app,
        "PUT",
        "/api/email/index",
        Some(json!({ "enabled": "no" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, b) = call(
        &app,
        "PUT",
        "/api/email/index",
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(
        (s, b),
        (StatusCode::OK, json!({ "enabled": false, "mailboxes": [] }))
    );
    let prefs: String =
        sqlx::query_scalar("SELECT preferences::text FROM users WHERE id = $1::uuid")
            .bind(USER)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(prefs.contains("\"emailIndex\": false"), "{prefs}");

    // Triage settings, runs, review.
    let (s, b) = call(&app, "GET", "/api/email/triage/settings", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["saved"], json!(false));
    assert_eq!(b["settings"]["archiveCategories"], json!([]));
    let (s, b) = call(
        &app,
        "PUT",
        "/api/email/triage/settings",
        Some(json!({ "scope": "all", "auto": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (b["saved"].clone(), b["settings"]["scope"].clone()),
        (json!(true), json!("all"))
    );
    let (s, _) = call(
        &app,
        "PUT",
        "/api/email/triage/settings",
        Some(json!({ "scope": "some" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, b) = call(&app, "GET", "/api/email/triage/settings", None).await;
    assert_eq!(b["saved"], json!(true));
    assert_eq!(b["settings"]["auto"], json!(true));
    let (s, b) = call(&app, "GET", "/api/email/triage/run", None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({ "run": null })));
    let (s, b) = call(&app, "POST", "/api/email/triage/run/cancel", None).await;
    assert_eq!(
        (s, b),
        (StatusCode::OK, json!({ "cancelled": false, "run": null }))
    );
    let (s, b) = call(&app, "GET", "/api/email/triage/review", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (
            b["items"].clone(),
            b["pending"].clone(),
            b["progress"].clone()
        ),
        (json!([]), json!(0), Value::Null)
    );
    assert_eq!(b["stats"]["labelledByOwner"], json!(1));

    // No mailbox connected.
    assert_eq!(
        call(&app, "GET", "/api/email/accounts", None).await,
        (StatusCode::OK, json!({ "accounts": [] }))
    );
    assert_eq!(
        call(&app, "GET", "/api/email/inbox", None).await,
        (StatusCode::OK, json!({ "provider": null, "items": [] }))
    );
    assert_eq!(
        call(&app, "GET", "/api/email/messages?folder=inbox", None).await,
        (StatusCode::OK, json!({ "provider": null, "items": [] }))
    );
    assert_eq!(
        call(&app, "GET", "/api/email/messages?folder=spam", None).await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unknown folder: spam" })
        )
    );
    assert_eq!(
        call(&app, "GET", "/api/email/messages?provider=yahoo", None)
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(&app, "GET", "/api/email/messages?provider=google", None).await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Google is not connected. Connect it in Settings → Integrations." })
        )
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/email/messages?provider=google&account=nope",
            None
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "account must be an email address." })
        )
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/email/messages?provider=google&account=x@y.org",
            None
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "x@y.org is not one of your connected Google accounts." })
        )
    );
    for (method, path) in [
        ("GET", "/api/email/message/m1"),
        ("POST", "/api/email/message/m1/mark-read"),
        ("POST", "/api/email/message/m1/summarize"),
        ("POST", "/api/email/message/m1/archive"),
        ("POST", "/api/email/message/m1/task"),
        ("GET", "/api/email/thread/t1"),
        ("GET", "/api/email/message/m1/attachment/1"),
        ("POST", "/api/email/triage"),
        ("POST", "/api/email/triage/run"),
    ] {
        let body = (method == "POST").then(|| json!({}));
        assert_eq!(
            call(&app, method, path, body).await,
            no_mailbox(),
            "{method} {path}"
        );
    }
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/email/triage/preview",
            Some(json!({ "items": [] }))
        )
        .await,
        no_mailbox()
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/email/triage/backlog",
            Some(json!({ "model": "m", "limit": 5 }))
        )
        .await,
        no_mailbox()
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/email/messages/batch",
            Some(json!({ "ids": ["a"], "action": "read" }))
        )
        .await,
        no_mailbox()
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/email/messages/batch",
            Some(json!({ "ids": [], "action": "read" }))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Send: the confirmation gate, then the mailbox.
    let mail = json!({ "to": "a@x.de", "subject": "s", "body": "b" });
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/email/send",
            Some(json!({ "subject": "s", "body": "b" }))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(&app, "POST", "/api/email/send", Some(mail.clone())).await,
        (
            StatusCode::CONFLICT,
            json!({ "error": "Sending requires explicit confirmation", "requiresConfirmation": true })
        )
    );
    let mut confirmed = mail.clone();
    confirmed["confirm"] = json!(true);
    assert_eq!(
        call(&app, "POST", "/api/email/send", Some(confirmed)).await,
        no_mailbox()
    );

    // Snoozes.
    assert_eq!(
        call(&app, "GET", "/api/email/snoozed", None).await,
        (StatusCode::OK, json!({ "snoozed": [] }))
    );
    assert_eq!(
        call(&app, "POST", "/api/email/snoozed/x/unsnooze", None)
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/email/snoozed/0b6a0f4e-3c1d-4f3a-9d0e-111111111111/dismiss",
            None
        )
        .await,
        (StatusCode::NOT_FOUND, json!({ "error": "Not snoozed" }))
    );
    let snooze = json!({ "ids": ["a"], "wakeAt": "2099-01-01T00:00:00Z", "from": { "email": "f@x" }, "subject": "s", "snippet": "n" });
    assert_eq!(
        call(&app, "POST", "/api/email/snooze", Some(snooze)).await,
        no_mailbox()
    );

    // Uploads: held in memory, then let go.
    let form = "--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"../a.txt\"\r\nContent-Type: text/plain\r\n\r\nhello\r\n--XX--\r\n";
    let (s, b) = send(
        &app,
        "POST",
        "/api/email/uploads",
        true,
        "multipart/form-data; boundary=XX",
        Body::from(form),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (
            b["name"].clone(),
            b["size"].clone(),
            b["contentType"].clone()
        ),
        (json!("a.txt"), json!(5), json!("text/plain"))
    );
    let (s, b) = call(
        &app,
        "DELETE",
        &format!("/api/email/uploads/{}", b["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!((s, b), (StatusCode::OK, json!({ "removed": true })));
    let (s, b) = send(
        &app,
        "POST",
        "/api/email/uploads",
        true,
        "multipart/form-data; boundary=XX",
        Body::from("--XX--\r\n"),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Send the file as the form field \"file\"." })
        )
    );

    // IMAP mail the scope does not reach.
    let imap = "0b6a0f4e-3c1d-4f3a-9d0e-222222222222";
    for path in ["summarize", "reply-options", "task"] {
        assert_eq!(
            call(
                &app,
                "POST",
                &format!("/api/email/imap/message/{imap}/{path}"),
                None
            )
            .await,
            (
                StatusCode::NOT_FOUND,
                json!({ "error": "Message not found" })
            ),
            "{path}"
        );
    }
    assert_eq!(
        call(
            &app,
            "PUT",
            &format!("/api/email/imap/triage/label/{imap}"),
            Some(json!({ "priority": "low", "category": "work" }))
        )
        .await,
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Message not found" })
        )
    );
}
