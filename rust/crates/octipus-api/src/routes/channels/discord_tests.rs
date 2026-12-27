//! Against a stand-in server: the shapes are those Discord documents for API
//! version 10.

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State as AxState};
use axum::routing::{get, post};

use super::*;

const BOT: &str = "900";
const USER: &str = "700";
const CHANNEL: &str = "100";
const DM: &str = "200";

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<(String, Value)>>>);

impl Seen {
    fn push(&self, what: impl Into<String>, body: Value) {
        self.0.lock().unwrap().push((what.into(), body));
    }
    fn take(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
    fn count(&self, what: &str) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(w, _)| w == what)
            .count()
    }
}

/// How the stand-in gateway treats a connection.
#[derive(Clone, Copy, PartialEq)]
enum Gateway {
    Fine,
    /// The Message Content intent is not enabled.
    NoContent,
    BadToken,
    /// Asks the first connection to reconnect.
    Reconnect,
}

async fn gateway(mut socket: WebSocket, seen: Seen, how: Gateway, base: String) {
    let send = |v: Value| Message::text(v.to_string());
    let hello = json!({ "op": 10, "d": { "heartbeat_interval": 45_000 } });
    let _ = socket.send(send(hello)).await;
    while let Some(Ok(Message::Text(t))) = socket.recv().await {
        let v: Value = serde_json::from_str(t.as_str()).unwrap();
        let close = |code| {
            Message::Close(Some(CloseFrame {
                code,
                reason: "".into(),
            }))
        };
        match v["op"].as_u64() {
            Some(1) => {
                let _ = socket.send(send(json!({ "op": 11 }))).await;
            }
            Some(2) => {
                seen.push("identify", v["d"].clone());
                if how == Gateway::BadToken {
                    let _ = socket.send(close(4004)).await;
                } else if how == Gateway::NoContent
                    && v["d"]["intents"].as_u64().unwrap() & MESSAGE_CONTENT != 0
                {
                    let _ = socket.send(close(4014)).await;
                } else {
                    let ready = json!({ "op": 0, "s": 1, "t": "READY", "d": {
                        "user": { "id": BOT }, "session_id": "sess",
                        "resume_gateway_url": format!("{base}/gw") } });
                    let _ = socket.send(send(ready)).await;
                    if how == Gateway::Reconnect {
                        let _ = socket.send(send(json!({ "op": 7 }))).await;
                    }
                }
            }
            Some(6) => {
                seen.push("resume", v["d"].clone());
                let _ = socket
                    .send(send(json!({ "op": 0, "s": 2, "t": "RESUMED", "d": {} })))
                    .await;
            }
            _ => {}
        }
    }
}

/// The calls the adapter makes, refused without the bot's token.
async fn server(how: Gateway) -> (String, Seen, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let ws = format!("ws://{address}");
    let seen = Seen::default();
    let at = ws.clone();
    let rest = axum::Router::new()
        .route(
            "/gateway/bot",
            get(move || {
                let url = format!("{at}/gw");
                async move { axum::Json(json!({ "url": url })) }
            }),
        )
        .route(
            "/users/@me/channels",
            post(
                |AxState(s): AxState<Seen>, axum::Json(b): axum::Json<Value>| async move {
                    s.push("direct", b);
                    axum::Json(json!({ "id": DM }))
                },
            ),
        )
        .route(
            "/channels/{id}",
            get(|Path(id): Path<String>| async move {
                if id == CHANNEL {
                    (StatusCode::OK, axum::Json(json!({ "id": id, "type": 0 }))).into_response()
                } else if id == "77" {
                    // A private thread the bot was removed from.
                    StatusCode::FORBIDDEN.into_response()
                } else {
                    (
                        StatusCode::NOT_FOUND,
                        axum::Json(json!({ "message": "Unknown Channel" })),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/channels/{id}/messages",
            post(
                |AxState(s): AxState<Seen>, Path(id): Path<String>, body: Bytes| async move {
                    // The first send to the busy channel is rate limited.
                    if id == "429" && s.count("limited") == 0 {
                        s.push("limited", Value::Null);
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            axum::Json(json!({ "retry_after": 0.05 })),
                        )
                            .into_response();
                    }
                    let body = serde_json::from_slice(&body)
                        .unwrap_or_else(|_| json!(String::from_utf8_lossy(&body)));
                    s.push(format!("message {id}"), body);
                    axum::Json(json!({ "id": "555" })).into_response()
                },
            ),
        )
        .route(
            "/channels/{id}/messages/{message}/threads",
            post(
                |AxState(s): AxState<Seen>, Path((_, message)): Path<(String, String)>| async move {
                    s.push("thread", json!(message));
                    match message.as_str() {
                        "403" => StatusCode::FORBIDDEN.into_response(),
                        "500" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                        _ => axum::Json(json!({ "id": message })).into_response(),
                    }
                },
            ),
        )
        .layer(axum::middleware::from_fn(
            |req: axum::extract::Request, next: axum::middleware::Next| async move {
                let ok = req
                    .headers()
                    .get("authorization")
                    .is_some_and(|v| v == "Bot dc-token");
                if ok {
                    next.run(req).await
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            },
        ));
    // The gateway takes the token in `Identify`, not in a header.
    let app = rest
        .route(
            "/gw/",
            get(
                move |AxState(s): AxState<Seen>, up: WebSocketUpgrade| async move {
                    up.on_upgrade(move |socket| gateway(socket, s, how, ws))
                },
            ),
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, seen, task)
}

fn adapter(base: &str) -> Arc<Discord> {
    Discord::new("dc-token".into(), Some(base.to_owned()), Weak::new())
}

#[tokio::test]
async fn a_send_to_a_user_opens_the_direct_channel_and_pings_nobody() {
    let (base, seen, server) = server(Gateway::Fine).await;
    let dc = adapter(&base);
    dc.send(USER, &Outbound::text("@everyone hi"))
        .await
        .unwrap();
    let mut reply = Outbound::text("in the thread");
    reply.thread_id = Some("42".into());
    reply.attachments = vec![Attachment {
        kind: "file",
        data: Some(b"REPORT".to_vec()),
        mime_type: "text/plain".into(),
        filename: Some("report.txt".into()),
        ..Attachment::default()
    }];
    dc.send(CHANNEL, &reply).await.unwrap();
    server.abort();
    let calls = seen.take();
    let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "direct",
            "message 200",
            "thread",
            "message 42",
            "message 42"
        ]
    );
    assert_eq!(calls[0].1, json!({ "recipient_id": USER }));
    assert_eq!(
        calls[1].1,
        json!({ "content": "@everyone hi", "allowed_mentions": { "parse": [] } })
    );
    let upload = calls[4].1.as_str().unwrap();
    assert!(
        upload.contains("payload_json")
            && upload.contains("files[0]")
            && upload.contains("report.txt")
            && upload.contains("REPORT"),
        "{upload}"
    );
}

#[tokio::test]
async fn long_text_is_split_a_rate_limit_waited_out_and_a_bad_target_refused() {
    let (base, seen, server) = server(Gateway::Fine).await;
    let dc = adapter(&base);
    dc.send(CHANNEL, &Outbound::text("x".repeat(MAX_MESSAGE + 1)))
        .await
        .unwrap();
    lock(&dc.chats).insert("429".into(), "429".into());
    dc.send("429", &Outbound::text("patient")).await.unwrap();
    for bad in ["", "../users/@me", "general", "1/2"] {
        assert!(dc.send(bad, &Outbound::text("x")).await.is_err(), "{bad}");
    }
    server.abort();
    let sent: Vec<usize> = seen
        .take()
        .iter()
        .filter_map(|(_, b)| b["content"].as_str().map(str::len))
        .collect();
    assert_eq!(sent, [MAX_MESSAGE, 1, "patient".len()]);
}

#[tokio::test]
async fn a_thread_reply_reaches_the_channel_only_where_no_thread_can_be() {
    let (base, seen, server) = server(Gateway::Fine).await;
    let dc = adapter(&base);
    let to = |thread: &str| {
        let mut msg = Outbound::text("secret");
        msg.thread_id = Some(thread.into());
        msg
    };
    // A private thread the bot lost, and a failing server: nothing is posted.
    for thread in ["77", "500"] {
        assert!(dc.send(CHANNEL, &to(thread)).await.is_err(), "{thread}");
    }
    assert_eq!(seen.count("message 100"), 0);
    // A thread seen before is posted to without asking.
    lock(&dc.parents).insert("88".into(), Some(CHANNEL.into()));
    dc.send(CHANNEL, &to("88")).await.unwrap();
    assert_eq!(seen.count("message 88"), 1);
    seen.take();
    // No permission to open threads: a reply in the channel, each part of it,
    // and later ones without asking again.
    let mut long = to("403");
    long.content = "x".repeat(MAX_MESSAGE + 1);
    dc.send(CHANNEL, &long).await.unwrap();
    dc.send(CHANNEL, &to("403")).await.unwrap();
    server.abort();
    let calls = seen.take();
    let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["thread", "message 100", "message 100", "message 100"]
    );
    for (_, sent) in &calls[1..] {
        assert_eq!(sent["message_reference"]["message_id"], "403");
    }
}

#[tokio::test]
async fn a_resume_address_is_given_up_only_after_several_failures() {
    let (base, _, server) = server(Gateway::Fine).await;
    let dc = adapter(&base);
    *lock(&dc.resume) = Some(Resume {
        session: "sess".into(),
        url: "ws://127.0.0.1:1".into(),
    });
    *lock(&dc.seq) = Some(1);
    for attempt in 1..=RESUME_TRIES {
        assert!(matches!(dc.session().await, Ended::Retry(_)));
        assert_eq!(
            lock(&dc.resume).is_some(),
            attempt < RESUME_TRIES,
            "{attempt}"
        );
    }
    server.abort();
}

async fn until(what: impl Fn() -> bool) -> bool {
    for _ in 0..250 {
        if what() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Runs the adapter until `what`, then stops it.
async fn run_until(dc: &Arc<Discord>, what: impl Fn() -> bool) {
    let run = tokio::spawn(Arc::clone(dc).run());
    let reached = until(what).await;
    dc.stop();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("stop ends the loop")
        .unwrap();
    assert!(reached);
    assert!(!dc.connected());
}

#[tokio::test]
async fn it_identifies_with_the_token_and_is_connected_on_ready() {
    let (base, seen, server) = server(Gateway::Fine).await;
    let dc = adapter(&base);
    run_until(&dc, || dc.connected()).await;
    server.abort();
    let identify = seen.take().remove(0).1;
    assert_eq!(identify["token"], "dc-token");
    assert_eq!(identify["intents"], INTENTS | MESSAGE_CONTENT);
    assert_eq!(dc.me.get().unwrap(), BOT);
}

#[tokio::test]
async fn without_the_content_intent_it_connects_with_the_rest() {
    let (base, seen, server) = server(Gateway::NoContent).await;
    let dc = adapter(&base);
    run_until(&dc, || dc.connected()).await;
    server.abort();
    let intents: Vec<Value> = seen
        .take()
        .into_iter()
        .map(|(_, d)| d["intents"].clone())
        .collect();
    assert_eq!(intents, [json!(INTENTS | MESSAGE_CONTENT), json!(INTENTS)]);
}

#[tokio::test]
async fn a_refused_token_ends_the_loop() {
    let (base, seen, server) = server(Gateway::BadToken).await;
    let dc = adapter(&base);
    tokio::time::timeout(Duration::from_secs(5), Arc::clone(&dc).run())
        .await
        .expect("no retry after 4004");
    server.abort();
    assert!(!dc.connected());
    assert_eq!(seen.count("identify"), 1);
}

#[tokio::test]
async fn after_a_reconnect_request_it_resumes_the_session() {
    let (base, seen, server) = server(Gateway::Reconnect).await;
    let dc = adapter(&base);
    run_until(&dc, || seen.count("resume") == 1 && dc.connected()).await;
    server.abort();
    let calls = seen.take();
    assert_eq!(calls[1].0, "resume");
    assert_eq!(
        calls[1].1,
        json!({ "token": "dc-token", "session_id": "sess", "seq": 1 })
    );
}
