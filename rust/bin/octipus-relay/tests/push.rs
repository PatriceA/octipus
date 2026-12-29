//! `POST /v1/push` against a fake Google token endpoint and FCM.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::http::StatusCode;
use axum::routing::post;
use octipus_relay::Relay;
use octipus_relay::push::Push;
use serde_json::{Value, json};

/// A throwaway PKCS#8 RSA key: no key material is committed.
fn test_key() -> String {
    let out = std::process::Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
        ])
        .output()
        .expect("openssl must be installed for the push test");
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

/// Fake `/token` (counts mints) and FCM send: device token `dead` is
/// UNREGISTERED, `bad` a 400, anything else accepted.
async fn fake_google(mints: Arc<AtomicUsize>) -> String {
    let app = axum::Router::new()
        .route(
            "/token",
            post(move || async move {
                mints.fetch_add(1, Ordering::SeqCst);
                Json(json!({"access_token": "at", "expires_in": 3600}))
            }),
        )
        .route(
            "/v1/projects/proj/messages:send",
            post(
                |headers: axum::http::HeaderMap, Json(b): Json<Value>| async move {
                    assert_eq!(headers["authorization"], "Bearer at");
                    assert_eq!(b["message"]["data"]["kind"], "reply");
                    match b["message"]["token"].as_str().unwrap() {
                        "dead" => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": {"status": "NOT_FOUND",
                                "details": [{"errorCode": "UNREGISTERED"}]}})),
                        ),
                        "bad" => (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {"status": "INVALID_ARGUMENT"}})),
                        ),
                        _ => (StatusCode::OK, Json(json!({"name": "m/1"}))),
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

#[tokio::test]
async fn push_sends_reports_unregistered_and_limits() {
    let pg = crate::common::Pg::start();
    let mints = Arc::new(AtomicUsize::new(0));
    let google = fake_google(mints.clone()).await;
    let sa = json!({"client_email": "relay@proj.iam", "private_key": test_key(),
        "project_id": "proj", "token_uri": format!("{google}/token")});
    let mut relay = Relay::connect(&pg.url, "https://relay.test".into())
        .await
        .unwrap();
    let off = Relay::new(relay.db.clone(), String::new());
    relay.push = Some(Arc::new(Push::new(&sa, &google).unwrap()));
    let serve = |relay: Relay| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(octipus_relay::serve(
            relay,
            listener,
            std::future::pending(),
        ));
        base
    };
    let (base, base_off) = (serve(relay.clone()).await, serve(off).await);

    let invite = octipus_relay::create_invite(&relay.db, Duration::from_secs(60), "test")
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let token: String = http
        .post(format!("{base}/v1/enroll"))
        .json(&json!({"invite": invite, "name": "phone-owner"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .into();
    let push = |base: &str, body: Value| {
        http.post(format!("{base}/v1/push"))
            .bearer_auth(&token)
            .json(&body)
            .send()
    };
    let msg = |device: &str| json!({"token": device, "title": "Octipus", "body": "Done", "data": {"kind": "reply"}});

    // Without a service account the route says so.
    assert_eq!(push(&base_off, msg("ok")).await.unwrap().status(), 404);

    let ok = push(&base, msg("ok")).await.unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.json::<Value>().await.unwrap(), json!({"ok": true}));
    let dead: Value = push(&base, msg("dead"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dead, json!({"unregistered": true}));
    let bad = push(&base, msg("bad")).await.unwrap();
    assert_eq!(bad.status(), 502);
    assert_eq!(bad.json::<Value>().await.unwrap()["fcm_status"], 400);
    assert_eq!(mints.load(Ordering::SeqCst), 1, "access token is cached");

    // Size caps.
    let long = json!({"token": "ok", "title": "t".repeat(201)});
    assert_eq!(push(&base, long).await.unwrap().status(), 413);
    let fat = json!({"token": "ok", "title": "t", "data": {"k": "v".repeat(3100)}});
    assert_eq!(push(&base, fat).await.unwrap().status(), 413);

    // Hourly limit from `limits.push_per_hour` (3 sends counted so far).
    sqlx::query("UPDATE instances SET limits = '{\"push_per_hour\": 4}'")
        .execute(&relay.db)
        .await
        .unwrap();
    assert_eq!(push(&base, msg("ok")).await.unwrap().status(), 200);
    assert_eq!(push(&base, msg("ok")).await.unwrap().status(), 429);
}
