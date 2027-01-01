//! The relay against a throwaway Postgres: enroll, poll, enqueue, ack, disable.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../crates/octipus-db/tests/common/mod.rs"]
mod common;
mod ingress;
mod push;
mod slack;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use octipus_relay::Relay;
use serde_json::{Value, json};

async fn start(pg: &common::Pg) -> (Relay, String) {
    let relay = Relay::connect(&pg.url, "https://relay.test".into())
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(octipus_relay::serve(
        relay.clone(),
        listener,
        std::future::pending(),
    ));
    (relay, base)
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario, in order
async fn enroll_poll_enqueue_ack_and_disable() {
    let pg = common::Pg::start();
    let (relay, base) = start(&pg).await;
    let http = reqwest::Client::new();
    let get = |path: &str, token: &str| http.get(format!("{base}{path}")).bearer_auth(token).send();

    assert_eq!(
        http.get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Enroll: the invite works once.
    let invite = octipus_relay::create_invite(&relay.db, Duration::from_secs(60), "test")
        .await
        .unwrap();
    let enroll = |invite: String| {
        http.post(format!("{base}/v1/enroll"))
            .json(&json!({"invite": invite, "name": "workstation"}))
            .send()
    };
    let res = enroll(invite.clone()).await.unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    let id = body["instance_id"].as_str().unwrap().to_owned();
    let token = body["token"].as_str().unwrap().to_owned();
    assert_eq!(enroll(invite).await.unwrap().status(), 403, "single use");
    assert_eq!(enroll("nope".into()).await.unwrap().status(), 403);
    assert_eq!(get("/v1/me", "wrong").await.unwrap().status(), 401);
    let me: Value = get("/v1/me", &token).await.unwrap().json().await.unwrap();
    assert_eq!(me["instance_id"], id.as_str());
    assert_eq!(me["name"], "workstation");

    // An empty queue answers after the timeout with no rows.
    let t = Instant::now();
    let empty: Value = get("/v1/poll?timeout=1", &token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty, json!({"rows": []}));
    assert!(t.elapsed() >= Duration::from_millis(900));

    // A waiting poll is woken by an enqueue, long before its timeout.
    let waiting = tokio::spawn(get("/v1/poll?timeout=20", &token));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = Instant::now();
    let first = octipus_relay::enqueue_json(&relay.db, &id, "test", &json!({"n": 1}))
        .await
        .unwrap();
    let woke: Value = waiting.await.unwrap().unwrap().json().await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert_eq!(
        woke,
        json!({"rows": [{"seq": first, "kind": "test", "body": {"n": 1}}]})
    );

    // Raw bytes come as base64, even when they parse as JSON; `after`
    // acknowledges (deletes) what came before.
    let second = octipus_relay::enqueue(&relay.db, &id, "raw", b"{}")
        .await
        .unwrap();
    let next: Value = get(&format!("/v1/poll?after={first}&timeout=1"), &token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        next,
        json!({"rows": [{"seq": second, "kind": "raw", "body_b64": "e30="}]})
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM queue")
        .fetch_one(&relay.db)
        .await
        .unwrap();
    assert_eq!(left, 1, "the first row is acknowledged");

    // A cursor past the relay's last seq (a restored relay database) is
    // refused instead of deleting rows the instance never saw.
    let stale = get("/v1/poll?after=999&timeout=0", &token).await.unwrap();
    assert_eq!(stale.status(), 409);

    // An enqueue that took its seq first holds the instance row until it
    // commits, so a later enqueue cannot commit a higher seq before it.
    let mut held = relay.db.begin().await.unwrap();
    let third: i64 = sqlx::query_scalar(
        "UPDATE instances SET next_seq = next_seq + 1 WHERE id = $1::uuid RETURNING next_seq",
    )
    .bind(&id)
    .fetch_one(&mut *held)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO queue (instance_id, seq, kind, body) VALUES ($1::uuid, $2, 'slow', '')",
    )
    .bind(&id)
    .bind(third)
    .execute(&mut *held)
    .await
    .unwrap();
    let later = tokio::spawn({
        let (db, id) = (relay.db.clone(), id.clone());
        async move { octipus_relay::enqueue(&db, &id, "fast", b"").await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !later.is_finished(),
        "the later enqueue waits for the earlier one"
    );
    held.commit().await.unwrap();
    let fourth = later.await.unwrap().unwrap();
    assert_eq!(fourth, third + 1);
    let both: Value = get(&format!("/v1/poll?after={second}&timeout=0"), &token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let seqs: Vec<i64> = both["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, [third, fourth]);
    sqlx::query("DELETE FROM queue WHERE seq > $1")
        .bind(second)
        .execute(&relay.db)
        .await
        .unwrap();

    // A full queue refuses telegram rows.
    sqlx::query("UPDATE instances SET limits = '{\"telegram_depth\": 0}'")
        .execute(&relay.db)
        .await
        .unwrap();
    assert!(matches!(
        octipus_relay::enqueue(&relay.db, &id, "telegram", b"{}").await,
        Err(octipus_relay::Error::TooMany(_))
    ));
    // Other kinds are never refused for depth.
    octipus_relay::enqueue(&relay.db, &id, "link", b"{}")
        .await
        .unwrap();

    // Disabled: 403 for its calls and nothing queued for it.
    assert!(
        octipus_relay::set_disabled(&relay.db, &id, true)
            .await
            .unwrap()
    );
    assert_eq!(
        get("/v1/poll?timeout=0", &token).await.unwrap().status(),
        403
    );
    assert!(matches!(
        octipus_relay::enqueue(&relay.db, &id, "x", b"{}").await,
        Err(octipus_relay::Error::Forbidden(_))
    ));
    assert!(
        octipus_relay::set_disabled(&relay.db, &id, false)
            .await
            .unwrap()
    );
    assert_eq!(get("/v1/me", &token).await.unwrap().status(), 200);

    // Leaving removes the instance and its queue.
    let res = http
        .delete(format!("{base}/v1/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 204);
    assert_eq!(get("/v1/me", &token).await.unwrap().status(), 401);
    let (instances, queued): (i64, i64) =
        sqlx::query_as("SELECT (SELECT count(*) FROM instances), (SELECT count(*) FROM queue)")
            .fetch_one(&relay.db)
            .await
            .unwrap();
    assert_eq!((instances, queued), (0, 0));
    assert_eq!(octipus_relay::list(&relay.db).await.unwrap().len(), 0);
}

// ── the shared Telegram bot ─────────────────────────────────────────────

/// Bot API calls the fake received: method and raw body.
type Calls = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

#[derive(Clone, Default)]
struct FakeTg {
    updates: Arc<Mutex<Vec<Value>>>,
    calls: Calls,
}

impl FakeTg {
    fn push(&self, update: Value) {
        self.updates.lock().unwrap().push(update);
    }
    fn sent_to(&self, chat: i64) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "sendMessage")
            .filter_map(|(_, b)| serde_json::from_slice::<Value>(b).ok())
            .filter(|b| b["chat_id"] == chat)
            .collect()
    }
}

/// A stand-in Bot API: `getUpdates` serves pushed updates from `offset`.
async fn fake_telegram() -> (FakeTg, String) {
    use axum::extract::{Path, State};
    let fake = FakeTg::default();
    let app = axum::Router::new()
        .route(
            "/file/{bot}/{*path}",
            axum::routing::get(|Path((bot, path)): Path<(String, String)>| async move {
                assert_eq!(bot, "botREAL");
                format!("content of {path}")
            }),
        )
        .route(
            "/{bot}/{method}",
            axum::routing::post(
                |State(f): State<FakeTg>,
                 Path((bot, method)): Path<(String, String)>,
                 body: axum::body::Bytes| async move {
                    assert_eq!(bot, "botREAL", "the relay calls with the official token");
                    let p: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let result = match method.as_str() {
                        "getMe" => json!({"id": 1, "is_bot": true, "username": "octi_bot"}),
                        "getUpdates" => {
                            let offset = p["offset"].as_i64().unwrap_or(0);
                            let ready: Vec<Value> = f
                                .updates
                                .lock()
                                .unwrap()
                                .iter()
                                .filter(|u| u["update_id"].as_i64().unwrap() >= offset)
                                .cloned()
                                .collect();
                            if ready.is_empty() {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            }
                            json!(ready)
                        }
                        "getFile" => {
                            json!({"file_id": p["file_id"], "file_path": "photos/file_1.jpg"})
                        }
                        _ => json!({"message_id": 7}),
                    };
                    if method != "getUpdates" {
                        f.calls.lock().unwrap().push((method, body.to_vec()));
                    }
                    axum::Json(json!({"ok": true, "result": result}))
                },
            ),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (fake, base)
}

async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let t = Instant::now();
    while !check().await {
        assert!(t.elapsed() < Duration::from_secs(10), "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn message(id: i64, chat: i64, text: &str) -> Value {
    json!({"update_id": id, "message": {
        "message_id": id, "chat": {"id": chat, "type": "private"},
        "from": {"id": chat, "first_name": "Pat"}, "text": text,
    }})
}

#[tokio::test]
async fn telegram_refuses_an_unknown_token_before_reading_the_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let pg = common::Pg::start();
    let relay = Relay::connect(&pg.url, "https://relay.test".into())
        .await
        .unwrap()
        .with_telegram("x".into(), "http://127.0.0.1:1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(octipus_relay::serve(
        relay,
        listener,
        std::future::pending(),
    ));
    // The announced body never comes.
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(
        b"POST /tg/botwrong/sendPhoto HTTP/1.1\r\nHost: x\r\nContent-Length: 19000000\r\n\r\n",
    )
    .await
    .unwrap();
    let mut head = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut head))
        .await
        .expect("answered without the body")
        .unwrap();
    assert_eq!(&head, b"HTTP/1.1 401");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario, in order
async fn telegram_link_forward_refuse_and_unlink() {
    let pg = common::Pg::start();
    let (fake, tg_base) = fake_telegram().await;
    let relay = Relay::connect(&pg.url, "https://relay.test".into())
        .await
        .unwrap()
        .with_telegram("REAL".into(), &tg_base);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(octipus_relay::serve(
        relay.clone(),
        listener,
        std::future::pending(),
    ));
    let http = reqwest::Client::new();
    let mut tokens = Vec::new();
    for name in ["home", "other"] {
        let invite = octipus_relay::create_invite(&relay.db, Duration::from_secs(60), "test")
            .await
            .unwrap();
        let res: Value = http
            .post(format!("{base}/v1/enroll"))
            .json(&json!({"invite": invite, "name": name}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        tokens.push(res["token"].as_str().unwrap().to_owned());
    }
    let (a, b) = (tokens[0].clone(), tokens[1].clone());
    let tg = |token: &str, method: &str, body: Value| {
        http.post(format!("{base}/tg/bot{token}/{method}"))
            .json(&body)
            .send()
    };
    let link_token = |token: &str| {
        http.post(format!("{base}/v1/telegram/link-token"))
            .bearer_auth(token)
            .json(&json!({"account": "pat"}))
            .send()
    };
    let says = |chat: i64, needle: &'static str| {
        let fake = fake.clone();
        async move || {
            fake.sent_to(chat)
                .iter()
                .any(|m| m["text"].as_str().unwrap_or_default().contains(needle))
        }
    };

    // A link token, opened in a chat: the relay names install and account and
    // waits for YES; anything else links nothing.
    let link: Value = link_token(&a).await.unwrap().json().await.unwrap();
    let token = link["token"].as_str().unwrap().to_owned();
    assert_eq!(
        link["url"],
        format!("https://t.me/octi_bot?start={token}").as_str()
    );
    fake.push(message(500, 42, &format!("/start {token}")));
    eventually(
        "confirmation question",
        says(
            42,
            "Link this chat to the Octipus install \"home\" (account pat)? Reply YES",
        ),
    )
    .await;
    fake.push(message(501, 42, "sure"));
    eventually("refusal", says(42, "Not linked.")).await;
    let routes = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routes")
            .fetch_one(&relay.db)
            .await
            .unwrap()
    };
    assert_eq!(routes().await, 0, "a non-YES reply routes nothing");

    // The token is still unspent: open it again and say YES.
    fake.push(message(502, 42, &format!("/start {token}")));
    fake.push(message(503, 42, "yes"));
    let polled: Value = http
        .get(format!("{base}/v1/poll?timeout=10"))
        .bearer_auth(&a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = &polled["rows"][0];
    assert_eq!(row["kind"], "link");
    assert_eq!(row["body"]["token"], token.as_str());
    assert_eq!(row["body"]["chat_id"], 42);
    assert_eq!(row["body"]["user_id"], 42);
    let link_seq = row["seq"].as_i64().unwrap();
    eventually("greeting", says(42, "Linked to your Octipus")).await;
    assert_eq!(routes().await, 1);

    // A spent or unknown link always says it expired, also twice in a row.
    fake.push(message(504, 77, &format!("/start {token}")));
    fake.push(message(505, 77, "/start bogus"));
    eventually("expired twice", async || {
        fake.sent_to(77)
            .iter()
            .filter(|m| m["text"] == octipus_relay::telegram::EXPIRED)
            .count()
            == 2
    })
    .await;
    // Another install's link in an already linked chat is refused before
    // the token is spent.
    let other: Value = link_token(&b).await.unwrap().json().await.unwrap();
    let other_token = other["token"].as_str().unwrap().to_owned();
    fake.push(message(506, 42, &format!("/start {other_token}")));
    eventually(
        "linked elsewhere",
        says(42, "linked to another Octipus install"),
    )
    .await;
    let unspent: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_links")
        .fetch_one(&relay.db)
        .await
        .unwrap();
    assert_eq!(unspent, 1);

    // An inbound message reaches A through getUpdates, not through /v1/poll.
    fake.push(message(507, 42, "hello"));
    let got: Value = tg(&a, "getUpdates", json!({"offset": 0, "timeout": 10}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["ok"], true);
    assert_eq!(got["result"][0]["message"]["text"], "hello");
    let update_id = got["result"][0]["update_id"].as_i64().unwrap();
    assert!(update_id > link_seq);
    let polled: Value = http
        .get(format!("{base}/v1/poll?after={link_seq}&timeout=0"))
        .bearer_auth(&a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(polled, json!({"rows": []}), "/v1/poll skips telegram rows");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM queue WHERE kind = 'telegram'")
        .fetch_one(&relay.db)
        .await
        .unwrap();
    assert_eq!(left, 1, "/v1/poll never acknowledges telegram rows");
    let acked: Value = tg(&a, "getUpdates", json!({"offset": update_id + 1}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(acked["result"], json!([]));
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM queue")
        .fetch_one(&relay.db)
        .await
        .unwrap();
    assert_eq!(left, 0, "offset acknowledges by seq");
    let far = tg(&a, "getUpdates", json!({"offset": i64::MAX}))
        .await
        .unwrap();
    assert_eq!(far.status(), 400, "a bogus offset is refused");
    let me: Value = tg(&a, "getMe", json!({}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["result"]["username"], "octi_bot");

    // Sends: to A's own chat forwarded (chat_id as the checked number, extra
    // parameters dropped), to a foreign or unknown chat refused.
    let sent = tg(
        &a,
        "sendMessage",
        json!({"chat_id": "42", "text": "hi there", "reply_parameters": {"chat_id": 9, "message_id": 1}}),
    )
    .await
    .unwrap();
    assert_eq!(sent.status(), 200);
    let last = fake.sent_to(42).pop().unwrap();
    assert_eq!(last, json!({"chat_id": 42, "text": "hi there"}));
    for (token, chat) in [(&a, 99), (&b, 42)] {
        let res = tg(token, "sendMessage", json!({"chat_id": chat, "text": "x"}))
            .await
            .unwrap();
        assert_eq!(res.status(), 403);
        let v: Value = res.json().await.unwrap();
        assert_eq!(
            v["description"],
            "Forbidden: chat not linked to this install"
        );
    }
    assert_eq!(tg("wrong", "getMe", json!({})).await.unwrap().status(), 401);
    let unknown = tg(&a, "forwardMessage", json!({})).await.unwrap();
    assert_eq!(unknown.status(), 404);
    assert_eq!(unknown.json::<Value>().await.unwrap()["ok"], false);

    // An upload passes through, rebuilt.
    let upload = "--XB\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n 42\r\n--XB\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\nPNGDATA\r\n--XB--\r\n";
    let res = http
        .post(format!("{base}/tg/bot{a}/sendPhoto"))
        .header("content-type", "multipart/form-data; boundary=XB")
        .body(upload)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let photo = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(m, _)| m == "sendPhoto")
        .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
        .unwrap();
    assert!(
        photo.contains("PNGDATA")
            && photo.contains("filename=\"a.png\"")
            && photo.contains("name=\"chat_id\"\r\n\r\n42\r\n"),
        "{photo}"
    );

    // A file is downloadable only by the install whose getFile returned it.
    let f: Value = tg(&a, "getFile", json!({"file_id": "F"}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let path = f["result"]["file_path"].as_str().unwrap();
    let dl = |token: &str| http.get(format!("{base}/tg/file/bot{token}/{path}")).send();
    let mine = dl(&a).await.unwrap();
    assert_eq!(mine.status(), 200);
    assert_eq!(mine.text().await.unwrap(), "content of photos/file_1.jpg");
    assert_eq!(dl(&b).await.unwrap().status(), 404);

    // The outbound limit answers Telegram's 429.
    sqlx::query("UPDATE instances SET limits = '{\"telegram_per_min\": 1}'")
        .execute(&relay.db)
        .await
        .unwrap();
    let limited = tg(&a, "sendMessage", json!({"chat_id": 42, "text": "x"}))
        .await
        .unwrap();
    assert_eq!(limited.status(), 429);
    let v: Value = limited.json().await.unwrap();
    assert!(v["parameters"]["retry_after"].as_u64().unwrap() >= 1);

    // A full telegram queue drops the message and tells the chat.
    sqlx::query("UPDATE instances SET limits = '{\"telegram_depth\": 0}'")
        .execute(&relay.db)
        .await
        .unwrap();
    fake.push(message(508, 42, "anyone home?"));
    eventually("not picking up", says(42, "isn't picking up")).await;

    // An unlinked chat hears the fixed answer once.
    fake.push(message(509, 78, "hi"));
    fake.push(message(510, 78, "anyone?"));
    eventually("offset saved", async || {
        sqlx::query_scalar::<_, String>("SELECT value FROM kv WHERE key = 'telegram_offset'")
            .fetch_optional(&relay.db)
            .await
            .unwrap()
            .as_deref()
            == Some("511")
    })
    .await;
    eventually("fixed answer", async || !fake.sent_to(78).is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let told = fake.sent_to(78);
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["text"], octipus_relay::telegram::NOT_LINKED);

    // /unlink (exempt from the depth cap) removes the route and tells A.
    fake.push(message(511, 42, "/unlink"));
    let polled: Value = http
        .get(format!("{base}/v1/poll?after={link_seq}&timeout=10"))
        .bearer_auth(&a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(polled["rows"][0]["kind"], "unlink");
    assert_eq!(polled["rows"][0]["body"]["user_id"], 42);
    eventually("route gone", async || routes().await == 0).await;

    // An install revokes only its own chats.
    sqlx::query(
        "INSERT INTO routes (kind, key, instance_id)
         SELECT 'telegram_chat', '55', id FROM instances WHERE name = 'home'",
    )
    .execute(&relay.db)
    .await
    .unwrap();
    let revoke = |token: &str| {
        http.delete(format!("{base}/v1/telegram/chats/55"))
            .bearer_auth(token)
            .send()
    };
    assert_eq!(revoke(&b).await.unwrap().status(), 404);
    assert_eq!(revoke(&a).await.unwrap().status(), 204);
    assert_eq!(routes().await, 0);

    // At most 20 open link tokens per install.
    for _ in 0..20 {
        assert_eq!(link_token(&a).await.unwrap().status(), 200);
    }
    assert_eq!(link_token(&a).await.unwrap().status(), 429);
}
