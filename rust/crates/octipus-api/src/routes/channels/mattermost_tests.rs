//! Against a stand-in server: the message shapes are those a Mattermost 12
//! server sent.

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{Path, State as AxState};
use axum::routing::{get, post};

use super::*;

const BOT: &str = "botbotbotbotbotbotbotbot01";
const USER: &str = "useruseruseruseruseruser01";
const CHANNEL: &str = "chanchanchanchanchanchan01";
const DM: &str = "dmdmdmdmdmdmdmdmdmdmdmdm01";

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<(String, Value)>>>);

impl Seen {
    fn push(&self, what: impl Into<String>, body: Value) {
        self.0.lock().unwrap().push((what.into(), body));
    }
    fn take(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

/// The calls the adapter makes, refused without the bot's token.
async fn server(hello: bool) -> (String, Seen, tokio::task::JoinHandle<()>) {
    let seen = Seen::default();
    let app = axum::Router::new()
        .route(
            "/api/v4/users/me",
            get(|| async { axum::Json(json!({ "id": BOT, "username": "octipus" })) }),
        )
        .route(
            "/api/v4/channels/direct",
            post(
                |AxState(s): AxState<Seen>, axum::Json(b): axum::Json<Value>| async move {
                    s.push("direct", b);
                    axum::Json(json!({ "id": DM }))
                },
            ),
        )
        .route(
            "/api/v4/channels/{id}",
            get(|Path(id): Path<String>| async move {
                if id == CHANNEL {
                    (StatusCode::OK, axum::Json(json!({ "id": id }))).into_response()
                } else {
                    (
                        StatusCode::NOT_FOUND,
                        axum::Json(json!({ "message": "no" })),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/api/v4/posts",
            post(
                |AxState(s): AxState<Seen>, axum::Json(b): axum::Json<Value>| async move {
                    s.push("post", b);
                    axum::Json(json!({ "id": "postpostpostpostpostpost01" }))
                },
            ),
        )
        .route(
            "/api/v4/files",
            post(|AxState(s): AxState<Seen>, body: Bytes| async move {
                s.push("file", json!(String::from_utf8_lossy(&body)));
                axum::Json(json!({ "file_infos": [{ "id": "filefilefilefilefilefile01" }] }))
            }),
        )
        .route(
            "/api/v4/websocket",
            get(
                move |AxState(s): AxState<Seen>, ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |mut socket| async move {
                        s.push("websocket", Value::Null);
                        if hello {
                            let frame = json!({ "event": "hello", "data": {} });
                            let _ = socket.send(Message::text(frame.to_string())).await;
                        }
                        let dm = json!({ "id": "postpostpostpostpostpost02", "user_id": USER,
                        "channel_id": DM, "message": "hello", "type": "", "props": {} });
                        let bot = json!({ "id": "postpostpostpostpostpost03", "user_id": USER,
                        "channel_id": DM, "message": "beep", "props": { "from_bot": "true" } });
                        for post in [bot, dm] {
                            let frame = json!({ "event": "posted",
                            "data": { "channel_type": "D", "post": post.to_string() } });
                            let _ = socket.send(Message::text(frame.to_string())).await;
                        }
                        // Held open until the adapter leaves.
                        while socket.recv().await.is_some_and(|m| m.is_ok()) {}
                    })
                },
            ),
        )
        .layer(axum::middleware::from_fn(
            |req: axum::extract::Request, next: axum::middleware::Next| async move {
                let ok = req
                    .headers()
                    .get("authorization")
                    .is_some_and(|v| v == "Bearer mm-token");
                if ok {
                    next.run(req).await
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            },
        ))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, seen, task)
}

fn adapter(base: &str) -> Arc<Mattermost> {
    Mattermost::new(&format!("{base}/"), "mm-token".into(), Weak::new())
}

#[tokio::test]
async fn a_send_to_a_user_opens_the_direct_channel_and_a_channel_is_used_as_it_is() {
    let (base, seen, server) = server(true).await;
    let mm = adapter(&base);
    mm.send(USER, &Outbound::text("to you")).await.unwrap();
    let mut reply = Outbound::text("in the thread");
    reply.thread_id = Some("rootrootrootrootrootroot01".into());
    reply.attachments = vec![Attachment {
        kind: "file",
        data: Some(b"REPORT".to_vec()),
        mime_type: "text/plain".into(),
        filename: Some("report.txt".into()),
        ..Attachment::default()
    }];
    mm.send(CHANNEL, &reply).await.unwrap();
    server.abort();
    let calls = seen.take();
    let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["direct", "post", "file", "post"]);
    assert_eq!(calls[0].1, json!([BOT, USER]));
    assert_eq!(calls[1].1, json!({ "channel_id": DM, "message": "to you" }));
    let upload = calls[2].1.as_str().unwrap();
    assert!(
        upload.contains(CHANNEL) && upload.contains("report.txt") && upload.contains("REPORT"),
        "{upload}"
    );
    assert_eq!(calls[3].1["root_id"], "rootrootrootrootrootroot01");
    assert_eq!(
        calls[3].1["file_ids"],
        json!(["filefilefilefilefilefile01"])
    );
}

#[tokio::test]
async fn long_text_is_split_and_a_bad_target_is_refused() {
    let (base, seen, server) = server(true).await;
    let mm = adapter(&base);
    mm.send(CHANNEL, &Outbound::text("x".repeat(MAX_POST + 1)))
        .await
        .unwrap();
    for bad in ["", "../users/me", "~town-square"] {
        assert!(mm.send(bad, &Outbound::text("x")).await.is_err(), "{bad}");
    }
    server.abort();
    let posts: Vec<usize> = seen
        .take()
        .iter()
        .map(|(_, b)| b["message"].as_str().unwrap().len())
        .collect();
    assert_eq!(posts, [MAX_POST, 1]);
}

async fn until(what: impl Fn() -> bool) -> bool {
    for _ in 0..100 {
        if what() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test]
async fn it_is_connected_after_hello_and_stop_ends_the_loop() {
    let (base, seen, server) = server(true).await;
    let mm = adapter(&base);
    let run = tokio::spawn(Arc::clone(&mm).run());
    assert!(until(|| mm.connected()).await);
    assert_eq!(mm.me.get().unwrap().1, "octipus");
    mm.stop();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("stop ends the loop")
        .unwrap();
    assert!(!mm.connected());
    server.abort();
    assert_eq!(seen.take()[0].0, "websocket");
}

/// A server upgrades a websocket for any token and then says nothing.
#[tokio::test]
async fn a_socket_without_hello_is_not_connected() {
    let (base, seen, server) = server(false).await;
    let mm = adapter(&base);
    let run = tokio::spawn(Arc::clone(&mm).run());
    assert!(until(|| !seen.0.lock().unwrap().is_empty()).await);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!mm.connected());
    mm.stop();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("stop ends the loop")
        .unwrap();
    server.abort();
}

#[test]
fn a_post_cannot_notify_a_whole_channel() {
    assert_eq!(
        without_mass_mentions("@all, @Channel and (@here)"),
        "@\u{2060}all, @\u{2060}Channel and (@\u{2060}here)"
    );
    // Underscores around it do not stop Mattermost from notifying.
    assert_eq!(
        without_mass_mentions("_@all_ __@channel__ @here_ @all @here"),
        "_@\u{2060}all_ __@\u{2060}channel__ @\u{2060}here_ @\u{2060}all @\u{2060}here"
    );
    for kept in ["@allison", "@all_hands", "@octipus", "mail a@all.example"] {
        assert_eq!(without_mass_mentions(kept), kept);
    }
}

#[test]
fn bot_and_system_posts_are_not_people_and_files_come_from_this_server() {
    assert!(not_a_person(&json!({ "props": { "from_bot": "true" } })));
    assert!(not_a_person(
        &json!({ "props": { "from_webhook": "true" } })
    ));
    assert!(not_a_person(&json!({ "type": "system_join_channel" })));
    assert!(!not_a_person(&json!({ "type": "", "props": {} })));
    let post = json!({ "metadata": { "files": [{ "id": "../../x" }, { "id": "filefilefilefilefilefile01", "mime_type": "image/png" }] } });
    let files = files_of(&post, "https://mm.test");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].kind, "image");
    assert_eq!(
        files[0].url.as_deref(),
        Some("https://mm.test/api/v4/files/filefilefilefilefilefile01")
    );
}
