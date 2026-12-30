//! Public webhook ingress: a signed GitHub-style webhook reaches a fake
//! instance (polling `/v1/poll`, answering `/v1/ingress/reply`) and its answer
//! goes back to the sender; refusals, the 202 fallback and the limits.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::{common, start};

fn sign(secret: &[u8], body: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    let tag = ring::hmac::sign(&key, body);
    let hex = tag.as_ref().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    format!("sha256={hex}")
}

/// One poll as the instance: its ingress rows, acknowledging nothing.
async fn ingress_rows(http: &reqwest::Client, base: &str, token: &str) -> Vec<Value> {
    let v: Value = http
        .get(format!("{base}/v1/poll?timeout=5"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "ingress")
        .cloned()
        .collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario, in order
async fn webhook_forwarded_answered_refused_and_limited() {
    let pg = common::Pg::start();
    let (relay, base) = start(&pg).await;
    let http = reqwest::Client::new();
    let mut tokens = Vec::new();
    for name in ["home", "other"] {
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
    let (home, other) = (tokens[0].clone(), tokens[1].clone());
    let ensure = |token: &str| {
        http.post(format!("{base}/v1/ingress"))
            .bearer_auth(token)
            .send()
    };
    let slug_of = |v: Value| {
        v["url"]
            .as_str()
            .unwrap()
            .strip_prefix("https://relay.test/in/")
            .unwrap()
            .to_owned()
    };

    // One slug per instance, the same on every call.
    let slug = slug_of(ensure(&home).await.unwrap().json().await.unwrap());
    assert_eq!(
        slug_of(ensure(&home).await.unwrap().json().await.unwrap()),
        slug
    );
    let inbound = format!("{base}/in/{slug}");

    // A signed webhook: the fake instance checks what arrived and answers.
    let body = br#"{"action":"opened","number":1}"#.to_vec();
    let signature = sign(b"s3cret", &body);
    let instance = tokio::spawn({
        let (http, base, home, signature) =
            (http.clone(), base.clone(), home.clone(), signature.clone());
        async move {
            let rows = ingress_rows(&http, &base, &home).await;
            let row = &rows[0]["body"];
            assert_eq!(row["method"], "POST");
            assert_eq!(row["path"], "/api/webhooks/git%2Dhub", "raw path");
            assert_eq!(row["query"], "x=1");
            assert_eq!(row["client_ip"], "127.0.0.1");
            let headers: Vec<(String, String)> =
                serde_json::from_value(row["headers"].clone()).unwrap();
            let get = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
            assert_eq!(get("x-hub-signature-256").as_deref(), Some(&*signature));
            assert_eq!(get("authorization").as_deref(), Some("Bearer hook"));
            assert_eq!(get("cookie"), None);
            assert_eq!(get("host"), None);
            let got = STANDARD.decode(row["body_b64"].as_str().unwrap()).unwrap();
            assert_eq!(sign(b"s3cret", &got), signature, "bytes unchanged");
            let res = http
                .post(format!("{base}/v1/ingress/reply"))
                .bearer_auth(&home)
                .json(&json!({
                    "seq": rows[0]["seq"], "status": 201,
                    "headers": [["content-type", "application/json"], ["set-cookie", "s=1"]],
                    "body_b64": STANDARD.encode(br#"{"ok":true}"#),
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 204);
            rows[0]["seq"].as_i64().unwrap()
        }
    });
    let res = http
        .post(format!("{inbound}/api/webhooks/git%2Dhub?x=1"))
        .header("x-hub-signature-256", &signature)
        .header("authorization", "Bearer hook")
        .header("cookie", "session=secret")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    assert_eq!(res.headers()["content-type"], "application/json");
    assert_eq!(res.headers()["x-content-type-options"], "nosniff");
    assert_eq!(res.headers()["content-security-policy"], "sandbox");
    assert!(res.headers().get("set-cookie").is_none());
    assert_eq!(res.text().await.unwrap(), r#"{"ok":true}"#);
    let seq = instance.await.unwrap();

    // Another instance cannot answer it; a reply to a non-ingress row neither.
    let foreign = http
        .post(format!("{base}/v1/ingress/reply"))
        .bearer_auth(&other)
        .json(&json!({"seq": seq, "status": 200}))
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), 404);
    let informational = http
        .post(format!("{base}/v1/ingress/reply"))
        .bearer_auth(&home)
        .json(&json!({"seq": seq, "status": 101}))
        .send()
        .await
        .unwrap();
    assert_eq!(informational.status(), 400);

    // Not allow-listed, or an unknown slug: 404 and nothing queued.
    let queued = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM queue WHERE kind = 'ingress'")
            .fetch_one(&relay.db)
            .await
            .unwrap()
    };
    let before = queued().await;
    for url in [
        format!("{inbound}/api/admin/relay"),
        format!("{inbound}/api/webhooks/%2e%2e/admin"),
        format!("{inbound}/api/webhooks/.%09./.%09./api/admin/x"),
        format!("{inbound}/api/webhooks/%0a"),
        format!("{inbound}/api/webhooks/%0D"),
        format!("{inbound}/api/webhooks/a%2Fb"),
        format!("{inbound}/api/webhooks/a%5cb"),
        format!("{inbound}/api/webhooks/.%2E/x"),
        format!("{base}/in/nope/api/webhooks/github"),
    ] {
        assert_eq!(http.post(url).send().await.unwrap().status(), 404);
    }
    assert_eq!(queued().await, before);

    // Over 256 KiB: 413.
    let big = http
        .post(format!("{inbound}/api/webhooks/github"))
        .body(vec![b'a'; 256 * 1024 + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(big.status(), 413);

    // Nobody answers: 202 after the sync window, the row stays queued.
    let t = Instant::now();
    let res = http
        .get(format!("{inbound}/api/channels/whatsapp/webhook"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 202);
    assert!(t.elapsed() >= Duration::from_secs(9));
    assert_eq!(res.json::<Value>().await.unwrap(), json!({"queued": true}));
    assert_eq!(queued().await, before + 1);

    // Rate limit: two requests spent this minute (the 404s and 413 count none).
    sqlx::query("UPDATE instances SET limits = '{\"ingress_per_min\": 2}'")
        .execute(&relay.db)
        .await
        .unwrap();
    let limited = http
        .post(format!("{inbound}/api/webhooks/github"))
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), 429);

    // A full ingress queue refuses too (a separate cap from Telegram's).
    let slug2 = slug_of(ensure(&other).await.unwrap().json().await.unwrap());
    sqlx::query("UPDATE instances SET limits = '{\"ingress_depth\": 0}'")
        .execute(&relay.db)
        .await
        .unwrap();
    let full = http
        .post(format!("{base}/in/{slug2}/api/hooks/incoming/abc"))
        .send()
        .await
        .unwrap();
    assert_eq!(full.status(), 429);

    // A poll answer holds at most 4 MiB of bodies (and always one row).
    let id: String = sqlx::query_scalar("SELECT id::text FROM instances WHERE name = 'home'")
        .fetch_one(&relay.db)
        .await
        .unwrap();
    for _ in 0..2 {
        octipus_relay::enqueue(&relay.db, &id, "raw", &vec![0u8; 3 * 1024 * 1024])
            .await
            .unwrap();
    }
    let polled: Value = http
        .get(format!("{base}/v1/poll?timeout=0"))
        .bearer_auth(&home)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let kinds: Vec<&str> = polled["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == "raw").count(),
        1,
        "{kinds:?}"
    );

    // DELETE retires the slug; the next one differs.
    let res = http
        .delete(format!("{base}/v1/ingress"))
        .bearer_auth(&home)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 204);
    assert_eq!(
        http.post(format!("{inbound}/api/webhooks/github"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_ne!(
        slug_of(ensure(&home).await.unwrap().json().await.unwrap()),
        slug
    );
}
