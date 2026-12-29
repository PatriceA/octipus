//! `POST /v1/push` against a fake Google token endpoint and FCM.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::http::StatusCode;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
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

/// Fake `/token` (checks the JWT grant, mints `at1`, `at2`, …) and FCM send:
/// `at1` is refused with 401; device token `dead` is UNREGISTERED, `gone404`
/// a plain 404, `bad` a 400, anything else accepted.
async fn fake_google(mints: Arc<AtomicUsize>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let aud = format!("{url}/token");
    let app = axum::Router::new()
        .route(
            "/token",
            post(move |form: String| async move {
                let field = |k: &str| {
                    form.split('&')
                        .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
                        .unwrap()
                        .to_owned()
                };
                assert_eq!(
                    field("grant_type"),
                    "urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer"
                );
                let jwt = field("assertion");
                let claims = jwt.split('.').nth(1).unwrap();
                let claims: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
                assert_eq!(claims["iss"], "relay@proj.iam");
                assert_eq!(
                    claims["scope"],
                    "https://www.googleapis.com/auth/firebase.messaging"
                );
                assert_eq!(claims["aud"], aud.as_str());
                assert_eq!(
                    claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
                    3600
                );
                let n = mints.fetch_add(1, Ordering::SeqCst) + 1;
                Json(json!({"access_token": format!("at{n}"), "expires_in": 3600}))
            }),
        )
        .route(
            "/v1/projects/proj/messages:send",
            post(
                |headers: axum::http::HeaderMap, Json(b): Json<Value>| async move {
                    if headers["authorization"] == "Bearer at1" {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    assert_eq!(b["message"]["data"]["kind"], "reply");
                    match b["message"]["token"].as_str().unwrap() {
                        "dead" => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": {"status": "NOT_FOUND",
                                "details": [{"errorCode": "UNREGISTERED"}]}})),
                        ),
                        "gone404" => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": {"status": "NOT_FOUND"}})),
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
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

async fn owners(relay: &Relay) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM push_token_owner")
        .fetch_one(&relay.db)
        .await
        .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario, in order
async fn push_sends_reports_unregistered_and_limits() {
    let pg = crate::common::Pg::start();
    let mints = Arc::new(AtomicUsize::new(0));
    let google = fake_google(mints.clone()).await;
    let sa = json!({"client_email": "relay@proj.iam", "private_key": test_key(),
        "project_id": "proj", "token_uri": format!("{google}/token")});
    assert!(
        Push::new(
            &json!({"client_email": "a", "private_key": "nope", "project_id": "p"}),
            "x"
        )
        .is_err(),
        "a broken key fails at startup"
    );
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

    let http = reqwest::Client::new();
    let mut tokens = Vec::new();
    for name in ["phone-owner", "other"] {
        let invite = octipus_relay::create_invite(&relay.db, Duration::from_secs(60), "test")
            .await
            .unwrap();
        let t: Value = http
            .post(format!("{base}/v1/enroll"))
            .json(&json!({"invite": invite, "name": name}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        tokens.push(t["token"].as_str().unwrap().to_owned());
    }
    let push_as = |base: &str, token: &str, body: Value| {
        http.post(format!("{base}/v1/push"))
            .bearer_auth(token)
            .json(&body)
            .send()
    };
    let push = |base: &str, body: Value| push_as(base, &tokens[0], body);
    let msg = |device: &str| json!({"token": device, "title": "Octipus", "body": "Done", "data": {"kind": "reply"}});

    // Without a service account the route says so; /v1/me tells.
    assert_eq!(push(&base_off, msg("ok")).await.unwrap().status(), 404);
    let me = |base: String| {
        http.get(format!("{base}/v1/me"))
            .bearer_auth(&tokens[0])
            .send()
    };
    assert_eq!(
        me(base_off.clone())
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["push"],
        false
    );
    assert_eq!(
        me(base.clone())
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["push"],
        true
    );

    // The first send meets a refused access token and retries once.
    let ok = push(&base, msg("ok")).await.unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.json::<Value>().await.unwrap(), json!({"ok": true}));
    assert_eq!(
        mints.load(Ordering::SeqCst),
        2,
        "one fresh token after the 401"
    );

    // Another instance cannot push to this instance's device.
    assert_eq!(
        push_as(&base, &tokens[1], msg("ok"))
            .await
            .unwrap()
            .status(),
        403
    );

    // Only an explicit UNREGISTERED frees the token.
    assert_eq!(owners(&relay).await, 1);
    let dead: Value = push(&base, msg("dead"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dead, json!({"unregistered": true}));
    assert_eq!(
        owners(&relay).await,
        1,
        "the dead token's owner row is gone"
    );
    let plain = push(&base, msg("gone404")).await.unwrap();
    assert_eq!(plain.status(), 502, "a plain 404 is no unregistration");
    assert_eq!(plain.json::<Value>().await.unwrap()["fcm_status"], 404);
    assert_eq!(owners(&relay).await, 2, "and keeps its owner row");
    let bad = push(&base, msg("bad")).await.unwrap();
    assert_eq!(bad.status(), 502);
    assert_eq!(bad.json::<Value>().await.unwrap()["fcm_status"], 400);
    assert_eq!(mints.load(Ordering::SeqCst), 2, "access token is cached");

    // Size caps.
    let long = json!({"token": "ok", "title": "t".repeat(201)});
    assert_eq!(push(&base, long).await.unwrap().status(), 413);
    let fat = json!({"token": "ok", "title": "t", "data": {"k": "v".repeat(3100)}});
    assert_eq!(push(&base, fat).await.unwrap().status(), 413);

    // Hourly limit from `limits.push_per_hour` (4 sends counted so far).
    sqlx::query("UPDATE instances SET limits = '{\"push_per_hour\": 5}'")
        .execute(&relay.db)
        .await
        .unwrap();
    assert_eq!(push(&base, msg("ok")).await.unwrap().status(), 200);
    assert_eq!(push(&base, msg("ok")).await.unwrap().status(), 429);
}
