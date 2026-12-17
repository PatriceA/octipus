//! The native request pipeline and the `notifications` group against a
//! throwaway Postgres migrated with the repository's SQL migrations. Needs
//! Docker. Each test owns a container (label `octipus-rust-test=1`),
//! removed on drop, failed or not.
// Helpers outside #[test] functions: a panic is how they fail the test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use futures_util::{SinkExt, StreamExt};
use octipus_agent::swarm::ChildStatus;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, RouteKind, native_route_table, router};
use octipus_core::config::Env;
use octipus_security::crypto::sha256_hex;
use octipus_security::tokens::{hash_api_token, session_cache_key, user_sessions_key};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;

const PASSWORD: &str = "test-only";

#[path = "pipeline_pg/lease_qa.rs"]
mod lease_qa;

/// New space notes must resolve moved links only inside their space and
/// remain discoverable by the deferred indexer, even with an empty slug.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One isolated database and ordered indexing checks.
async fn space_task_note_creation_handles_empty_slugs_moved_links_and_indexing() {
    const TASK: &str = "d1d1d1d1-d1d1-4d1d-8d1d-d1d1d1d1d1d1";
    const MOVED: &str = "d2d2d2d2-d2d2-4d2d-8d2d-d2d2d2d2d2d2";
    let (_pg, pool) = start().await;
    // No reachable Node server: every successful write must be native.
    let (w, _) = dark_world(pool.clone(), &["tasks", "notes", "gateway"]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{BOB}', 'editor');
         INSERT INTO tasks (id, user_id, workspace_id, title) VALUES ('{TASK}', '{ALICE}', '{SPACE}', 'Native');
         INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, frontmatter)
           VALUES ('{MOVED}', '{ALICE}', '{SPACE}', 'new-name', 'Moved', 'body', 'x', '{{\"movedFrom\":[\"old-name\"]}}');
         INSERT INTO notes (user_id, slug, title, body, body_sha256)
           VALUES ('{BOB}', 'private-only', 'Private', 'body', 'x');"
    ))
    .await;
    w.session("edge-bob", BOB, 3_600_000, 0).await;
    let auth = [
        ("authorization", "Bearer edge-bob"),
        ("x-octipus-workspace", SPACE),
    ];
    let uri = format!("/api/tasks/{TASK}/notes");
    let mut created = Vec::new();
    let started = Instant::now();
    for title in [
        "!!!".to_owned(),
        "See [[old-name]] [[private-only]]".to_owned(),
        "x".repeat(200),
    ] {
        let (status, body, kind) = w
            .call_json("POST", &uri, &auth, &json!({"title": title}))
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
        let id = body["note"]["id"].as_str().unwrap().to_owned();
        let (slug, text, author, space): (String, String, String, String) = sqlx::query_as(
            "SELECT slug, body, user_id::text, workspace_id::text FROM notes WHERE id = $1::uuid",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(text, format!("{title}\n\n"));
        assert_eq!((author.as_str(), space.as_str()), (BOB, SPACE));
        if title == "!!!" {
            assert_eq!(slug, "");
        }
        created.push(id);
    }
    // Observation only: scheduler load must never make this test fail.
    eprintln!("three native space note creates: {:?}", started.elapsed());
    let edges: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT to_ref, to_id::text FROM knowledge_links WHERE from_id = $1::uuid ORDER BY to_ref",
    )
    .bind(&created[1])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        edges,
        vec![
            ("old-name".into(), Some(MOVED.into())),
            ("private-only".into(), None)
        ]
    );
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM notes")
        .fetch_one(&pool)
        .await
        .unwrap();
    for invalid in [
        json!({"title": "x".repeat(201)}),
        json!({"title": ""}),
        json!({"title": false}),
    ] {
        let (status, _, _) = w.call_json("POST", &uri, &auth, &invalid).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
    }
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM notes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, before);
    // Poll observable completion, not a sleep that assumes indexing is done.
    tokio::time::timeout(Duration::from_mins(1), async {
        loop {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM index_backlog WHERE kind = 'note' AND source_id = ANY($1::text[])
                 AND owner_user_id = $2::uuid AND workspace_id = $3::uuid",
            ).bind(&created).bind(BOB).bind(SPACE).fetch_one(&pool).await.unwrap();
            if count == 3 { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.expect("all new space notes reach their scoped index backlog");
    let links: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_note_links WHERE task_id = $1::uuid")
            .bind(TASK)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(links, 3);
    pool.close().await;
}

#[tokio::test]
async fn dark_task_writes_coexist_with_space_and_room_routes() {
    let (_pg, pool) = start().await;
    let (w, _) = dark_world(pool.clone(), &["tasks", "spaces", "rooms", "gateway"]);
    seed(&w).await;
    w.session("combined-alice", ALICE, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer combined-alice")];

    // Both sides of the router merge must work in the same application.
    let (status, space, kind) = w
        .call_json("POST", "/api/spaces", &auth, &json!({ "name": "Combined" }))
        .await;
    assert_eq!((status, kind), (StatusCode::CREATED, None), "{space}");
    let rooms_uri = format!("/api/spaces/{}/rooms", space["id"].as_str().unwrap());
    let rooms = w.call("GET", &rooms_uri, &auth).await;
    assert_eq!((rooms.0, rooms.2), (StatusCode::OK, None), "{}", rooms.1);
    assert_eq!(rooms.1["rooms"][0]["title"], "General");
    let (status, list, kind) = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &auth,
            &json!({ "name": "Personal" }),
        )
        .await;
    assert_eq!(
        (status, list, kind),
        (StatusCode::OK, json!({ "name": "Personal" }), None)
    );

    // Invalid requests still pass through authentication and validation.
    let denied = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &[],
            &json!({ "name": "Denied" }),
        )
        .await;
    assert_eq!((denied.0, denied.2), (StatusCode::UNAUTHORIZED, None));
    let invalid = w
        .call_json("POST", "/api/tasks/lists", &auth, &json!({ "name": "" }))
        .await;
    assert_eq!(
        (invalid.0, invalid.2),
        (StatusCode::UNPROCESSABLE_ENTITY, None)
    );

    // Enabling one mechanism cannot enable the other mechanism's routes.
    let (spaces_only, _) = dark_world(pool.clone(), &["spaces", "rooms", "gateway"]);
    let proxied = spaces_only
        .call_json("POST", "/api/tasks/lists", &auth, &json!({ "name": "Off" }))
        .await;
    assert_eq!(
        (proxied.0, proxied.2),
        (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
    );
    let (tasks_only, _) = dark_world(pool, &["tasks", "gateway"]);
    let proxied = tasks_only
        .call_json("POST", "/api/spaces", &auth, &json!({ "name": "Off" }))
        .await;
    assert_eq!(
        (proxied.0, proxied.2),
        (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
    );
    let proxied = tasks_only.call("GET", &rooms_uri, &auth).await;
    assert_eq!(
        (proxied.0, proxied.2),
        (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM task_lists")
            .await
            .as_deref(),
        Some("1"),
        "refused and proxied writes must not create personal lists"
    );
}

#[tokio::test]
async fn dark_spaces_create_atomically_and_hide_rooms_from_nonmembers() {
    let (_pg, pool) = start().await;
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_dark_groups(vec!["spaces".into(), "rooms".into()])
        .with_native(Native::new(pool.clone(), Env::default()));
    let w = World {
        pool: pool.clone(),
        app: router(Arc::new(state)),
    };
    seed(&w).await;
    w.session("dark-alice", ALICE, 3_600_000, 0).await;
    w.session("dark-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer dark-alice")];
    let bob = [("authorization", "Bearer dark-bob")];
    let began = Instant::now();
    let made = w
        .call_json("POST", "/api/spaces", &alice, &json!({"name": "QA shared"}))
        .await;
    assert_eq!((made.0, made.2), (StatusCode::CREATED, None), "{}", made.1);
    let id = made.1["id"].as_str().unwrap();
    let path = format!("/api/spaces/{id}");
    let rooms = w.call("GET", &format!("{path}/rooms"), &alice).await;
    assert_eq!(rooms.0, StatusCode::OK, "{}", rooms.1);
    let room = rooms.1["rooms"].as_array().unwrap().first().unwrap();
    assert_eq!(room["title"], "General");
    assert_eq!(room["unreadCount"], 0);
    for uri in [
        &path,
        &format!("{path}/rooms"),
        &format!("{path}/rooms/{}/messages", room["id"].as_str().unwrap()),
    ] {
        assert_eq!(
            w.call("GET", uri, &bob).await.0,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    let before = w.scalar("SELECT count(*)::text FROM workspaces").await;
    for name in ["", "   ", &"x".repeat(121)] {
        let bad = w
            .call_json("POST", "/api/spaces", &alice, &json!({"name": name}))
            .await;
        assert!(bad.0.is_client_error(), "{}", bad.1);
        assert_eq!(
            w.scalar("SELECT count(*)::text FROM workspaces").await,
            before
        );
    }
    eprintln!(
        "dark spaces create/list/isolation benchmark: {:?}",
        began.elapsed()
    );
    pool.close().await;
}

/// Review finding: `extract(epoch …)` is NUMERIC on Postgres 14+, so a
/// stamped `warned_at` / `paused_at` failed the float decode with HTTP 500.
#[tokio::test]
async fn dark_space_budget_reads_stamped_warned_and_paused() {
    let (_pg, pool) = start().await;
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_dark_groups(vec!["spaces".into(), "rooms".into()])
        .with_native(Native::new(pool.clone(), Env::default()));
    let w = World {
        pool: pool.clone(),
        app: router(Arc::new(state)),
    };
    seed(&w).await;
    w.session("budget-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer budget-alice")];
    let made = w
        .call_json("POST", "/api/spaces", &alice, &json!({"name": "Budgeted"}))
        .await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    let id = made.1["id"].as_str().unwrap().to_owned();
    let path = format!("/api/spaces/{id}/budget");
    for kind in ["space", "space_member"] {
        let put = w
            .call_json(
                "PUT",
                &path,
                &alice,
                &json!({"kind": kind, "period": "month", "limitUsd": 10}),
            )
            .await;
        assert_eq!(put.0, StatusCode::OK, "{kind}: {}", put.1);
    }
    w.exec(&format!(
        "UPDATE spend_budgets SET warned_at = now(), paused_at = now() WHERE scope_kind = 'space' AND scope_ref = '{id}';
         INSERT INTO space_member_notices (workspace_id, user_id, period, warned_at, paused_at)
           VALUES ('{id}', '{ALICE}', 'month', now(), now())"
    ))
    .await;
    let got = w.call("GET", &path, &alice).await;
    assert_eq!(got.0, StatusCode::OK, "{}", got.1);
    let budgets = got.1["budgets"].as_array().unwrap();
    assert_eq!(budgets.len(), 2, "{}", got.1);
    for b in budgets {
        assert_eq!(b["state"], "paused", "{b}");
        for key in ["warnedAt", "pausedAt"] {
            let at = b[key].as_str().unwrap_or_else(|| panic!("{key}: {b}"));
            assert!(at.ends_with('Z') && at.len() == 24, "{key}: {at}");
        }
    }
    pool.close().await;
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Keys and value kinds of a frame, without its values.
fn shape(v: &Value) -> Value {
    match v {
        // The baseline stores the event `timestamp` normalized to `<time>`.
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| {
                    let x = if k == "timestamp" {
                        json!("time")
                    } else {
                        shape(x)
                    };
                    (k.clone(), x)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.first().map(shape).into_iter().collect()),
        Value::String(_) => json!("string"),
        Value::Number(_) => json!("number"),
        Value::Bool(_) => json!("bool"),
        Value::Null => Value::Null,
    }
}

/// The first `type: event` frame of `kind` Node recorded in `40-gateway-native.json`.
fn node_room_frame(kind: &str) -> Value {
    fn find(v: &Value, kind: &str) -> Option<Value> {
        match v {
            Value::Object(m)
                if m.get("type") == Some(&json!("event")) && m["event"]["type"] == kind =>
            {
                Some(v.clone())
            }
            Value::Object(m) => m.values().find_map(|x| find(x, kind)),
            Value::Array(a) => a.iter().find_map(|x| find(x, kind)),
            _ => None,
        }
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../conformance/baseline/40-gateway-native.json");
    find(
        &serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap(),
        kind,
    )
    .unwrap()
}

/// Signs `token` in on the dark `/gateway`; returns the socket and its connection id.
async fn gateway_login(addr: SocketAddr, token: &str) -> (Ws, String) {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    let auth = json!({"type": "auth", "method": "session_token", "clientType": "webchat",
        "clientVersion": "1.0.0", "credentials": {"token": token}});
    ws.send(WsMessage::Text(auth.to_string().into()))
        .await
        .unwrap();
    let ok = next_frame(&mut ws, |f| f["type"] == "auth_ok").await;
    (ws, ok["connectionId"].as_str().unwrap().to_owned())
}

/// How long a socket test waits for an awaited frame. A liveness bound, not
/// a speed check: the test's runtime and its Postgres stall for seconds when
/// the whole workspace suite runs, and a 5 s bound then gave up on frames
/// that were still on their way (`dark_room_frames_replay_the_node_recorded_socket`
/// with its database paused 6 s failed exactly so). nextest's slow-timeout
/// period, so a frame that never comes still fails well before termination.
const FRAME_WAIT: Duration = Duration::from_mins(1);

/// The next text frame matching `want`, skipping others, within [`FRAME_WAIT`].
async fn next_frame(ws: &mut Ws, want: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + FRAME_WAIT;
    loop {
        match tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("frame within FRAME_WAIT")
        {
            Some(Ok(WsMessage::Text(t))) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if want(&v) {
                    return v;
                }
            }
            Some(Ok(_)) => {}
            other => panic!("socket ended: {other:?}"),
        }
    }
}

fn is_event(kind: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "event" && f["event"]["type"] == kind
}

/// Live delivery through the Rust Hub: real sockets on the dark `/gateway`,
/// writes on the dark spaces/rooms routes. `room.subscribe` is the c2s
/// handler of d402553c, so the test grants `room:`/`space:` on the context
/// the way that handler does.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One ordered post → leave → presence sequence.
async fn dark_room_events_reach_live_sockets_in_node_frame_shapes() {
    let (_pg, pool) = start().await;
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(vec!["spaces".into(), "rooms".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    let app = router(Arc::clone(&state));
    let gw = Arc::clone(state.gateway().expect("dark gateway with a database"));
    let w = World {
        pool: pool.clone(),
        app: app.clone(),
    };
    seed(&w).await;
    w.session("live-alice", ALICE, 3_600_000, 0).await;
    w.session("live-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer live-alice")];
    let made = w
        .call_json("POST", "/api/spaces", &alice, &json!({"name": "Live"}))
        .await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    let space = made.1["id"].as_str().unwrap().to_owned();
    let rooms = w
        .call("GET", &format!("/api/spaces/{space}/rooms"), &alice)
        .await;
    let room = rooms.1["rooms"][0]["id"].as_str().unwrap().to_owned();
    w.exec(&format!(
        "INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{space}', '{BOB}', 'editor')"
    ))
    .await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut a, a_id) = gateway_login(addr, "live-alice").await;
    let (mut b, b_id) = gateway_login(addr, "live-bob").await;
    for id in [&a_id, &b_id] {
        gw.with_context(id, |ctx| {
            ctx.resources.insert(format!("room:{room}"));
            ctx.resources.insert(format!("space:{space}"));
        })
        .unwrap();
    }

    // A plain post: `room.message` to both subscribers, Node's frame shape.
    let post = w
        .call_json(
            "POST",
            &format!("/api/spaces/{space}/rooms/{room}/messages"),
            &alice,
            &json!({"content": "Hello room", "clientId": "c-1"}),
        )
        .await;
    assert_eq!(post.0, StatusCode::CREATED, "{}", post.1);
    let node_message = shape(&node_room_frame("room.message"));
    for ws in [&mut a, &mut b] {
        let got = next_frame(ws, is_event("room.message")).await;
        assert_eq!(shape(&got), node_message, "{got}");
        assert_eq!(got["event"]["sessionId"], room.as_str());
        assert_eq!(got["event"]["payload"]["message"]["content"], "Hello room");
        assert_eq!(got["event"]["payload"]["clientId"], "c-1");
    }

    // Bob leaves the space: his socket loses the room (`room.removed`),
    // Alice sees presence without him, in Node's shapes.
    let removed = w
        .call(
            "DELETE",
            &format!("/api/spaces/{space}/members/{BOB}"),
            &alice,
        )
        .await;
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert_eq!(removed.1, json!({"success": true}));
    let gone = next_frame(&mut b, is_event("room.removed")).await;
    assert_eq!(
        gone["event"]["payload"],
        json!({"roomId": room, "reason": "You no longer have access to this room."})
    );
    assert_eq!(gone["event"]["sessionId"], room.as_str());
    let presence = next_frame(&mut a, is_event("room.presence")).await;
    assert_eq!(
        shape(&presence),
        shape(&node_room_frame("room.presence")),
        "{presence}"
    );
    assert_eq!(
        presence["event"]["payload"],
        json!({"roomId": room, "members": [{"userId": ALICE, "username": "alice"}]})
    );
    let space_presence = next_frame(&mut a, is_event("space.presence")).await;
    assert_eq!(
        space_presence["event"]["payload"],
        json!({"spaceId": space, "members": [{"userId": ALICE, "username": "alice"}]})
    );
    assert!(
        space_presence["event"].get("sessionId").is_none(),
        "{space_presence}"
    );
    let bob_ctx = gw.connections_by_user(BOB);
    assert_eq!(bob_ctx.len(), 1, "removal must retain Bob's connection");
    assert!(
        bob_ctx.iter().all(|c| c.resources.is_empty()),
        "Bob keeps no room or space grant: {bob_ctx:?}"
    );

    // Revocation also applies to REST while the revoked socket stays open.
    // Refused writes must not persist; the remaining member can still post.
    let messages = format!("/api/spaces/{space}/rooms/{room}/messages");
    let bob = [("authorization", "Bearer live-bob")];
    assert_eq!(
        w.call("GET", &messages, &bob).await.0,
        StatusCode::NOT_FOUND
    );
    let denied = w
        .call_json("POST", &messages, &bob, &json!({"content": "Revoked"}))
        .await;
    assert_eq!(denied.0, StatusCode::NOT_FOUND, "{}", denied.1);
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE session_id = $1::uuid")
            .bind(&room)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, 1, "revoked post must not reach storage");
    let post = w
        .call_json(
            "POST",
            &messages,
            &alice,
            &json!({"content": "Still a member", "clientId": "c-2"}),
        )
        .await;
    assert_eq!(post.0, StatusCode::CREATED, "{}", post.1);
    let got = next_frame(&mut a, is_event("room.message")).await;
    assert_eq!(got["event"]["payload"]["clientId"], "c-2");
    assert_eq!(
        got["event"]["payload"]["message"]["content"],
        "Still a member"
    );
    // Alice already holds c-2, so the Hub publish is done: Bob's still-open
    // socket must get no `room.message` for it within a bounded window.
    let leaked = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            match b.next().await {
                Some(Ok(WsMessage::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if is_event("room.message")(&frame) {
                        return frame;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("revoked socket must stay open: {other:?}"),
            }
        }
    })
    .await;
    assert!(leaked.is_err(), "revoked Bob received {leaked:?}");

    drop((a, b));
    server.abort();
    let _ = server.await;
    pool.close().await;
}

/// Sends one c2s frame.
async fn send_frame(ws: &mut Ws, frame: Value) {
    ws.send(WsMessage::Text(frame.to_string().into()))
        .await
        .unwrap();
}

/// The real room c2s frames on the dark `/gateway` (`room-handlers.ts`),
/// in the order and with the answers of the `gateway-native` scenario's
/// room and space tests, plus a second member who sees the events.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One ordered frame sequence, as the scenario runs it.
async fn dark_room_frames_answer_like_node_room_handlers() {
    let (_pg, pool) = start().await;
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(vec!["spaces".into(), "rooms".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    let app = router(Arc::clone(&state));
    let gw = Arc::clone(state.gateway().expect("dark gateway with a database"));
    let w = World {
        pool: pool.clone(),
        app: app.clone(),
    };
    seed(&w).await;
    w.session("frames-alice", ALICE, 3_600_000, 0).await;
    w.session("frames-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer frames-alice")];
    let made = w
        .call_json("POST", "/api/spaces", &alice, &json!({"name": "Frames"}))
        .await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    let space = made.1["id"].as_str().unwrap().to_owned();
    let created = w
        .call_json(
            "POST",
            &format!("/api/spaces/{space}/rooms"),
            &alice,
            &json!({"title": "Gateway room", "visibility": "space"}),
        )
        .await;
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    let room = created.1["id"].as_str().unwrap().to_owned();
    w.exec(&format!(
        "INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{space}', '{BOB}', 'editor')"
    ))
    .await;
    let missing = "00000000-0000-4000-8000-00000000dead";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut a, a_id) = gateway_login(addr, "frames-alice").await;
    let (mut b, _) = gateway_login(addr, "frames-bob").await;
    let is_error = |f: &Value| f["type"] == "error";

    // space.subscribe: a foreign space is refused, a member's is acknowledged
    // and followed by space.presence.
    send_frame(
        &mut a,
        json!({"type": "space.subscribe", "spaceId": missing}),
    )
    .await;
    let err = next_frame(&mut a, is_error).await;
    assert_eq!(
        err,
        json!({"type": "error", "code": "FORBIDDEN", "message": format!("Not allowed to subscribe to space:{missing}")})
    );
    send_frame(&mut a, json!({"type": "space.subscribe", "spaceId": space})).await;
    let ack = next_frame(&mut a, |f| f["type"] == "subscribed").await;
    assert_eq!(ack["resources"], json!([format!("space:{space}")]));
    let sp = next_frame(&mut a, is_event("space.presence")).await;
    assert_eq!(
        shape(&sp),
        shape(&node_room_frame("space.presence")),
        "{sp}"
    );

    // room frames, the scenario's order.
    send_frame(&mut a, json!({"type": "room.subscribe", "roomId": missing})).await;
    assert_eq!(next_frame(&mut a, is_error).await["code"], "FORBIDDEN");
    send_frame(&mut a, json!({"type": "room.typing", "roomId": room})).await;
    assert_eq!(
        next_frame(&mut a, is_error).await,
        json!({"type": "error", "code": "FORBIDDEN", "message": "Subscribe to the room first"})
    );
    send_frame(&mut a, json!({"type": "room.subscribe", "roomId": room})).await;
    let ack = next_frame(&mut a, |f| f["type"] == "subscribed").await;
    assert_eq!(ack["resources"], json!([format!("room:{room}")]));
    let presence = next_frame(&mut a, is_event("room.presence")).await;
    assert_eq!(
        shape(&presence),
        shape(&node_room_frame("room.presence")),
        "{presence}"
    );
    let ctx = gw.with_context(&a_id, |c| c.clone()).unwrap();
    assert_eq!(ctx.metadata["presenceWhere"]["id"], room.as_str());
    assert_eq!(ctx.metadata["presenceWhere"]["spaceId"], space.as_str());
    send_frame(&mut b, json!({"type": "room.subscribe", "roomId": room})).await;
    next_frame(&mut b, |f| f["type"] == "subscribed").await;

    send_frame(
        &mut a,
        json!({"type": "room.post", "roomId": room, "content": "  Hello room ", "clientId": "gw-post-1"}),
    )
    .await;
    // `room.message` goes out while the post is stored, before the poster's
    // `room.posted` (Node: `postRoomMessage` fans out, then the reply).
    for ws in [&mut a, &mut b] {
        let got = next_frame(ws, is_event("room.message")).await;
        assert_eq!(
            shape(&got),
            shape(&node_room_frame("room.message")),
            "{got}"
        );
        assert_eq!(got["event"]["payload"]["message"]["content"], "Hello room");
    }
    let posted = next_frame(&mut a, |f| f["type"] == "room.posted").await;
    assert_eq!(posted["clientId"], "gw-post-1");
    assert_eq!(posted["roomId"], room.as_str());
    let message_id = posted["messageId"].as_str().unwrap().to_owned();
    assert_eq!(
        posted.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["type", "roomId", "messageId", "clientId"]
    );

    send_frame(
        &mut a,
        json!({"type": "room.post", "roomId": room, "content": "/help", "clientId": "gw-post-2"}),
    )
    .await;
    let command = next_frame(&mut a, |f| f["type"] == "room.posted").await;
    assert_eq!(command["messageId"], "");
    assert!(command["commandResult"].is_string(), "{command}");
    assert_eq!(
        command.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["type", "roomId", "messageId", "clientId", "commandResult"]
    );

    // JavaScript's command separator includes BOM, but excludes NEL. Queue
    // commands cannot bypass the dark-mode refusal through Unicode spacing.
    send_frame(
        &mut a,
        json!({"type": "room.post", "roomId": room, "content": "/stop\u{feff}queue"}),
    )
    .await;
    assert_eq!(next_frame(&mut a, is_error).await["code"], "UNAVAILABLE");
    send_frame(
        &mut a,
        json!({"type": "room.post", "roomId": room, "content": "/stop\u{85}queue"}),
    )
    .await;
    let nel = next_frame(&mut a, |f| f["type"] == "room.posted").await;
    assert_eq!(
        nel["commandResult"],
        "/stop\u{85}queue is not available in a room. Type /help for the room's commands."
    );

    // An agent-bound post is refused, not stored (Node's queue owns it).
    send_frame(
        &mut a,
        json!({"type": "room.post", "roomId": room, "content": "hi", "addressed": true}),
    )
    .await;
    assert_eq!(next_frame(&mut a, is_error).await["code"], "UNAVAILABLE");

    send_frame(
        &mut a,
        json!({"type": "room.read", "roomId": room, "messageId": message_id}),
    )
    .await;
    let read = next_frame(&mut b, is_event("room.read")).await;
    assert_eq!(
        read["event"]["payload"],
        json!({"roomId": room, "userId": ALICE, "messageId": message_id})
    );
    send_frame(
        &mut a,
        json!({"type": "room.read", "roomId": room, "messageId": missing}),
    )
    .await;
    assert_eq!(
        next_frame(&mut a, is_error).await,
        json!({"type": "error", "code": "INVALID_INPUT", "message": "Unknown message"})
    );

    send_frame(&mut a, json!({"type": "room.typing", "roomId": room})).await;
    let typing = next_frame(&mut b, is_event("room.typing")).await;
    assert_eq!(
        typing["event"]["payload"],
        json!({"roomId": room, "userId": ALICE, "username": "alice"})
    );

    send_frame(
        &mut a,
        json!({"type": "room.cancel_queued", "roomId": room, "messageId": message_id}),
    )
    .await;
    assert_eq!(next_frame(&mut a, is_error).await["code"], "NOT_QUEUED");

    send_frame(
        &mut a,
        json!({"type": "room.post", "roomId": room, "content": "Second post", "clientId": "gw-post-3"}),
    )
    .await;
    next_frame(&mut a, |f| {
        f["type"] == "room.posted" && f["clientId"] == "gw-post-3"
    })
    .await;
    send_frame(&mut a, json!({"type": "room.unsubscribe", "roomId": room})).await;
    send_frame(
        &mut a,
        json!({"type": "room.subscribe", "roomId": room, "afterMessageId": message_id}),
    )
    .await;
    let catchup = next_frame(&mut a, |f| f["type"] == "room.catchup").await;
    assert_eq!(catchup["roomId"], room.as_str());
    assert_eq!(catchup["hasMore"], false);
    let messages = catchup["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "{catchup}");
    assert_eq!(messages[0]["content"], "Second post");

    // Unsubscribed for good: Alice gets no later room event, Bob still does.
    // `ping` is answered inline and may overtake the room worker
    // (`dark_room_pong_overtakes_a_held_unsubscribe`); the next room frame's
    // answer is the barrier, as the worker runs one connection's frames in order.
    send_frame(&mut a, json!({"type": "room.unsubscribe", "roomId": room})).await;
    send_frame(
        &mut a,
        json!({"type": "room.read", "roomId": room, "messageId": missing}),
    )
    .await;
    assert_eq!(next_frame(&mut a, is_error).await["code"], "INVALID_INPUT");
    assert!(
        !gw.with_context(&a_id, |c| c.resources.contains(&format!("room:{room}")))
            .unwrap()
    );
    send_frame(&mut b, json!({"type": "room.typing", "roomId": room})).await;
    next_frame(&mut b, is_event("room.typing")).await;
    let leaked = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            if let Some(Ok(WsMessage::Text(t))) = a.next().await {
                let f: Value = serde_json::from_str(&t).unwrap();
                if is_event("room.typing")(&f) {
                    return f;
                }
            }
        }
    })
    .await;
    assert!(leaked.is_err(), "unsubscribed Alice received {leaked:?}");

    // The other c2s types are the dispatcher's (d402553c): a room is never
    // a personal chat, so `session.stop` on its session is refused as Node's
    // `canActInSession(…, 'chat')` refuses it.
    send_frame(&mut a, json!({"type": "session.stop", "sessionId": room})).await;
    assert_eq!(
        next_frame(&mut a, is_error).await["code"],
        "SESSION_NOT_FOUND"
    );

    // A real message in another room is neither a read marker nor a catch-up
    // cursor for this room. Even the owner must respect the room boundary.
    let other = w
        .call_json(
            "POST",
            &format!("/api/spaces/{space}/rooms"),
            &alice,
            &json!({"title": "Other room", "visibility": "space"}),
        )
        .await;
    assert_eq!(other.0, StatusCode::CREATED, "{}", other.1);
    let other_id = other.1["id"].as_str().unwrap();
    let secret = w
        .call_json(
            "POST",
            &format!("/api/spaces/{space}/rooms/{other_id}/messages"),
            &alice,
            &json!({"content": "Other room only"}),
        )
        .await;
    assert_eq!(secret.0, StatusCode::CREATED, "{}", secret.1);
    let foreign_message = &secret.1["messageId"];
    send_frame(
        &mut a,
        json!({"type": "room.read", "roomId": room, "messageId": foreign_message}),
    )
    .await;
    assert_eq!(next_frame(&mut a, is_error).await["code"], "INVALID_INPUT");
    send_frame(
        &mut a,
        json!({"type": "room.subscribe", "roomId": room, "afterMessageId": foreign_message}),
    )
    .await;
    let catchup = next_frame(&mut a, |f| f["type"] == "room.catchup").await;
    assert_eq!(catchup["messages"], json!([]));
    assert_eq!(catchup["hasMore"], false);

    // A burst arrives without waiting for replies. The per-connection queue
    // must preserve post order, including across asynchronous database work.
    let began = Instant::now();
    for i in 0..16 {
        send_frame(
            &mut a,
            json!({"type": "room.post", "roomId": room, "content": format!("Burst {i}"), "clientId": format!("burst-{i}")}),
        )
        .await;
    }
    for i in 0..16 {
        let posted = next_frame(&mut a, |f| f["type"] == "room.posted").await;
        assert_eq!(posted["clientId"], format!("burst-{i}"));
    }
    eprintln!("room.post burst: 16 acknowledged in {:?}", began.elapsed());

    // Revocation through REST must also invalidate the already-authenticated
    // c2s connection. No reconnect, fresh context, or hand-granted resource.
    let removed = w
        .call(
            "DELETE",
            &format!("/api/spaces/{space}/members/{BOB}"),
            &alice,
        )
        .await;
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    next_frame(&mut b, is_event("room.removed")).await;
    for (frame, code) in [
        (
            json!({"type": "room.post", "roomId": room, "content": "Revoked write"}),
            "NOT_FOUND",
        ),
        (
            json!({"type": "room.read", "roomId": room, "messageId": message_id}),
            "NOT_FOUND",
        ),
        (
            json!({"type": "room.subscribe", "roomId": room}),
            "FORBIDDEN",
        ),
        (
            json!({"type": "space.subscribe", "spaceId": space}),
            "FORBIDDEN",
        ),
        (json!({"type": "room.typing", "roomId": room}), "FORBIDDEN"),
        (
            json!({"type": "room.cancel_queued", "roomId": room, "messageId": message_id}),
            "NOT_FOUND",
        ),
    ] {
        send_frame(&mut b, frame.clone()).await;
        assert_eq!(next_frame(&mut b, is_error).await["code"], code, "{frame}");
    }

    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE session_id = $1::uuid")
            .bind(&room)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        stored, 18,
        "two plain posts plus the ordered burst; revoked post refused"
    );

    drop((a, b));
    server.abort();
    let _ = server.await;
    pool.close().await;
}

/// Node's room socket of `40-gateway-native.json` (the "room frames" test)
/// replayed through the dark Rust gateway and rooms over a real database:
/// the same frames in, after the conformance normalization. The
/// `permission.pending` snapshot provider is the message handler's
/// (d402553c); an empty one stands in, as Node's was empty there.
#[tokio::test]
#[allow(clippy::too_many_lines, clippy::items_after_statements)] // One recorded socket, step by step.
async fn dark_room_frames_replay_the_node_recorded_socket() {
    let (pg, pool) = start().await;
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(vec!["spaces".into(), "rooms".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    let app = router(Arc::clone(&state));
    let gw = Arc::clone(state.gateway().unwrap());
    gw.set_pending_snapshot_provider(Arc::new(|_| {
        Box::pin(async { Ok(json!({"requests": [], "approvals": []})) })
    }));
    let w = World {
        pool: pool.clone(),
        app: app.clone(),
    };
    seed(&w).await;
    // The recorded user: an admin named `conformance_user` (`<uuid:2>`).
    w.exec(&format!(
        "UPDATE users SET username = 'conformance_user' WHERE id = '{ADMIN}'"
    ))
    .await;
    w.session("replay-admin", ADMIN, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer replay-admin")];
    let made = w
        .call_json("POST", "/api/spaces", &admin, &json!({"name": "Gateway"}))
        .await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    let space = made.1["id"].as_str().unwrap().to_owned();
    let created = w
        .call_json(
            "POST",
            &format!("/api/spaces/{space}/rooms"),
            &admin,
            &json!({"title": "Gateway room", "visibility": "space"}),
        )
        .await;
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    let room = created.1["id"].as_str().unwrap().to_owned();
    let missing = "3f3f3f3f-3f3f-4f3f-8f3f-3f3f3f3f3f3f";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    let mut got: Vec<Value> = vec![];
    async fn step(ws: &mut Ws, got: &mut Vec<Value>, out: Value, until: impl Fn(&Value) -> bool) {
        ws.send(WsMessage::Text(out.to_string().into()))
            .await
            .unwrap();
        wait(ws, got, &out, until).await;
    }
    /// Read frames into `got` until one passes `until`; `after` names the
    /// sent frame in the failure, with every frame read since.
    async fn wait(
        ws: &mut Ws,
        got: &mut Vec<Value>,
        after: &Value,
        until: impl Fn(&Value) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + FRAME_WAIT;
        let first = got.len();
        loop {
            let Ok(next) = tokio::time::timeout_at(deadline, ws.next()).await else {
                panic!(
                    "no awaited frame within {FRAME_WAIT:?} of {after}; frames since: {:?}; all: {got:?}",
                    &got[first..]
                );
            };
            match next {
                Some(Ok(WsMessage::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    let done = until(&v);
                    got.push(v);
                    if done {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended: {other:?}"),
            }
        }
    }
    let kind = |k: &'static str| move |f: &Value| f["type"] == k;
    let event = |k: &'static str| move |f: &Value| f["type"] == "event" && f["event"]["type"] == k;
    step(
        &mut ws,
        &mut got,
        json!({"type": "auth", "method": "session_token", "clientType": "webchat",
        "clientVersion": "1.0.0", "credentials": {"token": "replay-admin"}}),
        kind("auth_ok"),
    )
    .await;
    step(
        &mut ws,
        &mut got,
        json!({"type": "subscribe", "patterns": ["*"]}),
        kind("permission.pending"),
    )
    .await;
    // The scenario's frames, in its order.
    step(
        &mut ws,
        &mut got,
        json!({"type": "room.subscribe", "roomId": missing}),
        kind("error"),
    )
    .await;
    step(
        &mut ws,
        &mut got,
        json!({"type": "room.typing", "roomId": room}),
        kind("error"),
    )
    .await;
    step(
        &mut ws,
        &mut got,
        json!({"type": "room.subscribe", "roomId": room}),
        kind("subscribed"),
    )
    .await;
    step(&mut ws, &mut got, json!({"type": "room.post", "roomId": room, "content": "Hello room", "clientId": "gw-post-1"}), kind("room.posted")).await;
    let first = got.last().unwrap()["messageId"]
        .as_str()
        .unwrap()
        .to_owned();
    step(
        &mut ws,
        &mut got,
        json!({"type": "room.post", "roomId": room, "content": "/help", "clientId": "gw-post-2"}),
        kind("room.posted"),
    )
    .await;
    step(
        &mut ws,
        &mut got,
        json!({"type": "room.read", "roomId": room, "messageId": first}),
        event("room.read"),
    )
    .await;
    step(
        &mut ws,
        &mut got,
        json!({"type": "room.typing", "roomId": room}),
        event("room.typing"),
    )
    .await;
    step(
        &mut ws,
        &mut got,
        json!({"type": "room.cancel_queued", "roomId": room, "messageId": first}),
        kind("error"),
    )
    .await;
    // Regression for the gate failure of 8 Dec: the database stalls longer
    // than the old 5 s frame bound while a post is on its way. The post's
    // reply must still come, after the stall, and nothing else may change.
    // The stall length is the condition under test, not a synchronization:
    // the paused database is what holds the reply back.
    let post = json!({"type": "room.post", "roomId": room, "content": "Second post", "clientId": "gw-post-3"});
    docker(&["pause", &pg.0]);
    ws.send(WsMessage::Text(post.to_string().into()))
        .await
        .unwrap();
    // The socket answers while the database is held: the post is waiting.
    step(&mut ws, &mut got, json!({"type": "ping"}), kind("pong")).await;
    // Released off the runtime, so the wait below spans the whole stall.
    let paused = pg.0.clone();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(6));
        docker(&["unpause", &paused]);
    });
    wait(&mut ws, &mut got, &post, kind("room.posted")).await;
    release.join().unwrap();
    let second = got.last().unwrap()["messageId"]
        .as_str()
        .unwrap()
        .to_owned();
    ws.send(WsMessage::Text(
        json!({"type": "room.unsubscribe", "roomId": room})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    step(
        &mut ws,
        &mut got,
        json!({"type": "room.subscribe", "roomId": room, "afterMessageId": first}),
        kind("room.catchup"),
    )
    .await;
    // The two room.presence frames (one per subscribe) come after their
    // replies. Read, not pinged for: a ping per round trip ran into the
    // 60-a-minute ping limit (`RATE_LIMITED`, no `pong`) whenever presence
    // trailed by more round trips than that.
    let resubscribe = json!({"type": "room.subscribe", "afterMessageId": first});
    while got.iter().filter(|f| event("room.presence")(f)).count() < 2 {
        wait(&mut ws, &mut got, &resubscribe, event("room.presence")).await;
    }
    ws.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
        code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
        reason: "".into(),
    }))
    .await
    .unwrap();
    let closed = loop {
        match tokio::time::timeout(FRAME_WAIT, ws.next()).await.unwrap() {
            Some(Ok(WsMessage::Close(f))) => break f.map_or(1005, |f| u16::from(f.code)),
            Some(Ok(WsMessage::Text(t))) => got.push(serde_json::from_str(&t).unwrap()),
            Some(Ok(_)) => {}
            other => panic!("no close echo: {other:?}"),
        }
    };

    // The conformance normalization, as far as these frames need it: ids by
    // role, times, random ids and client ids, the server's zone.
    let uuids = [
        (ADMIN, 2),
        (room.as_str(), 8),
        (missing, 9),
        (first.as_str(), 19),
        (second.as_str(), 24),
    ];
    fn norm(v: &Value, uuids: &[(&str, u32)]) -> Value {
        match v {
            Value::String(s) => {
                let mut s = s.clone();
                for (id, n) in uuids {
                    s = s.replace(id, &format!("<uuid:{n}>"));
                }
                let hex = |len| s.len() == len && s.bytes().all(|c| c.is_ascii_hexdigit());
                if hex(24) || (s.starts_with("<id:") && s.ends_with('>')) {
                    json!("<id>")
                } else if hex(32) {
                    json!("<hex>")
                } else {
                    json!(s)
                }
            }
            Value::Array(a) => Value::Array(a.iter().map(|x| norm(x, uuids)).collect()),
            Value::Object(m) => Value::Object(
                m.iter()
                    .collect::<std::collections::BTreeMap<_, _>>()
                    .into_iter()
                    .map(|(k, x)| {
                        let x = match k.as_str() {
                            "timestamp" | "createdAt" | "serverTime" => json!("<time>"),
                            "serverTimezone" => json!("<tz>"),
                            "clientId" => json!("<id>"),
                            _ => norm(x, uuids),
                        };
                        (k.clone(), x)
                    })
                    .collect(),
            ),
            _ => v.clone(),
        }
    }
    let recorded = {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../conformance/baseline/40-gateway-native.json");
        let b: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        b["ws"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s.to_string().contains("room.catchup"))
            .unwrap()["frames"]
            .as_array()
            .unwrap()
            .clone()
    };
    let sorted = |frames: Vec<Value>| {
        let mut v: Vec<String> = frames.iter().map(|f| norm(f, &uuids).to_string()).collect();
        v.sort();
        v
    };
    let want: Vec<Value> = recorded
        .iter()
        .filter(|f| f["dir"] == "in")
        .map(|f| f["data"].clone())
        .collect();
    // The stall's ping is this replay's own (the recorder keeps no pong).
    got.retain(|f| f["type"] != "pong");
    assert_eq!(sorted(got), sorted(want));
    let close = recorded.iter().find(|f| f["dir"] == "close").unwrap();
    assert_eq!(u64::from(closed), close["data"]["code"].as_u64().unwrap());

    server.abort();
    let _ = server.await;
    pool.close().await;
}

/// A replay assertion can unwind while Postgres is paused. Both normal and
/// failing exits must remove that container, without waiting for an unpause.
#[tokio::test]
async fn dark_room_paused_database_cleanup_on_success_and_panic() {
    for fail in [false, true] {
        let (pg, pool) = start().await;
        let name = pg.0.clone();
        pool.close().await;
        docker(&["pause", &name]);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _owned_database = pg;
            assert!(!fail, "intentional replay failure while database is paused");
        }));
        assert_eq!(result.is_err(), fail);
        let remaining = docker(&[
            "ps",
            "-a",
            "--filter",
            &format!("name=^{name}$"),
            "--format",
            "{{.Names}}",
        ]);
        assert!(
            remaining.trim().is_empty(),
            "paused database leaked: {remaining}"
        );
    }
}

/// The ordering race behind the replay's gate failure of 8 Dec (c77ff4bb).
/// `ping` is answered inline by the gateway (`route_message`), while a
/// `room.subscribe` runs in the connection's room worker, and its
/// `room.presence` frame follows only after more database work. So pongs overtake
/// presence. The old replay polled for presence with one `ping` per round
/// trip. Once presence trailed by more than 60 of them, the 61st ping got
/// `RATE_LIMITED` instead of `pong`, and the poll timed out at
/// `pipeline_pg.rs:926` ("frame within 5 s") however short the delay. The
/// held database makes the trailing deterministic here; nothing waits on time.
#[tokio::test]
async fn dark_room_presence_trails_out_of_band_pings_into_the_ping_limit() {
    let (pg, pool) = start().await;
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(vec!["spaces".into(), "rooms".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    let app = router(Arc::clone(&state));
    state
        .gateway()
        .unwrap()
        .set_pending_snapshot_provider(Arc::new(|_| {
            Box::pin(async { Ok(json!({"requests": [], "approvals": []})) })
        }));
    let w = World {
        pool: pool.clone(),
        app: app.clone(),
    };
    seed(&w).await;
    w.session("race-admin", ADMIN, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer race-admin")];
    let made = w
        .call_json("POST", "/api/spaces", &admin, &json!({"name": "Race"}))
        .await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    let space = made.1["id"].as_str().unwrap().to_owned();
    let created = w
        .call_json(
            "POST",
            &format!("/api/spaces/{space}/rooms"),
            &admin,
            &json!({"title": "Race room", "visibility": "space"}),
        )
        .await;
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    let room = created.1["id"].as_str().unwrap().to_owned();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    send_frame(
        &mut ws,
        json!({"type": "auth", "method": "session_token", "clientType": "webchat",
        "clientVersion": "1.0.0", "credentials": {"token": "race-admin"}}),
    )
    .await;
    next_frame(&mut ws, |f| f["type"] == "auth_ok").await;
    send_frame(&mut ws, json!({"type": "subscribe", "patterns": ["*"]})).await;
    next_frame(&mut ws, |f| f["type"] == "permission.pending").await;

    // Hold the database: the subscribe's room work, and with it presence,
    // cannot finish until the unpause.
    docker(&["pause", &pg.0]);
    send_frame(&mut ws, json!({"type": "room.subscribe", "roomId": room})).await;
    // The old fixture's poll, verbatim in effect: one ping per round trip
    // until presence is in. Every reply is recorded.
    let mut seen: Vec<Value> = vec![];
    let mut pongs = 0;
    let limited = loop {
        send_frame(&mut ws, json!({"type": "ping"})).await;
        let reply = next_frame(&mut ws, |f| {
            f["type"] == "pong" || f["type"] == "error" || is_event("room.presence")(f)
        })
        .await;
        seen.push(reply.clone());
        match reply["type"].as_str() {
            Some("pong") => pongs += 1,
            _ => break reply,
        }
    };
    docker(&["unpause", &pg.0]);
    // Ordering: 60 pongs overtook the pending subscribe, then the limit.
    assert_eq!(pongs, 60, "replies: {seen:?}");
    assert_eq!(limited["type"], "error", "{limited}");
    assert_eq!(limited["code"], "RATE_LIMITED", "{limited}");
    // Nothing was lost: the room frames follow, in the worker's order.
    let subscribed = next_frame(&mut ws, |f| f["type"] == "subscribed").await;
    assert_eq!(subscribed["resources"], json!([format!("room:{room}")]));
    let presence = next_frame(&mut ws, is_event("room.presence")).await;
    assert_eq!(presence["event"]["payload"]["roomId"], room, "{presence}");

    drop(ws);
    server.abort();
    let _ = server.await;
    pool.close().await;
}

/// Why `dark_room_frames_answer_like_node_room_handlers` may not use `pong`
/// as an unsubscribe barrier: it failed in full workspace run
/// 20261209T034322Z-107651-3762 at the `!resources.contains("room:<id>")`
/// assertion after `room.unsubscribe`, `ping`, `pong`. `ping` is answered
/// inline, room frames run in the connection's worker. With the database
/// paused under an earlier room frame, the queued unsubscribe provably has
/// not run when `pong` arrives; the worker's next answer is the real barrier.
#[tokio::test]
async fn dark_room_pong_overtakes_a_held_unsubscribe() {
    // After initial presence, reject unexpected frames instead of filtering
    // responses that could falsely satisfy a later barrier.
    async fn exact_frame(ws: &mut Ws) -> Value {
        match tokio::time::timeout(FRAME_WAIT, ws.next())
            .await
            .expect("frame within FRAME_WAIT")
        {
            Some(Ok(WsMessage::Text(text))) => serde_json::from_str(&text).unwrap(),
            other => panic!("expected next text frame, got {other:?}"),
        }
    }
    let (pg, pool) = start().await;
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(vec!["spaces".into(), "rooms".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    let app = router(Arc::clone(&state));
    let gw = Arc::clone(state.gateway().expect("dark gateway with a database"));
    let w = World {
        pool: pool.clone(),
        app: app.clone(),
    };
    seed(&w).await;
    w.session("held-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer held-alice")];
    let made = w
        .call_json("POST", "/api/spaces", &alice, &json!({"name": "Held"}))
        .await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    let space = made.1["id"].as_str().unwrap().to_owned();
    let created = w
        .call_json(
            "POST",
            &format!("/api/spaces/{space}/rooms"),
            &alice,
            &json!({"title": "Held room", "visibility": "space"}),
        )
        .await;
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    let room = created.1["id"].as_str().unwrap().to_owned();
    let missing = "00000000-0000-4000-8000-00000000dead";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut a, a_id) = gateway_login(addr, "held-alice").await;
    send_frame(&mut a, json!({"type": "room.subscribe", "roomId": room})).await;
    next_frame(&mut a, is_event("room.presence")).await;
    let subscribed = || {
        gw.with_context(&a_id, |c| c.resources.contains(&format!("room:{room}")))
            .unwrap()
    };
    assert!(subscribed());

    let invalid = json!({"type": "error", "code": "INVALID_INPUT", "message": "Unknown message"});
    let read_missing = json!({"type": "room.read", "roomId": room, "messageId": missing});
    // Held: the room.read blocks the worker on the paused database, the
    // unsubscribe queues behind it, the ping does not.
    docker(&["pause", &pg.0]);
    send_frame(&mut a, read_missing.clone()).await;
    send_frame(&mut a, json!({"type": "room.unsubscribe", "roomId": room})).await;
    // Duplicate unsubscribe is silent and idempotent, including while queued.
    send_frame(&mut a, json!({"type": "room.unsubscribe", "roomId": room})).await;
    send_frame(&mut a, read_missing.clone()).await;
    send_frame(&mut a, json!({"type": "ping"})).await;
    assert_eq!(exact_frame(&mut a).await["type"], "pong");
    let after_pong = subscribed();
    docker(&["unpause", &pg.0]);
    assert!(after_pong, "the held unsubscribe ran before pong");
    assert_eq!(exact_frame(&mut a).await, invalid);
    // The queued barrier answers only after both unsubscribes have run.
    assert_eq!(exact_frame(&mut a).await, invalid);
    assert!(!subscribed());

    // Rejoining after a completed unsubscribe must restore the resource.
    let began = Instant::now();
    send_frame(&mut a, json!({"type": "room.subscribe", "roomId": room})).await;
    assert_eq!(
        exact_frame(&mut a).await,
        json!({"type": "subscribed", "resources": [format!("room:{room}")]})
    );
    let presence = exact_frame(&mut a).await;
    assert!(is_event("room.presence")(&presence), "{presence}");
    assert!(subscribed());
    send_frame(&mut a, json!({"type": "room.unsubscribe", "roomId": room})).await;
    send_frame(&mut a, read_missing).await;
    assert_eq!(exact_frame(&mut a).await, invalid);
    assert!(!subscribed());
    // Observational benchmark: no machine-dependent latency threshold.
    eprintln!(
        "room resubscribe/unsubscribe barrier: {:?}",
        began.elapsed()
    );

    drop(a);
    server.abort();
    let _ = server.await;
    pool.close().await;
}

fn docker(args: &[&str]) -> String {
    let mut cmd = Command::new("docker");
    if args.first() == Some(&"run") {
        cmd.arg("run");
        if let Ok(lane) = std::env::var("OCTIPUS_LANE_ID") {
            cmd.args(["--label", &format!("octipus.lane={lane}")]);
        }
        cmd.args(&args[1..]);
    } else {
        cmd.args(args);
    }
    let out = cmd.output().expect("docker must be installed");
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[path = "../../octipus-db/tests/common/reaper.rs"]
mod reaper;
use reaper::Reaper;

/// The container, removed on drop or by the [`Reaper`] if the test process
/// dies without dropping.
struct Pg(String, Option<Reaper>);

impl Drop for Pg {
    fn drop(&mut self) {
        if let Some(reaper) = self.1.take() {
            reaper.remove();
        }
    }
}

async fn start() -> (Pg, PgPool) {
    static NEXT_CONTAINER: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "octipus-rust-db-test-pipeline-{}-{}",
        std::process::id(),
        NEXT_CONTAINER.fetch_add(1, Ordering::Relaxed)
    );
    let reaper = Reaper::arm(&name);
    docker(&[
        "run",
        "-d",
        "--name",
        &name,
        "--label",
        "octipus-rust-test=1",
        "-e",
        &format!("POSTGRES_PASSWORD={PASSWORD}"),
        "-e",
        "POSTGRES_DB=octipus",
        "-p",
        "127.0.0.1::5432",
        "pgvector/pgvector:pg18",
        // Per-query call counts for N+1 checks.
        "-c",
        "shared_preload_libraries=pg_stat_statements",
    ]);
    let pg = Pg(name, Some(reaper));
    let port = docker(&["port", &pg.0, "5432/tcp"]);
    let port = port
        .lines()
        .next()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .to_owned();
    let url = format!("postgres://postgres:{PASSWORD}@127.0.0.1:{port}/octipus");
    let deadline = Instant::now() + Duration::from_mins(1);
    while !Command::new("docker")
        .args([
            "exec",
            &pg.0,
            "pg_isready",
            "-h",
            "127.0.0.1",
            "-U",
            "postgres",
            "-d",
            "octipus",
        ])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        assert!(Instant::now() < deadline, "Postgres not ready in 60 s");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let pool = PgPool::connect(&url).await.unwrap();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../src/db/migrations");
    let migrations = octipus_db::read_migrations(&dir).unwrap();
    let mut conn = pool.acquire().await.unwrap();
    octipus_db::migrate(&mut conn, &migrations).await.unwrap();
    drop(conn);
    (pg, pool)
}

struct World {
    pool: PgPool,
    app: Router,
}

impl World {
    fn new(pool: PgPool, env: &[(&str, &str)]) -> Self {
        // Nothing listens on port 1: a delegated request comes back as a proxied 502.
        Self::with_upstream(pool, env, "http://127.0.0.1:1")
    }

    fn with_upstream(pool: PgPool, env: &[(&str, &str)], upstream: &str) -> Self {
        let env: Env = env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        // The Phase 2 front: these tests use writes to the cutover groups
        // (admin quotas, skills reload, notes, tasks) as Node writes.
        let state = AppState::new(None, &upstream.parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env))
            .with_dark_groups(Vec::new());
        Self {
            pool,
            app: router(Arc::new(state)),
        }
    }

    /// The production front: every cutover group (c9764a53) served here.
    fn cutover(pool: PgPool) -> Self {
        let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default()));
        Self {
            pool,
            app: router(Arc::new(state)),
        }
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value, Option<RouteKind>, axum::http::HeaderMap) {
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let mut req = req.body(Body::empty()).unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (status, kind, headers) = (
            res.status(),
            res.extensions().get::<RouteKind>().copied(),
            res.headers().clone(),
        );
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(Value::Null),
            kind,
            headers,
        )
    }

    /// A request with a JSON body, as the web client sends it.
    async fn call_json(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> (StatusCode, Value, Option<RouteKind>) {
        let text = body.to_string();
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("content-length", text.len().to_string());
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let mut req = req.body(Body::from(text)).unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (status, kind) = (res.status(), res.extensions().get::<RouteKind>().copied());
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(Value::Null),
            kind,
        )
    }

    async fn exec(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// `SettingsService.set` as Node runs it: the row, then the notification.
    async fn set_setting(&self, key: &str, raw: &str, value_type: &str, value: Value) {
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, 'test')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        )
        .bind(key)
        .bind(raw)
        .bind(value_type)
        .execute(&self.pool)
        .await
        .unwrap();
        octipus_db::pubsub::publish(
            &self.pool,
            "settings:changed",
            &json!({ "key": key, "value": value, "oldValue": null }),
        )
        .await
        .unwrap();
    }

    /// A write the front hands to Node (none listens: 502), as the client
    /// that changed something through Node sees it.
    async fn node_write(&self, method: &str, uri: &str) {
        let (status, _, kind, _) = self.call(method, uri, &[]).await;
        assert_eq!(
            (status, kind),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
        );
    }

    async fn scalar(&self, sql: &str) -> Option<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    /// A session as `SessionManager.create` stores it.
    async fn session(&self, token: &str, user_id: &str, expires_in_ms: i64, active_ago_ms: i64) {
        let now = chrono_ms();
        let iso = |ms: i64| sqlx_iso(ms);
        let value = json!({
            "userId": user_id, "username": "stale", "isAdmin": false,
            "createdAt": iso(now), "expiresAt": iso(now + expires_in_ms), "lastActivityAt": iso(now - active_ago_ms),
        });
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(session_cache_key(token))
            .bind(value.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// The newest `api_request` row for `path` with this status (the insert is async).
    async fn audit(&self, path: &str, status: u16) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let row: Option<String> = sqlx::query_scalar(
                "SELECT json_build_object('user', user_id, 'ip', host(ip_address), 'ua', user_agent, 'type', resource_type, 'details', details)::text
                 FROM audit_log WHERE action = 'api_request' AND details->>'path' = $1 AND details->>'status' = $2
                 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(path)
            .bind(status.to_string())
            .fetch_optional(&self.pool)
            .await
            .unwrap();
            if let Some(r) = row {
                return serde_json::from_str(&r).unwrap();
            }
            assert!(Instant::now() < deadline, "no audit row for {path}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn chrono_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// `Date.toISOString` of `ms`, computed by hand (days from civil).
fn sqlx_iso(ms: i64) -> String {
    let (secs, millis) = (ms.div_euclid(1000), ms.rem_euclid(1000));
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const ADMIN: &str = "33333333-3333-4333-8333-333333333333";
const NODEF: &str = "44444444-4444-4444-8444-444444444444";
const WS_A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const WS_A2: &str = "abababab-abab-4bab-8bab-abababababab";
const WS_B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const WS_ADMIN: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const SPACE: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const N_A1: &str = "a1a1a1a1-a1a1-41a1-81a1-a1a1a1a1a1a1";
const N_B1: &str = "b1b1b1b1-b1b1-41b1-81b1-b1b1b1b1b1b1";

#[tokio::test]
#[allow(clippy::too_many_lines)] // One isolated DB; rejected writes must preserve the lifecycle.
async fn remaining_case_links_batch_both_kinds_without_cross_kind_or_admin_leaks() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[("MODULES_ENABLED", "business")]);
    seed(&w).await;
    w.session("batch-alice", ALICE, 3_600_000, 0).await;
    w.session("batch-admin", ADMIN, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer batch-alice")];
    let admin = [("authorization", "Bearer batch-admin")];
    let case_id = "ba7c0000-0000-4000-8000-000000000001";
    let type_id = "ba7c0000-0000-4000-8000-000000000002";
    let foreign_id = "ba7c0000-0000-4000-8000-000000000003";
    let gone_id = "ba7c0000-0000-4000-8000-000000000004";
    let path = format!("/api/cases/{case_id}");
    // Same UUID in both tables catches a batch map accidentally keyed only by id.
    // Distinct timestamps make ordering deterministic, independent of heap order.
    w.exec(&format!(
        "INSERT INTO cases (id, user_id, title) VALUES ('{case_id}', '{ALICE}', 'Mixed');
         INSERT INTO record_types (id, user_id, key, name)
           VALUES ('{type_id}', '{ALICE}', 'batch', 'Untitled batch record');
         INSERT INTO contacts (id, user_id, name)
           SELECT md5('batch-' || i)::uuid, '{ALICE}', 'c' || i FROM generate_series(0, 63) i;
         INSERT INTO records (id, user_id, type_id, title)
           SELECT md5('batch-' || i)::uuid, '{ALICE}', '{type_id}',
             CASE WHEN i = 0 THEN NULL ELSE 'r' || i END FROM generate_series(0, 63) i;
         INSERT INTO case_links (case_id, entity_type, entity_id, role, created_at)
           SELECT '{case_id}', kind, md5('batch-' || i)::uuid, kind || i,
             '2026-01-01'::timestamptz + (2 * i + n) * interval '1 second'
           FROM generate_series(0, 63) i CROSS JOIN (VALUES ('contact', 0), ('record', 1)) k(kind, n);
         INSERT INTO contacts (id, user_id, name) VALUES ('{foreign_id}', '{BOB}', 'Foreign contact');
         INSERT INTO records (id, user_id, type_id, title)
           VALUES ('{foreign_id}', '{BOB}', '{type_id}', 'Foreign record');
         INSERT INTO case_links (case_id, entity_type, entity_id, created_at)
           SELECT '{case_id}', kind, id::uuid, '2026-01-02'::timestamptz + n * interval '1 second'
           FROM (VALUES ('contact', '{foreign_id}', 0), ('record', '{foreign_id}', 1),
                        ('contact', '{gone_id}', 2), ('record', '{gone_id}', 3)) k(kind, id, n);
         CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
         SELECT pg_stat_statements_reset();"
    ))
    .await;
    let began = Instant::now();
    let res = w.call("GET", &path, &alice).await;
    assert_eq!((res.0, res.2), (StatusCode::OK, None), "{}", res.1);
    let links = res.1["links"].as_array().unwrap();
    assert_eq!(links.len(), 128);
    for (i, pair) in links.chunks_exact(2).enumerate() {
        assert_eq!(pair[0]["entityType"], "contact");
        assert_eq!(pair[1]["entityType"], "record");
        assert_eq!(pair[0]["entityId"], pair[1]["entityId"]);
        assert_eq!(pair[0]["label"], format!("c{i}"));
        assert_eq!(pair[0]["role"], format!("contact{i}"));
        assert_eq!(pair[1]["role"], format!("record{i}"));
        assert_eq!(pair[1]["detail"], "batch");
        assert_eq!(
            pair[1]["label"],
            if i == 0 {
                "Untitled batch record".into()
            } else {
                format!("r{i}")
            }
        );
    }
    eprintln!(
        "mixed case detail benchmark: 128 links in {:?}",
        began.elapsed()
    );
    for query in [
        "%FROM contacts c WHERE c.id%",
        "%FROM records r LEFT JOIN record_types t%",
    ] {
        assert_eq!(
            w.scalar(&format!(
                "SELECT sum(calls)::text FROM pg_stat_statements WHERE query LIKE '{query}'"
            ))
            .await
            .as_deref(),
            Some("1"),
            "one batched resolution per kind: {query}"
        );
    }
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM case_links")
            .await
            .as_deref(),
        Some("130"),
        "prune two dangling links; keep both live foreign links"
    );
    let res = w.call("GET", &path, &admin).await;
    assert_eq!((res.0, res.2), (StatusCode::OK, None), "{}", res.1);
    let links = res.1["links"].as_array().unwrap();
    assert_eq!(links.len(), 65);
    assert!(
        links.iter().all(|l| l["entityType"] == "contact"),
        "admin bypass is contact-only"
    );
    assert_eq!(links.last().unwrap()["label"], "Foreign contact");
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM case_links")
            .await
            .as_deref(),
        Some("130"),
        "admin's hidden records remain live"
    );
    let invalid = w
        .call_json(
            "POST",
            &format!("{path}/links"),
            &alice,
            &json!({"entityType": "record", "entityId": "not-a-uuid"}),
        )
        .await;
    assert_eq!((invalid.0, invalid.2), (StatusCode::BAD_REQUEST, None));
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM case_links")
            .await
            .as_deref(),
        Some("130")
    );
    w.exec("DELETE FROM case_links").await;
    let empty = w.call("GET", &path, &alice).await;
    assert_eq!((empty.0, empty.2), (StatusCode::OK, None));
    assert_eq!(empty.1["links"], json!([]));
    pool.close().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One isolated database, ordered lifecycle and rollback checks.
async fn remaining_records_cases_validation_isolation_and_link_cleanup() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[("MODULES_ENABLED", "business")]);
    seed(&w).await;
    w.session("remaining-alice", ALICE, 3_600_000, 0).await;
    w.session("remaining-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer remaining-alice")];
    let bob = [("authorization", "Bearer remaining-bob")];
    let shape = json!({
        "key": "qa_invoice", "name": "Invoice", "titleField": "customer",
        "fields": [{"key": "customer", "label": "Customer", "type": "text", "required": true},
                   {"key": "state", "label": "State", "type": "select", "options": ["new", "paid"]}]
    });
    let made = w
        .call_json("POST", "/api/record-types", &alice, &shape)
        .await;
    assert_eq!((made.0, made.2), (StatusCode::OK, None), "{}", made.1);
    let type_path = format!("/api/record-types/{}", made.1["id"].as_str().unwrap());
    let invalid = w
        .call_json(
            "POST",
            "/api/records",
            &alice,
            &json!({"type": "qa_invoice", "data": {"state": "unknown"}}),
        )
        .await;
    assert_eq!(invalid.0, StatusCode::BAD_REQUEST, "{}", invalid.1);
    assert!(!invalid.1["problems"].as_array().unwrap().is_empty());
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM records")
            .await
            .as_deref(),
        Some("0")
    );
    let made = w
        .call_json(
            "POST",
            "/api/records",
            &alice,
            &json!({"type": "qa_invoice", "data": {"customer": "ACME", "state": "new"}}),
        )
        .await;
    assert_eq!((made.0, made.2), (StatusCode::OK, None), "{}", made.1);
    assert_eq!(made.1["title"], "ACME");
    let record_id = made.1["id"].as_str().unwrap().to_owned();
    let record_path = format!("/api/records/{record_id}");
    let before = w.call("GET", &record_path, &alice).await.1;
    for (headers, data, status) in [
        (&alice, json!({"customer": ""}), StatusCode::BAD_REQUEST),
        (&bob, json!({"customer": "Stolen"}), StatusCode::NOT_FOUND),
    ] {
        let res = w
            .call_json("PATCH", &record_path, headers, &json!({"data": data}))
            .await;
        assert_eq!((res.0, res.2), (status, None), "{}", res.1);
        assert_eq!(w.call("GET", &record_path, &alice).await.1, before);
    }
    for path in [&type_path, &record_path] {
        assert_eq!(w.call("GET", path, &bob).await.0, StatusCode::NOT_FOUND);
        assert_eq!(w.call("DELETE", path, &bob).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        w.call("DELETE", &type_path, &alice).await.0,
        StatusCode::BAD_REQUEST
    );
    let made = w
        .call_json(
            "POST",
            "/api/cases",
            &alice,
            &json!({"title": "  Claim  ", "status": "open", "assigneeUserId": ALICE}),
        )
        .await;
    assert_eq!((made.0, made.2), (StatusCode::OK, None), "{}", made.1);
    assert_eq!(made.1["title"], "Claim");
    assert!(made.1["closedAt"].is_null());
    let case_path = format!("/api/cases/{}", made.1["id"].as_str().unwrap());
    let before = w.call("GET", &case_path, &alice).await.1;
    for (body, status) in [
        (json!({"title": " "}), StatusCode::BAD_REQUEST),
        (
            json!({"status": "closed"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (json!({"assigneeUserId": BOB}), StatusCode::BAD_REQUEST),
        (
            json!({"title": "😀".repeat(251)}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let res = w.call_json("PATCH", &case_path, &alice, &body).await;
        assert_eq!((res.0, res.2), (status, None), "{}", res.1);
        assert_eq!(w.call("GET", &case_path, &alice).await.1, before);
    }
    let link_path = format!("{case_path}/links");
    let linked = w
        .call_json(
            "POST",
            &link_path,
            &alice,
            &json!({"entityType": "record", "entityId": record_id, "role": "evidence"}),
        )
        .await;
    assert_eq!((linked.0, linked.2), (StatusCode::OK, None), "{}", linked.1);
    assert_eq!(
        w.call("GET", &case_path, &alice).await.1["links"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        w.call("GET", &record_path, &alice).await.1["cases"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        w.call("GET", &case_path, &bob).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        w.call_json("PATCH", &case_path, &bob, &json!({"title": "Stolen"}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let done = w
        .call_json("PATCH", &case_path, &alice, &json!({"status": "done"}))
        .await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    assert!(done.1["closedAt"].is_string());
    let archived = w
        .call_json("PATCH", &case_path, &alice, &json!({"status": "archived"}))
        .await;
    assert_eq!(archived.1["closedAt"], done.1["closedAt"]);
    let open = w
        .call_json("PATCH", &case_path, &alice, &json!({"status": "open"}))
        .await;
    assert!(open.1["closedAt"].is_null());
    // Many contact links resolve in one query, in link order; a live link out
    // of reach stays hidden, a dangling one is pruned.
    let case_id = case_path.rsplit('/').next().unwrap();
    w.exec(&format!(
        "INSERT INTO contacts (id, user_id, name) VALUES
           ('c0c0c0c0-0000-4000-8000-000000000001', '{BOB}', 'bob-only');
         INSERT INTO contacts (user_id, name)
           SELECT '{ALICE}', 'c' || lpad(i::text, 2, '0') FROM generate_series(0, 59) i;
         INSERT INTO case_links (case_id, entity_type, entity_id, created_at)
           SELECT '{case_id}', 'contact', id, now() + (substr(name, 2)::int + 1) * interval '1 second'
           FROM contacts WHERE user_id = '{ALICE}';
         INSERT INTO case_links (case_id, entity_type, entity_id, created_at) VALUES
           ('{case_id}', 'contact', 'c0c0c0c0-0000-4000-8000-000000000001', now() + interval '1 hour'),
           ('{case_id}', 'contact', 'deadbeef-0000-4000-8000-000000000000', now() + interval '2 hours');
         CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
         SELECT pg_stat_statements_reset();"
    ))
    .await;
    let res = w.call("GET", &case_path, &alice).await;
    assert_eq!((res.0, res.2), (StatusCode::OK, None), "{}", res.1);
    let labels: Vec<&str> = res.1["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["label"].as_str().unwrap())
        .collect();
    let expected: Vec<String> = std::iter::once("ACME".to_owned())
        .chain((0..60).map(|i| format!("c{i:02}")))
        .collect();
    assert_eq!(labels, expected);
    assert_eq!(
        w.scalar(
            "SELECT sum(calls)::text FROM pg_stat_statements
             WHERE query LIKE '%FROM contacts c WHERE c.id%'"
        )
        .await
        .as_deref(),
        Some("1"),
        "contact links must resolve in one query"
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM case_links WHERE entity_type = 'contact'")
            .await
            .as_deref(),
        Some("61")
    );
    // Benchmark real authenticated reads; no machine-dependent latency threshold.
    let began = Instant::now();
    for _ in 0..20 {
        let res = w.call("GET", &case_path, &alice).await;
        assert_eq!((res.0, res.2), (StatusCode::OK, None), "{}", res.1);
        assert_eq!(res.1["links"].as_array().unwrap().len(), 61);
    }
    eprintln!(
        "remaining case detail benchmark: 20 reads of 61 links in {:?}",
        began.elapsed()
    );
    w.exec("DELETE FROM case_links WHERE entity_type = 'contact'; DELETE FROM contacts")
        .await;
    assert_eq!(
        w.call("DELETE", &record_path, &alice).await.0,
        StatusCode::OK
    );
    assert_eq!(
        w.call("GET", &case_path, &alice).await.1["links"],
        json!([])
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM case_links")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(w.call("DELETE", &type_path, &alice).await.0, StatusCode::OK);
    assert_eq!(w.call("DELETE", &case_path, &alice).await.0, StatusCode::OK);
    pool.close().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Cap, rejected update, and tenant separation share one isolated DB.
async fn remaining_context_hooks_cap_atomicity_and_builtin_isolation() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[("MODULES_ENABLED", "recall")]);
    seed(&w).await;
    w.session("hooks-alice", ALICE, 3_600_000, 0).await;
    w.session("hooks-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer hooks-alice")];
    let bob = [("authorization", "Bearer hooks-bob")];
    let list = w.call("GET", "/api/context-hooks", &alice).await;
    assert_eq!((list.0, list.2), (StatusCode::OK, None), "{}", list.1);
    assert_eq!(list.1["hooks"].as_array().unwrap().len(), 2);
    let mut first = String::new();
    for n in 0..20 {
        let made = w
            .call_json(
                "POST",
                "/api/context-hooks",
                &alice,
                &json!({"name": format!("Hook {n}"), "kind": "notes_index"}),
            )
            .await;
        assert_eq!((made.0, made.2), (StatusCode::CREATED, None), "{}", made.1);
        if n == 0 {
            first = made.1["id"].as_str().unwrap().to_owned();
        }
    }
    let overflow = w
        .call_json(
            "POST",
            "/api/context-hooks",
            &alice,
            &json!({"name": "Overflow", "kind": "notes_index"}),
        )
        .await;
    assert_eq!(overflow.0, StatusCode::CONFLICT, "{}", overflow.1);
    let before = w.call("GET", "/api/context-hooks", &alice).await.1;
    let path = format!("/api/context-hooks/{first}");
    for (headers, body, status) in [
        (
            &alice,
            json!({"name": "Changed", "events": ["unknown"]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            &alice,
            json!({"name": "Changed", "config": {"limit": -1}}),
            StatusCode::BAD_REQUEST,
        ),
        (&bob, json!({"name": "Stolen"}), StatusCode::NOT_FOUND),
    ] {
        let res = w.call_json("PATCH", &path, headers, &body).await;
        assert_eq!((res.0, res.2), (status, None), "{}", res.1);
        assert_eq!(w.call("GET", "/api/context-hooks", &alice).await.1, before);
    }
    assert_eq!(w.call("DELETE", &path, &bob).await.0, StatusCode::NOT_FOUND);
    let builtin = "/api/context-hooks/builtin:notes-index";
    let changed = w
        .call_json("PATCH", builtin, &alice, &json!({"enabled": false}))
        .await;
    assert_eq!(changed.0, StatusCode::OK, "{}", changed.1);
    assert_eq!(changed.1["enabled"], false);
    let other = w.call("GET", "/api/context-hooks", &bob).await.1;
    assert_eq!(other["hooks"].as_array().unwrap().len(), 2);
    assert!(
        other["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["enabled"] == true)
    );
    assert_eq!(w.call("DELETE", &path, &alice).await.0, StatusCode::OK);
    let replacement = w
        .call_json(
            "POST",
            "/api/context-hooks",
            &alice,
            &json!({"name": "Replacement", "kind": "notes_index"}),
        )
        .await;
    assert_eq!(replacement.0, StatusCode::CREATED, "{}", replacement.1);
    assert_eq!(
        w.call("GET", "/api/context-hooks", &alice).await.1["hooks"]
            .as_array()
            .unwrap()
            .len(),
        22
    );
    pool.close().await;
}

#[tokio::test]
async fn remaining_graph_exact_cap_ghosts_cycles_and_tenant_boundary() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    w.session("graph-cap", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer graph-cap")];
    let root = "70707070-7070-4070-8070-707070707070";
    // Exactly 200 distinct neighbours; duplicate paths, cycles, ghosts and
    // foreign-user edges must not consume the traversal allowance.
    w.exec(&format!(
        "INSERT INTO knowledge_links (user_id, from_type, from_id, to_type, to_id, to_ref, link_type, origin)
         SELECT '{ALICE}', 'tag', '{root}', 'tag', md5('qa-neighbour-' || n)::uuid,
                'target-' || n, 'references', 'user' FROM generate_series(1, 200) n;
         INSERT INTO knowledge_links (user_id, from_type, from_id, to_type, to_id, to_ref, link_type, origin)
         VALUES ('{ALICE}', 'tag', '{root}', NULL, NULL, 'ghost', 'references', 'user'),
                ('{ALICE}', 'tag', '{root}', 'tag', '{root}', 'self', 'references', 'user'),
                ('{BOB}', 'tag', '{root}', 'tag', '{BOB}', 'foreign', 'references', 'user');
         INSERT INTO knowledge_links (user_id, from_type, from_id, to_type, to_id, to_ref, link_type, origin)
         SELECT '{ALICE}', 'tag', to_id, 'tag', '{root}', 'back', 'references', 'user'
         FROM knowledge_links WHERE user_id = '{ALICE}' AND to_ref = 'target-1';"
    )).await;
    let path = format!("/api/graph/canvas?entryType=tag&entryId={root}&hops=5");
    let began = Instant::now();
    let res = w.call("GET", &path, &alice).await;
    assert_eq!((res.0, res.2), (StatusCode::OK, None), "{}", res.1);
    assert_eq!(res.1["nodes"].as_array().unwrap().len(), 201);
    assert_eq!(res.1["edges"].as_array().unwrap().len(), 200);
    assert_eq!(res.1["nodes"][0]["color"], "5");
    assert!(
        res.1["edges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e.get("label").is_none())
    );
    eprintln!(
        "remaining graph benchmark: 200 neighbours in {:?}",
        began.elapsed()
    );
    w.exec(&format!(
        "INSERT INTO knowledge_links (user_id, from_type, from_id, to_type, to_id, to_ref, link_type, origin)
         VALUES ('{ALICE}', 'tag', '{root}', 'tag', '{ADMIN}', 'overflow', 'references', 'user');"
    )).await;
    let res = w.call("GET", &path, &alice).await;
    assert_eq!(
        (res.0, res.2),
        (StatusCode::INTERNAL_SERVER_ERROR, None),
        "{}",
        res.1
    );
    // Internal diagnostics stay in server logs, not the public response.
    assert_eq!(res.1, json!({"error": "Internal server error"}));
    let res = w
        .call("GET", "/api/graph/canvas?entryType=tag", &alice)
        .await;
    assert_eq!(res.0, StatusCode::UNPROCESSABLE_ENTITY);
    pool.close().await;
}

#[tokio::test]
async fn remaining_evaluations_owner_admin_and_limit_boundaries() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    for (token, user) in [
        ("eval-alice", ALICE),
        ("eval-bob", BOB),
        ("eval-admin", ADMIN),
    ] {
        w.session(token, user, 3_600_000, 0).await;
    }
    let alice = [("authorization", "Bearer eval-alice")];
    let bob = [("authorization", "Bearer eval-bob")];
    let admin = [("authorization", "Bearer eval-admin")];
    let id = "71717171-7171-4171-8171-717171717171";
    w.exec(&format!(
        "INSERT INTO conformance_runs (id, user_id, models, results, summary)
         VALUES ('{id}', '{ALICE}', '[]', '[]', '{{}}');
         INSERT INTO eval_runs (id, user_id, name, model, dataset_name, evaluators, results, summary)
         VALUES ('{id}', '{ALICE}', 'QA run', 'fake-provider', 'generalQA', '[]', '[]', '{{}}');"
    )).await;
    for kind in ["conformance", "eval"] {
        let list = format!("/api/evaluations/{kind}/runs");
        let detail = format!("{list}/{id}");
        for (headers, status) in [
            (&alice, StatusCode::OK),
            (&bob, StatusCode::FORBIDDEN),
            (&admin, StatusCode::OK),
        ] {
            let res = w.call("GET", &detail, headers).await;
            assert_eq!((res.0, res.2), (status, None), "{}", res.1);
            if status == StatusCode::OK {
                assert_eq!(res.1["id"], id);
            }
        }
        assert_eq!(
            w.call("GET", &detail, &[]).await.0,
            StatusCode::UNAUTHORIZED
        );
        let own = w.call("GET", &format!("{list}?limit=1"), &alice).await;
        assert_eq!(own.1["runs"].as_array().unwrap().len(), 1);
        for headers in [&bob, &admin] {
            assert_eq!(w.call("GET", &list, headers).await.1["runs"], json!([]));
        }
        let empty = w.call("GET", &format!("{list}?limit=0"), &alice).await;
        assert_eq!((empty.0, empty.2), (StatusCode::OK, None), "{}", empty.1);
        assert_eq!(empty.1["runs"], json!([]));
        // Node: `parseInt` gives -1/NaN, which Drizzle drops (no LIMIT);
        // a repeated key keeps the last value (`Object.fromEntries`).
        for suffix in ["?limit=-1", "?limit=1&limit=2", "?limit=x"] {
            let res = w.call("GET", &format!("{list}{suffix}"), &alice).await;
            assert_eq!((res.0, res.2), (StatusCode::OK, None), "{suffix}");
            assert_eq!(res.1["runs"][0]["id"], id, "{suffix}");
        }
    }
    for (method, path, status, body) in [
        (
            "GET",
            "/api/evaluations/status",
            StatusCode::OK,
            json!({"running": false, "job": null}),
        ),
        (
            "POST",
            "/api/evaluations/eval/run",
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "Invalid request data"}),
        ),
        (
            "POST",
            "/api/evaluations/conformance/run",
            StatusCode::BAD_REQUEST,
            json!({"error": "No enabled models found to test"}),
        ),
    ] {
        let res = w.call_json(method, path, &alice, &json!({})).await;
        assert_eq!((res.0, res.2, res.1), (status, None, body), "{path}");
    }
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM eval_runs")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM conformance_runs")
            .await
            .as_deref(),
        Some("1")
    );
    pool.close().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one isolated database and workspace, full HTTP pipeline
async fn filesystem_execute_native_errors_and_proxy_boundaries() {
    let (_pg, pool) = start().await;
    let root = tempfile::tempdir().unwrap();
    let w = World::new(
        pool.clone(),
        &[("WORKSPACE_PATH", root.path().to_str().unwrap())],
    );
    seed(&w).await;
    w.session("executor-alice", ALICE, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer executor-alice")];
    let path = "/api/tools/filesystem/tools/write_file/execute";
    let args = json!({"args": {"path": "qa.txt", "content": "original"}});
    let (status, _, kind) = w.call_json("POST", path, &[], &args).await;
    assert_eq!((status, kind), (StatusCode::UNAUTHORIZED, None));
    let (status, body, kind) = w.call_json("POST", path, &auth, &args).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    let file = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files/qa.txt"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
    for invalid in [
        json!({"args": []}),
        json!({"args": null}),
        json!({"args": "text"}),
    ] {
        let (status, _, kind) = w.call_json("POST", path, &auth, &invalid).await;
        assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
    }
    let (status, body, kind) = w
        .call_json("POST", path, &auth, &json!({"args": {"path": "qa.txt"}}))
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert!(
        body["result"]["error"]
            .as_str()
            .unwrap()
            .contains("content")
    );
    let (status, body, kind) = w
        .call_json(
            "POST",
            "/api/tools/filesystem/tools/delete_file/execute",
            &auth,
            &json!({"args": {"path": "qa.txt"}}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::CONFLICT, None));
    assert_eq!(body["code"], "approval_required");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM tool_actions")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM audit_log WHERE action = 'permission_granted'")
            .await
            .as_deref(),
        Some("1")
    );
    // A dead upstream makes any fallback observable: every one is native.
    let unauthenticated = (
        StatusCode::UNAUTHORIZED,
        json!({"error": "Authentication required"}),
    );
    for (route, headers, answer) in [
        (
            path,
            vec![("idempotency-key", "qa-replay")],
            unauthenticated.clone(),
        ),
        (
            path,
            vec![("x-idempotency-key", "qa-replay")],
            unauthenticated.clone(),
        ),
        (
            "/api/tools/filesystem/tools/%77rite_file/execute",
            vec![],
            (
                StatusCode::BAD_REQUEST,
                json!({"error": "Bad request path", "code": "non_canonical_path"}),
            ),
        ),
        (
            "/api/tools/git/tools/status/execute",
            vec![],
            unauthenticated,
        ),
    ] {
        let (status, body, kind) = w.call_json("POST", route, &headers, &args).await;
        assert_eq!((status, body, kind), (answer.0, answer.1, None), "{route}");
    }
    let (status, body, kind, _) = w.call("POST", path, &auth).await;
    assert_eq!(
        (status, body, kind),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "Invalid request data"}),
            None
        )
    );
    w.exec("INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', '[{}]', 'json', 'security')").await;
    let other = World::new(pool, &[("WORKSPACE_PATH", root.path().to_str().unwrap())]);
    // Product gap: Rust refuses (503) where Node runs the tool.
    let (_, _, kind) = other.call_json("POST", path, &auth, &args).await;
    assert_ne!(kind, Some(RouteKind::Proxied));
    assert_eq!(std::fs::read_to_string(file).unwrap(), "original");
}

/// The lifted guards must be observable without a live Node peer: valid
/// settings stay native, while malformed active policies still delegate.
#[tokio::test]
async fn shell_route_policy_and_kubeconfig_guard_boundaries() {
    let (_pg, pool) = start().await;
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().to_str().unwrap();
    let setup = World::new(pool.clone(), &[("WORKSPACE_PATH", ws)]);
    seed(&setup).await;
    setup.session("shell-guard", ALICE, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer shell-guard")];
    let path = "/api/tools/shell/tools/which/execute";
    let args = json!({"args": {"name": "sh"}});
    // A foreign user's approved entry must neither delegate nor require
    // opening their file for this read-only lookup.
    let kubeconfigs = json!([{
        "userId": ADMIN, "path": "/test-only/foreign/config",
        "resolvedPath": "/test-only/foreign/config", "context": "dev"
    }]);
    setup
        .set_setting(
            "security.cliKubeconfigs",
            &kubeconfigs.to_string(),
            "json",
            kubeconfigs.clone(),
        )
        .await;
    let began = Instant::now();
    for (policy, proxied) in [
        (json!({"default": "allow", "rules": []}), false),
        (
            json!({"default": "allow", "rules": [{"action": "deny", "host": "unused.invalid"}]}),
            false,
        ),
        (json!({"requireEnforcement": true}), false),
        (json!({"default": "deny", "rules": "invalid"}), true),
        (json!({"requireEnforcement": true, "rules": [null]}), true),
        (json!({"default": "allow", "rules": []}), false),
    ] {
        setup
            .set_setting(
                "security.egressPolicy",
                &policy.to_string(),
                "json",
                policy.clone(),
            )
            .await;
        // Fresh settings service avoids notification timing in the assertion.
        let w = World::new(pool.clone(), &[("WORKSPACE_PATH", ws)]);
        let (status, body, kind) = w.call_json("POST", path, &auth, &args).await;
        if proxied {
            // Product gap: Rust refuses (503) a malformed active policy where
            // Node runs `which`, and even a filesystem not-found that Node
            // answers 200 before any policy; only no hand-over is pinned.
            assert_ne!(kind, Some(RouteKind::Proxied), "{policy}: {status} {body}");
            let (_, _, kind) = w
                .call_json(
                    "POST",
                    "/api/tools/filesystem/tools/not_a_tool/execute",
                    &auth,
                    &json!({}),
                )
                .await;
            assert_ne!(kind, Some(RouteKind::Proxied));
        } else {
            assert_eq!((status, kind), (StatusCode::OK, None), "{policy}: {body}");
            assert!(body.get("result").is_some(), "{body}");
        }
    }
    eprintln!(
        "six shell route policy boundary checks: {:?}",
        began.elapsed()
    );
    pool.close().await;
}

/// Node's `tool:before`/`tool:after` extension hooks may deny or redact a
/// call; an install that may hold one is refused natively, never handed over.
#[tokio::test]
async fn filesystem_execute_goes_to_node_when_extension_hooks_may_run() {
    let (_pg, pool) = start().await;
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().to_str().unwrap();
    let w = World::new(pool.clone(), &[("WORKSPACE_PATH", ws)]);
    seed(&w).await;
    w.session("executor-alice", ALICE, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer executor-alice")];
    let path = "/api/tools/filesystem/tools/write_file/execute";
    let args = json!({"args": {"path": "hooks.txt", "content": "x"}});
    let trusted = World::new(
        pool.clone(),
        &[
            ("WORKSPACE_PATH", ws),
            ("OCTIPUS_TRUSTED_EXTENSIONS", " /ext/a "),
        ],
    );
    // Product gap: Rust refuses (503) where Node runs the hooks and the tool.
    let (_, _, kind) = trusted.call_json("POST", path, &auth, &args).await;
    assert_ne!(kind, Some(RouteKind::Proxied), "trusted extension");
    // A disabled one, or another runtime, runs no hook in the server.
    w.exec("INSERT INTO plugin_packages (name, version, manifest, enabled) VALUES ('off', '1', '{\"runtime\": \"in-process\"}', false), ('pkg', '1', '{\"runtime\": \"package\"}', true)").await;
    let (status, body, kind) = w.call_json("POST", path, &auth, &args).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    w.exec("INSERT INTO plugin_packages (name, version, manifest, enabled) VALUES ('hook', '1', '{\"runtime\": \"in-process\"}', true)").await;
    let (_, _, kind) = w.call_json("POST", path, &auth, &args).await;
    assert_ne!(kind, Some(RouteKind::Proxied), "in-process plugin");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // isolated database, ordered read-only assertions
async fn knowledge_read_isolation_audit_and_boundaries() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("kb-alice", ALICE, 3_600_000, 0).await;
    w.session("kb-admin", ADMIN, 3_600_000, 0).await;
    w.session("kb-guest", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer kb-alice")];
    let admin = [("authorization", "Bearer kb-admin")];
    w.exec(&format!(
        r#"INSERT INTO embeddings (source_id, content, model, embedding, purpose, content_sha256, embedding_version,
                                 user_id, workspace_id, metadata, created_at)
         SELECT v.source, v.source, 'qa', '[1,0,0]', 'document', md5(v.source), 'qa-v1',
                v.owner::uuid, v.ws::uuid, v.meta::jsonb, '2026-01-01'::timestamptz + v.ord * interval '1 second'
         FROM (VALUES
           ('own', '{ALICE}', NULL, 'null', 1),
           ('default', '{ALICE}', '{WS_A}', '{{}}', 2),
           ('side', '{ALICE}', '{WS_A2}', '{{}}', 3),
           ('space', '{ALICE}', '{SPACE}', '{{}}', 4),
           ('other', '{BOB}', NULL, '{{}}', 5),
           ('install', NULL, NULL, '{{}}', 6),
           ('docs', NULL, NULL, '{{"source":"octipus-docs"}}', 7)
         ) v(source, owner, ws, meta, ord);
         INSERT INTO cleanup_audit_log (user_id, triggered_by, created_at) VALUES
           ('{ALICE}', 'alice', '2026-01-01'), ('{BOB}', 'bob', '2026-01-02'),
           (NULL, 'install', '2026-01-03');"#
    )).await;
    let snapshot = w
        .scalar("SELECT json_agg(e ORDER BY source_id)::text FROM embeddings e")
        .await;
    w.exec(&format!(
        "INSERT INTO workspace_members (workspace_id, user_id, role, scope)
         VALUES ('{SPACE}', '{BOB}', 'guest', '{{\"folders\":[\"public\"],\"rooms\":[]}}')"
    ))
    .await;
    let shared = [alice[0], ("x-octipus-workspace", SPACE)];
    let guest = [
        ("authorization", "Bearer kb-guest"),
        ("x-octipus-workspace", SPACE),
    ];
    for (headers, wanted) in [(shared, vec!["docs", "space"]), (guest, vec!["docs"])] {
        let (status, body, kind, _) = w.call("GET", "/api/knowledge", &headers).await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
        let entries = body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["sourceId"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(entries, wanted);
    }
    let (status, body, kind, _) = w.call("GET", "/api/knowledge", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(body["total"], 3);
    assert_eq!(
        body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["sourceId"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["docs", "default", "own"]
    );
    assert_eq!(body["entries"][2]["metadata"], json!({}));
    let own = body["entries"][2]["id"].as_str().unwrap();
    let (status, entry, _, _) = w
        .call("GET", &format!("/api/knowledge/{own}"), &alice)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(entry["content"], "own");
    assert_eq!(entry["similarity"], 1);
    assert_eq!(entry["metadata"], json!({}));
    let side_headers = [
        ("authorization", "Bearer kb-alice"),
        ("x-octipus-workspace", WS_A2),
    ];
    let (status, side, _, _) = w.call("GET", "/api/knowledge", &side_headers).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        side["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["sourceId"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["docs", "side", "own"]
    );
    for source in ["side", "space", "other", "install"] {
        let id = w
            .scalar(&format!(
                "SELECT id::text FROM embeddings WHERE source_id = '{source}'"
            ))
            .await
            .unwrap();
        let (status, body, _, _) = w.call("GET", &format!("/api/knowledge/{id}"), &alice).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{source}");
        assert_eq!(body, json!({"error":"Knowledge entry not found"}));
    }
    for (query, total, len) in [
        ("limit=0", 3, 0),
        ("limit=1&offset=1", 3, 1),
        ("offset=999999999999999", 3, 0),
        ("limit=999999999999999", 3, 3),
        ("purpose=missing", 0, 0),
        ("limit=&offset=", 3, 3),
    ] {
        let (status, body, _, _) = w
            .call("GET", &format!("/api/knowledge?{query}"), &alice)
            .await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(body["total"], total);
        assert_eq!(body["entries"].as_array().unwrap().len(), len);
    }
    let (status, body, _, _) = w
        .call("GET", "/api/knowledge/cleanup-history", &alice)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["history"].as_array().unwrap().len(), 1);
    assert_eq!(body["history"][0]["triggeredBy"], "alice");
    for path in [
        "/api/knowledge?scope=install",
        "/api/knowledge/cleanup-history?scope=install",
    ] {
        let (status, body, _, _) = w.call("GET", path, &alice).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, json!({"error":"Install scope requires an admin"}));
    }
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM audit_log WHERE action = 'knowledge_install_access'")
            .await
            .as_deref(),
        Some("0")
    );
    for (path, op) in [
        (
            "/api/knowledge?scope=install&purpose=document".to_owned(),
            "list",
        ),
        (format!("/api/knowledge/{own}?scope=install"), "read"),
        (
            "/api/knowledge/cleanup-history?scope=install".to_owned(),
            "cleanup-history",
        ),
    ] {
        let (status, _, kind, _) = w.call("GET", &path, &admin).await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        let audit: Value = serde_json::from_str(&w.scalar(&format!("SELECT json_build_object('user', user_id, 'resource', resource_id, 'details', details)::text FROM audit_log WHERE action = 'knowledge_install_access' AND details->>'op' = '{op}'")).await.unwrap()).unwrap();
        assert_eq!(audit["user"], ADMIN);
        assert_eq!(audit["details"]["op"], op);
        if op == "read" {
            assert_eq!(audit["resource"], own);
        }
        if op == "list" {
            assert_eq!(audit["details"]["purpose"], "document");
        }
    }
    // Stats with an embedding model bound: native, scoped like the list,
    // archived-note rows counted (Node's getStats has no archive filter).
    w.exec("INSERT INTO model_config (name, provider, model_id, topic_roles) VALUES ('kb-embed', 'openai', 'qa', '{\"embedding\":\"primary\"}')").await;
    let (status, kb_stats, kind, _) = w.call("GET", "/api/knowledge/stats", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(
        kb_stats,
        json!({
            "total": 3, "byPurpose": {"document": 3}, "models": ["qa"], "avgContentLength": 5,
            "oldestEntry": "2026-01-01 00:00:01+00", "newestEntry": "2026-01-01 00:00:07+00",
            "ageDistribution": {"last24h": 0, "last7d": 0, "last30d": 0, "older": 3},
            "abstractCoverage": {"withAbstract": 0, "withoutAbstract": 3},
        })
    );
    let (status, kb_stats, _, _) = w
        .call("GET", "/api/knowledge/stats?scope=install", &admin)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kb_stats["total"], 7);
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM audit_log WHERE details->>'op' = 'stats'")
            .await
            .as_deref(),
        Some("1")
    );
    let (status, body, _, _) = w
        .call("GET", "/api/knowledge/stats?scope=install", &alice)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, json!({"error":"Install scope requires an admin"}));
    // Schema validation still precedes capability/scope checks with a model bound.
    for headers in [&alice[..], &admin[..]] {
        let (status, body, kind, _) = w
            .call("GET", "/api/knowledge/stats?scope=Install", headers)
            .await;
        assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
        assert!(body.get("total").is_none());
    }
    let side_stats = w.call("GET", "/api/knowledge/stats", &side_headers).await;
    assert_eq!((side_stats.0, side_stats.2), (StatusCode::OK, None));
    assert_eq!(side_stats.1["total"], 3);
    assert_eq!(side_stats.1["avgContentLength"], 4);
    let begin_stats = Instant::now();
    for _ in 0..50 {
        let (status, body, kind, _) = w.call("GET", "/api/knowledge/stats", &alice).await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(body["total"], 3);
    }
    eprintln!(
        "knowledge native stats: 50 requests in {:?} (observational)",
        begin_stats.elapsed()
    );
    let begin = Instant::now();
    for _ in 0..50 {
        assert_eq!(
            w.call("GET", "/api/knowledge?limit=1", &alice).await.0,
            StatusCode::OK
        );
    }
    eprintln!(
        "knowledge native list: 50 requests in {:?} (observational)",
        begin.elapsed()
    );
    assert_eq!(
        w.scalar("SELECT json_agg(e ORDER BY source_id)::text FROM embeddings e")
            .await,
        snapshot
    );
    // Install reads must fail closed when their mandatory audit cannot persist.
    w.exec("ALTER TABLE audit_log RENAME TO qa_unavailable_audit_log")
        .await;
    let (status, body, _, _) = w.call("GET", "/api/knowledge?scope=install", &admin).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.get("entries").is_none());
    assert_eq!(
        w.call("GET", "/api/knowledge", &alice).await.0,
        StatusCode::OK
    );
    let (status, body, kind, _) = w
        .call("GET", "/api/knowledge/stats?scope=install", &admin)
        .await;
    assert_eq!((status, kind), (StatusCode::INTERNAL_SERVER_ERROR, None));
    assert!(body.get("total").is_none());
    assert_eq!(
        w.call("GET", "/api/knowledge/stats", &alice).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn knowledge_stats_empty_unicode_and_abstract_boundaries() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("kb-stats", ALICE, 3_600_000, 0).await;
    let headers = [("authorization", "Bearer kb-stats")];
    w.exec("INSERT INTO model_config (name, provider, model_id, topic_roles) VALUES ('kb-embed', 'openai', 'qa', '{\"embedding\":\"primary\"}')").await;
    let empty = json!({
        "total": 0, "byPurpose": {}, "models": [], "avgContentLength": 0,
        "oldestEntry": null, "newestEntry": null,
        "ageDistribution": {"last24h": 0, "last7d": 0, "last30d": 0, "older": 0},
        "abstractCoverage": {"withAbstract": 0, "withoutAbstract": 0},
    });
    let (status, body, kind, _) = w.call("GET", "/api/knowledge/stats", &headers).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(body, empty);
    // Future/old timestamps avoid wall-clock boundary flakes. Empty abstract is
    // present; Unicode length counts characters, not UTF-8 bytes.
    w.exec(&format!(
        "INSERT INTO embeddings (source_id, content, model, purpose, abstract, user_id, created_at, embedding, content_sha256, embedding_version)
         VALUES ('unicode', 'é🦀', 'qa', 'document', '', '{ALICE}', '2999-01-01', '[1,0,0]', md5('é🦀'), 'qa-v1'),
                ('empty', '', 'other-model', 'memory', NULL, '{ALICE}', '2000-01-01', '[1,0,0]', md5(''), 'qa-v1')"
    ))
    .await;
    let before = w
        .scalar("SELECT json_agg(e ORDER BY source_id)::text FROM embeddings e")
        .await;
    let (status, body, kind, _) = w.call("GET", "/api/knowledge/stats", &headers).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(body["total"], 2);
    assert_eq!(body["byPurpose"], json!({"document": 1, "memory": 1}));
    assert_eq!(body["avgContentLength"], 1);
    assert_eq!(body["oldestEntry"], "2000-01-01 00:00:00+00");
    assert_eq!(body["newestEntry"], "2999-01-01 00:00:00+00");
    assert_eq!(
        body["ageDistribution"],
        json!({"last24h": 1, "last7d": 0, "last30d": 0, "older": 1})
    );
    assert_eq!(
        body["abstractCoverage"],
        json!({"withAbstract": 1, "withoutAbstract": 1})
    );
    let mut models: Vec<_> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    models.sort_unstable();
    assert_eq!(models, ["other-model", "qa"]);
    assert_eq!(
        w.scalar("SELECT json_agg(e ORDER BY source_id)::text FROM embeddings e")
            .await,
        before
    );
    // Binding removal takes effect immediately, even with embeddings in DB.
    w.exec("DELETE FROM model_config WHERE name = 'kb-embed'")
        .await;
    let (status, body, kind, _) = w.call("GET", "/api/knowledge/stats", &headers).await;
    assert_eq!((status, kind), (StatusCode::CONFLICT, None));
    assert!(body.get("total").is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // capability transitions share one private database
async fn knowledge_capability_validation_and_native_errors() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("kb-alice", ALICE, 3_600_000, 0).await;
    w.session("kb-cap-admin", ADMIN, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer kb-alice")];
    let admin = [("authorization", "Bearer kb-cap-admin")];
    for path in [
        "/api/knowledge",
        "/api/knowledge/readiness",
        "/api/knowledge/stats",
        "/api/knowledge/cleanup-history",
    ] {
        assert_eq!(w.call("GET", path, &[]).await.0, StatusCode::UNAUTHORIZED);
    }
    for query in ["scope=", "scope=Install", "scope=all"] {
        assert_eq!(
            w.call("GET", &format!("/api/knowledge?{query}"), &alice)
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    for (query, expected) in [
        ("limit=1000000000000000", StatusCode::OK),
        ("offset=-1", StatusCode::INTERNAL_SERVER_ERROR),
        ("limit=1.5", StatusCode::OK),
        ("offset=%201", StatusCode::OK),
        ("limit=1&limit=2", StatusCode::OK),
        ("scope=personal&%73cope=install", StatusCode::FORBIDDEN),
        ("purpose=%3", StatusCode::OK),
        ("offset=%EF%BC%91", StatusCode::OK),
    ] {
        let (status, _, kind, _) = w
            .call("GET", &format!("/api/knowledge?{query}"), &alice)
            .await;
        assert_eq!((status, kind), (expected, None), "{query}");
    }
    for body in [
        json!({}),
        json!([]),
        Value::Null,
        json!({"query":null}),
        json!({"query":"x","mode":"fuzzy"}),
        json!({"query":"x","limit":"1"}),
        json!({"query":"x","repoIds":[1]}),
        json!({"query":"x","minSimilarity":null}),
    ] {
        let (status, _, _) = w
            .call_json("POST", "/api/knowledge/search", &alice, &body)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    for body in [
        json!({"query":""}),
        json!({"query":"x","limit":-1,"minSimilarity":2,"repoIds":[],"extra":true}),
    ] {
        let (status, body, _) = w
            .call_json("POST", "/api/knowledge/search?scope=install", &alice, &body)
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "capability_not_configured");
    }
    for path in ["/api/knowledge/index", "/api/knowledge/cleanup"] {
        let (status, _, kind, _) = w.call("POST", path, &alice).await;
        assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
    }
    let (status, _, kind, _) = w
        .call("DELETE", &format!("/api/knowledge/{ALICE}"), &[])
        .await;
    assert_eq!((status, kind), (StatusCode::UNAUTHORIZED, None));
    w.node_write("HEAD", "/api/knowledge").await;
    let shared = [
        ("authorization", "Bearer kb-alice"),
        ("x-octipus-workspace", SPACE),
    ];
    let (status, _, kind, _) = w.call("GET", "/api/knowledge", &shared).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    w.exec(
        "INSERT INTO model_config (name, provider, model_id) VALUES ('kb-model', 'openai', 'qa')",
    )
    .await;
    for (change, enabled) in [
        (
            "UPDATE model_config SET topics = ARRAY['embedding'], is_enabled = false",
            false,
        ),
        (
            "UPDATE model_config SET is_enabled = true, owner_user_id = '11111111-1111-4111-8111-111111111111'",
            false,
        ),
        (
            "UPDATE model_config SET owner_user_id = NULL, topics = '{}', topic_roles = '{\"embedding\":\"fallback\"}'",
            false,
        ),
        (
            "UPDATE model_config SET topic_roles = '{\"embedding\":\"primary\"}'",
            true,
        ),
        (
            "UPDATE model_config SET topic_roles = '{}', topics = ARRAY['embedding']",
            true,
        ),
        ("UPDATE model_config SET topics = '{}'", false),
    ] {
        w.exec(change).await;
        for path in ["/api/knowledge/readiness", "/api/knowledge/stats"] {
            let (status, body, kind, _) = w.call("GET", path, &alice).await;
            if enabled && path.ends_with("stats") {
                // DB only: native whatever the self-check would say.
                assert_eq!((status, kind), (StatusCode::OK, None), "{change}");
                assert_eq!(body["total"], 0);
                assert_eq!(body["byPurpose"], json!({}));
                assert_eq!(body["oldestEntry"], Value::Null);
            } else if enabled {
                // Native self-check: the bound openai row has no key here; a
                // non-admin learns only the verdict.
                assert_eq!(
                    (status, kind),
                    (StatusCode::SERVICE_UNAVAILABLE, None),
                    "{change}"
                );
                assert_eq!(body["ready"], false);
                assert_eq!(
                    body["reason"],
                    "Knowledge base is not ready. Ask an administrator to check it."
                );
                assert!(body.get("checks").is_none() && body["lastCheckedAt"].is_string());
                // The admin gets the report (`KBReadiness`).
                let (status, full, _, _) = w.call("GET", path, &admin).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(full["checks"]["db"], json!({ "ok": true }));
                assert_eq!(full["checks"]["embeddingModel"]["ok"], false);
                assert!(full["checks"]["embeddingModel"].get("modelId").is_none());
                assert_eq!(
                    full["checks"]["vectorWrite"],
                    json!({ "ok": false, "detail": "skipped: embedding provider not ready" })
                );
                assert!(
                    full["reason"]
                        .as_str()
                        .is_some_and(|r| r.starts_with("embedding(") && r.contains("vectorWrite(")),
                    "{full}"
                );
            } else if path.ends_with("readiness") {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body["configured"], false);
            } else {
                assert_eq!(status, StatusCode::CONFLICT);
            }
        }
        let (status, _, kind) = w
            .call_json(
                "POST",
                "/api/knowledge/search",
                &alice,
                &json!({"query":"x"}),
            )
            .await;
        if enabled {
            // Readiness takes precedence over execution failures.
            for odd in [
                json!({"query":"x","limit":-1}),
                json!({"query":"x","limit":1.5}),
                json!({"query":"a\u{0}b"}),
                json!({"query":"x","purpose":"\u{0}"}),
            ] {
                let (status, _, kind) = w
                    .call_json("POST", "/api/knowledge/search", &alice, &odd)
                    .await;
                assert_eq!(
                    (status, kind),
                    (StatusCode::SERVICE_UNAVAILABLE, None),
                    "{odd}"
                );
            }
        }
        // The cached failing verdict answers natively (`kbNotReadyResponse`).
        assert_eq!(
            (status, kind),
            if enabled {
                (StatusCode::SERVICE_UNAVAILABLE, None)
            } else {
                (StatusCode::CONFLICT, None)
            }
        );
        assert_eq!(
            w.call("GET", "/api/knowledge", &alice).await.0,
            StatusCode::OK
        );
    }
    // Unknown capability state is a native database error.
    w.exec("ALTER TABLE model_config RENAME TO qa_unavailable_model_config")
        .await;
    let (status, _, kind, _) = w.call("GET", "/api/knowledge/readiness", &alice).await;
    assert_eq!((status, kind), (StatusCode::INTERNAL_SERVER_ERROR, None));
    assert_eq!(
        w.call("GET", "/api/knowledge", &alice).await.0,
        StatusCode::OK
    );
}

async fn seed(w: &World) {
    w.exec(&format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false),
           ('{ADMIN}', 'root', true), ('{NODEF}', 'nodef', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
           ('{WS_A2}', '{ALICE}', 'side', 'Side', 'side', false, 'personal'),
           ('{WS_B}', '{BOB}', 'default', 'Default', 'default', true, 'personal'),
           ('{WS_ADMIN}', '{ADMIN}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'editor');
         INSERT INTO notifications (id, user_id, workspace_id, type, title, metadata, created_at) VALUES
           ('{N_A1}', '{ALICE}', NULL, 'agent_done', 'A1', '{{\"k\": [1, \"x\"]}}', now() - interval '3 minutes'),
           (gen_random_uuid(), '{ALICE}', '{WS_A}', 'pipeline_x', 'A2', '{{}}', now() - interval '2 minutes'),
           (gen_random_uuid(), '{ALICE}', '{WS_A2}', 'agent_other', 'A-side', '{{}}', now() - interval '1 minutes'),
           (gen_random_uuid(), '{ALICE}', '{SPACE}', 'agent_space', 'A-space', '{{}}', now()),
           ('{N_B1}', '{BOB}', NULL, 'agent_done', 'B1', '{{}}', now());
         UPDATE notifications SET read = true WHERE title = 'A2';"
    ))
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One isolated database, ordered lifecycle and rollback checks.
async fn companion_goal_retries_revisions_dependencies_and_tenant_isolation() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let bob = [("authorization", "Bearer tok-bob")];
    let request = json!({
        "requestKey":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        "title":" QA goal ", "request":"Verify isolated lifecycle",
        "outcome":"Verified", "acceptanceCriteria":["No lost updates"], "priority":0
    });
    let (status, goal, kind) = w
        .call_json("POST", "/api/companion/goals", &alice, &request)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{goal}");
    assert_eq!(goal["title"], "QA goal");
    assert_eq!(goal["state"], "queued");
    let id = goal["id"].as_str().unwrap();
    let path = format!("/api/companion/goals/{id}");
    let rev = goal["revision"].as_i64().unwrap();
    let retry = w
        .call_json("POST", "/api/companion/goals", &alice, &request)
        .await;
    assert_eq!(retry.0, StatusCode::OK);
    assert_eq!(retry.1["id"], goal["id"]);

    // Two writers holding the same revision: exactly one wins, without a timing assumption.
    let update = json!({"expectedRevision":rev,"priority":3});
    let (first, second) = tokio::join!(
        w.call_json("PATCH", &path, &alice, &update),
        w.call_json("PATCH", &path, &alice, &update)
    );
    let mut statuses = [first.0.as_u16(), second.0.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409]);
    let retry = w
        .call_json("POST", "/api/companion/goals", &alice, &request)
        .await;
    assert_eq!(retry.0, StatusCode::OK);
    assert_eq!(retry.1["priority"], 3); // Retry cannot undo owner's later priority.
    assert_eq!(retry.1["revision"], rev + 1);
    let mut changed_request = request.clone();
    changed_request["outcome"] = json!("Different request");
    let conflict = w
        .call_json("POST", "/api/companion/goals", &alice, &changed_request)
        .await;
    assert_eq!(conflict.0, StatusCode::CONFLICT);

    for (headers, expected) in [
        (&bob[..], StatusCode::NOT_FOUND),
        (&[][..], StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(w.call("GET", &path, headers).await.0, expected);
        assert_eq!(
            w.call_json("PATCH", &path, headers, &update).await.0,
            expected
        );
    }
    let mut side = alice.to_vec();
    side.push(("x-octipus-workspace", WS_A2));
    assert_eq!(w.call("GET", &path, &side).await.0, StatusCode::NOT_FOUND);

    // Invalid schemas, self-cycle and missing dependency all roll back.
    for (payload, expected) in [
        (
            json!({"expectedRevision":rev+1,"priority":4}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"expectedRevision":rev+1,"dependencies":[id]}),
            StatusCode::CONFLICT,
        ),
        (
            json!({"expectedRevision":rev+1,"dependencies":[BOB]}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let result = w.call_json("PATCH", &path, &alice, &payload).await;
        assert_eq!(result.0, expected, "{}", result.1);
    }
    let read = w.call("GET", &path, &alice).await;
    assert_eq!(read.1["goal"]["revision"], rev + 1);
    assert_eq!(read.1["goal"]["dependencies"], json!([]));

    let started = Instant::now();
    for _ in 0..100 {
        let response = w.call("GET", &path, &alice).await;
        assert_eq!(response.0, StatusCode::OK);
        assert_eq!(response.1["goal"]["revision"], rev + 1);
    }
    eprintln!(
        "100 isolated Companion goal reads: {:?} (observational)",
        started.elapsed()
    );

    // A pause without its session id fails Node's schema before any mutation.
    let control = format!("{path}/control");
    let paused = w
        .call_json("POST", &control, &alice, &json!({"state":"paused"}))
        .await;
    assert_eq!(
        (paused.0, paused.2, paused.1),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
            json!({"error": "Invalid request data"})
        )
    );
    let cancelled = w
        .call_json(
            "PATCH",
            &path,
            &alice,
            &json!({"expectedRevision":rev+1,"state":"cancelled"}),
        )
        .await;
    assert_eq!(cancelled.0, StatusCode::OK, "{}", cancelled.1);
    assert_eq!(cancelled.1["revision"], rev + 2);
    let terminal = w
        .call_json(
            "PATCH",
            &path,
            &alice,
            &json!({"expectedRevision":rev+2,"priority":1}),
        )
        .await;
    assert_eq!(terminal.0, StatusCode::CONFLICT);
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM companion_goals")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM companion_actions")
            .await
            .as_deref(),
        Some("0")
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, one ordered scenario
async fn pipeline_and_notifications_against_postgres() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    w.session("tok-nodef", NODEF, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];

    // Auth guard: anonymous, unknown token → 401, audited as anonymous.
    let (s, b, kind, h) = w.call("GET", "/api/notifications", &[]).await;
    assert_eq!(
        (s, b, kind),
        (
            StatusCode::UNAUTHORIZED,
            json!({"error": "Authentication required"}),
            None
        )
    );
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["content-type"], "application/json;charset=utf-8");
    let (s, ..) = w
        .call(
            "POST",
            "/api/notifications/read-all",
            &[("authorization", "Bearer nope"), ("user-agent", "ua-1")],
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let row = w.audit("/api/notifications/read-all", 401).await;
    assert_eq!(row["user"], Value::Null);
    assert_eq!(row["ip"], "127.0.0.1");
    assert_eq!(row["ua"], "ua-1");
    assert_eq!(row["type"], "notifications");
    assert_eq!(row["details"]["status"], 401);
    assert_eq!(row["details"]["principalKind"], "anonymous");

    // Personal scope: own rows, default workspace + user-level, newest first.
    let (s, b, ..) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!(s, StatusCode::OK);
    let titles: Vec<&str> = b["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["A2", "A1"]);
    assert_eq!(b["unreadCount"], 1);
    let a1 = &b["notifications"][1];
    let keys: Vec<&str> = a1.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "id",
            "userId",
            "workspaceId",
            "type",
            "title",
            "body",
            "metadata",
            "read",
            "deliveredChannels",
            "createdAt"
        ]
    );
    assert_eq!(a1["metadata"], json!({"k": [1, "x"]}));
    assert_eq!(a1["deliveredChannels"], json!([]));
    assert!(
        a1["createdAt"].as_str().unwrap().ends_with('Z')
            && a1["createdAt"].as_str().unwrap().len() == 24
    );

    // Cookie auth, filters, paging, the type-filter error and validation.
    let cookie = [("cookie", "theme=dark; session_token=tok-alice")];
    let (_, b, ..) = w
        .call("GET", "/api/notifications?unread=true", &cookie)
        .await;
    assert_eq!(b["notifications"].as_array().unwrap().len(), 1);
    let (_, b, ..) = w
        .call("GET", "/api/notifications?type=pipeline", &cookie)
        .await;
    assert_eq!(b["notifications"][0]["title"], "A2");
    let (_, b, ..) = w
        .call("GET", "/api/notifications?limit=1&offset=1", &cookie)
        .await;
    assert_eq!(b["notifications"][0]["title"], "A1");
    let (_, b, ..) = w
        .call("GET", "/api/notifications?limit=0&offset=-4", &cookie)
        .await;
    assert_eq!(b["notifications"].as_array().unwrap().len(), 2);
    let (s, b, ..) = w.call("GET", "/api/notifications?type=Bad", &cookie).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::OK,
            json!({"error": "Invalid type filter \"Bad\""})
        )
    );
    let long = format!("/api/notifications?type={}", "a".repeat(33));
    let (s, b, ..) = w.call("GET", &long, &cookie).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "Invalid request data"})
        )
    );
    let (s, b, ..) = w
        .call(
            "GET",
            "/api/notifications?offset=99999999999999999999",
            &cookie,
        )
        .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "Internal server error"})
        )
    );

    // Workspace header: owned slug, unknown slug (default), space member, non-member.
    let (_, b, ..) = w
        .call(
            "GET",
            "/api/notifications",
            &[alice[0], ("x-octipus-workspace", "side")],
        )
        .await;
    assert_eq!(
        b["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["title"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["A-side", "A1"]
    );
    let (_, b, ..) = w
        .call(
            "GET",
            "/api/notifications",
            &[alice[0], ("x-octipus-workspace", "nope")],
        )
        .await;
    assert_eq!(b["notifications"].as_array().unwrap().len(), 2);
    let (_, b, ..) = w
        .call(
            "GET",
            "/api/notifications",
            &[alice[0], ("x-octipus-workspace", " team ")],
        )
        .await;
    assert_eq!(b["notifications"][0]["title"], "A-space");
    assert_eq!(b["unreadCount"], 1);
    let bob_team = [
        ("authorization", "Bearer tok-bob"),
        ("x-octipus-workspace", SPACE),
    ];
    let (s, b, ..) = w.call("GET", "/api/notifications", &bob_team).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({"error": "Space not found", "code": "workspace_denied"})
        )
    );

    // markRead: own row, someone else's row (silent false), non-uuid, admin by id.
    let (_, b, ..) = w
        .call("POST", &format!("/api/notifications/{N_B1}/read"), &alice)
        .await;
    assert_eq!(b, json!({"success": false}));
    let (_, b, ..) = w.call("POST", "/api/notifications/nope/read", &alice).await;
    assert_eq!(b, json!({"success": false}));
    let (_, b, ..) = w
        .call("POST", &format!("/api/notifications/{N_A1}/read"), &alice)
        .await;
    assert_eq!(b, json!({"success": true}));
    let row = w
        .audit(&format!("/api/notifications/{N_A1}/read"), 200)
        .await;
    assert_eq!(
        (
            row["user"].as_str(),
            &row["details"]["status"],
            &row["details"]["principalKind"]
        ),
        (Some(ALICE), &json!(200), &json!("user"))
    );
    let (_, b, ..) = w
        .call(
            "POST",
            &format!("/api/notifications/{N_B1}/read"),
            &[("authorization", "Bearer tok-admin")],
        )
        .await;
    assert_eq!(b, json!({"success": true}));
    let (_, b, ..) = w
        .call(
            "POST",
            "/api/notifications/read-all",
            &[alice[0], ("x-octipus-workspace", "team")],
        )
        .await;
    assert_eq!(b, json!({"success": true}));
    assert_eq!(
        w.scalar("SELECT read::text FROM notifications WHERE title = 'A-space'")
            .await
            .as_deref(),
        Some("true")
    );
    assert_eq!(
        w.scalar("SELECT read::text FROM notifications WHERE title = 'A-side'")
            .await
            .as_deref(),
        Some("false")
    );

    // Non-canonical path: 400 before anything else.
    let (s, b, ..) = w.call("POST", "/api/notifications/%61/read", &alice).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Bad request path", "code": "non_canonical_path"})
        )
    );

    // API tokens: valid with scopes, revoked, expired, disabled owner.
    let good = format!("octi_{}", "g".repeat(43));
    let revoked = format!("octi_{}", "r".repeat(43));
    let expired = format!("octi_{}", "e".repeat(43));
    w.exec(&format!(
        "INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes, revoked_at, expires_at) VALUES
          ('{ALICE}', 'g', '{}', 'octi_g', '{{api:read}}', NULL, NULL),
          ('{ALICE}', 'r', '{}', 'octi_r', '{{}}', now(), NULL),
          ('{ALICE}', 'e', '{}', 'octi_e', '{{}}', NULL, now() - interval '1 second')",
        hash_api_token(&good), hash_api_token(&revoked), hash_api_token(&expired)
    ))
    .await;
    assert_eq!(
        w.call(
            "GET",
            "/api/notifications",
            &[("authorization", &format!("Bearer {good}"))]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        w.call(
            "GET",
            "/api/notifications",
            &[("authorization", &format!("Bearer {revoked}"))]
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        w.call(
            "GET",
            "/api/notifications",
            &[("authorization", &format!("Bearer {expired}"))]
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    // Sessions: stale activity is rewritten, expired and disabled ones are revoked.
    w.session("tok-stale", ALICE, 3_600_000, 120_000).await;
    assert_eq!(
        w.call(
            "GET",
            "/api/notifications",
            &[("authorization", "Bearer tok-stale")]
        )
        .await
        .0,
        StatusCode::OK
    );
    let stored: Value = serde_json::from_str(
        &w.scalar(&format!(
            "SELECT value FROM kv_store WHERE key = '{}'",
            session_cache_key("tok-stale")
        ))
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(stored["username"], "alice");
    assert_eq!(
        stored
            .as_object()
            .unwrap()
            .keys()
            .next()
            .map(String::as_str),
        Some("userId")
    );
    w.session("tok-expired", ALICE, -1000, 0).await;
    assert_eq!(
        w.call(
            "GET",
            "/api/notifications",
            &[("authorization", "Bearer tok-expired")]
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT key FROM kv_store WHERE key = '{}'",
            session_cache_key("tok-expired")
        ))
        .await,
        None
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM audit_log WHERE action = 'logout' AND user_id = '{ALICE}'"
        ))
        .await
        .as_deref(),
        Some("1")
    );
    w.exec(&format!(
        "UPDATE users SET is_active = false WHERE id = '{BOB}'"
    ))
    .await;
    assert_eq!(
        w.call(
            "GET",
            "/api/notifications",
            &[("authorization", "Bearer tok-bob")]
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    w.exec(&format!(
        "UPDATE users SET is_active = true WHERE id = '{BOB}'"
    ))
    .await;
    // The disabled check revoked Bob's session; he signs in again.
    w.session("tok-bob", BOB, 3_600_000, 0).await;

    // Admin impersonation runs with the target's notification access.
    w.exec(&format!(
        "INSERT INTO impersonation_sessions (actor_user_id, target_user_id, actor_session_hash, expires_at)
         VALUES ('{ADMIN}', '{ALICE}', '{}', now() + interval '1 hour')",
        sha256_hex(b"tok-admin")
    ))
    .await;
    let (status, impersonated, kind, _) = w
        .call(
            "GET",
            "/api/notifications",
            &[("authorization", "Bearer tok-admin")],
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let (status, target, _, _) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(impersonated, target);
    // A user without a default workspace gets one natively
    // (`ensureDefaultWorkspace`), as Node's derive creates it.
    let (status, _, kind, _) = w
        .call(
            "GET",
            "/api/notifications",
            &[("authorization", "Bearer tok-nodef")],
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(
        w.scalar(&format!(
            "SELECT slug || ':' || files_dir FROM workspaces WHERE user_id = '{NODEF}' AND is_default"
        ))
        .await
        .as_deref(),
        Some("default:default")
    );
    let hosted = World::new(pool.clone(), &[("ARTIFACTS_HOST", "artifacts.example")]);
    // The artifact host is split off by Host only; the app host stays native.
    let (status, body, kind, _) = hosted.call("GET", "/api/notifications", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert!(body["notifications"].is_array(), "{body}");

    // CORS: listed origin echoed with credentials, others get nothing.
    let (_, _, _, h) = w
        .call(
            "GET",
            "/api/notifications",
            &[alice[0], ("origin", "http://localhost:3001")],
        )
        .await;
    assert_eq!(h["access-control-allow-origin"], "http://localhost:3001");
    assert_eq!(h["access-control-allow-credentials"], "true");
    let (_, _, _, h) = w
        .call(
            "GET",
            "/api/notifications",
            &[alice[0], ("origin", "http://evil.example")],
        )
        .await;
    assert!(h.get("access-control-allow-origin").is_none());

    // Per-user quota: headers on every call, 429 past the limit; anonymous skips it.
    w.exec("DELETE FROM kv_store WHERE key LIKE 'ratecount:%'")
        .await;
    w.exec(&format!(
        "INSERT INTO user_quotas (user_id, max_api_calls_per_minute) VALUES ('{BOB}', 2)"
    ))
    .await;
    // Bob's cap is cached from earlier requests; the admin route drops it.
    w.node_write("PATCH", &format!("/api/admin/quotas/{BOB}"))
        .await;
    let bob = [("authorization", "Bearer tok-bob")];
    let (s, _, _, h) = w.call("GET", "/api/notifications", &bob).await;
    assert_eq!(
        (s, &h["x-ratelimit-limit"], &h["x-ratelimit-remaining"]),
        (StatusCode::OK, &"2".parse().unwrap(), &"1".parse().unwrap())
    );
    w.call("GET", "/api/notifications", &bob).await;
    let (s, b, _, h) = w.call("POST", "/api/notifications/read-all", &bob).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(b["quota"], json!({"kind": "apiCallsPerMinute", "max": 2}));
    assert!(h.contains_key("retry-after"));
    let row = w.audit("/api/notifications/read-all", 429).await;
    assert_eq!(row["user"].as_str(), Some(BOB));

    // Baseline per-IP limit (API_RATE_LIMIT_PER_MINUTE).
    w.exec("DELETE FROM kv_store WHERE key LIKE 'ratecount:%'")
        .await;
    let tight = World::new(pool.clone(), &[("API_RATE_LIMIT_PER_MINUTE", "1")]);
    assert_eq!(
        tight.call("GET", "/api/notifications", &[]).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (s, b, ..) = tight.call("GET", "/api/notifications", &[]).await;
    assert_eq!(
        (s, &b["error"]),
        (
            StatusCode::TOO_MANY_REQUESTS,
            &json!("Too many requests. Please try again later.")
        )
    );

    // Audit shadow off: no row for a write.
    w.set_setting("multiuser.auditShadow", "false", "boolean", json!(false))
        .await;
    // Settings writes are native; any write Node answers settles the same way.
    w.node_write("PUT", "/api/node-only-write").await;
    w.exec("DELETE FROM kv_store WHERE key LIKE 'ratecount:%'")
        .await;
    let before = w
        .scalar("SELECT count(*)::text FROM audit_log WHERE action = 'api_request'")
        .await;
    w.call("POST", "/api/notifications/read-all", &alice).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM audit_log WHERE action = 'api_request'")
            .await,
        before
    );
}

#[tokio::test]
async fn auth_precedence_and_denied_writes_preserve_other_tenants() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    let path = format!("/api/notifications/{N_A1}/read");

    // A valid cookie cannot rescue an invalid bearer or replace its user.
    let (status, body, ..) = w
        .call(
            "POST",
            &path,
            &[
                ("authorization", "Bearer invalid"),
                ("cookie", "session_token=tok-alice"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json!({"error": "Authentication required"}));
    assert_eq!(w.audit(&path, 401).await["user"], Value::Null);

    let (status, body, ..) = w
        .call(
            "POST",
            &path,
            &[
                ("authorization", "Bearer tok-bob"),
                ("cookie", "session_token=tok-alice"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"success": false}));
    assert_eq!(w.audit(&path, 200).await["user"], BOB);
    assert_eq!(
        w.scalar(&format!(
            "SELECT read::text FROM notifications WHERE id = '{N_A1}'"
        ))
        .await
        .as_deref(),
        Some("false")
    );

    // Denied shared workspace must stop read-all before any update.
    let (status, body, ..) = w
        .call(
            "POST",
            "/api/notifications/read-all",
            &[
                ("authorization", "Bearer tok-bob"),
                ("x-octipus-workspace", SPACE),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "workspace_denied");
    assert_eq!(
        w.audit("/api/notifications/read-all", 404).await["user"],
        BOB
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT read::text FROM notifications WHERE id = '{N_B1}'"
        ))
        .await
        .as_deref(),
        Some("false")
    );

    // Other auth schemes use the cookie; successful write is persisted.
    let (status, body, ..) = w
        .call(
            "POST",
            &path,
            &[
                ("authorization", "Basic ignored"),
                ("cookie", "session_token=tok-alice"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"success": true}));
    assert_eq!(
        w.scalar(&format!(
            "SELECT read::text FROM notifications WHERE id = '{N_A1}'"
        ))
        .await
        .as_deref(),
        Some("true")
    );
}

#[tokio::test]
async fn delegation_and_noncanonical_paths_do_not_consume_native_quota() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;

    let unread = || async {
        w.scalar("SELECT count(*)::text FROM notifications WHERE read = false")
            .await
            .and_then(|c| c.parse::<i64>().ok())
            .unwrap()
    };
    let alice_unread = format!(
        "SELECT count(*)::text FROM notifications WHERE read = false AND user_id = '{ALICE}'"
    );
    let before = unread().await;
    let mine: i64 = w.scalar(&alice_unread).await.unwrap().parse().unwrap();
    let (status, ..) = w.call("POST", "/api/notifications/%61/read", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM kv_store WHERE key LIKE 'ratecount:%'")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(unread().await, before);
    // Nothing is delegated any more: with an artifact host configured the
    // app host answers natively and, like Node, counts against the quota.
    let hosted = World::new(pool, &[("ARTIFACTS_HOST", "artifacts.example")]);
    let (status, body, kind, _) = hosted
        .call(
            "POST",
            "/api/notifications/read-all",
            &[("authorization", "Bearer tok-alice")],
        )
        .await;
    assert_eq!(
        (status, body, kind),
        (StatusCode::OK, json!({"success": true}), None)
    );
    // Only the caller's scope is marked read (`contentRepos(principal)`).
    let left: i64 = w.scalar(&alice_unread).await.unwrap().parse().unwrap();
    assert!(left < mine, "{left} of {mine} still unread");
    assert_eq!(unread().await, before - (mine - left));
    assert_ne!(
        w.scalar("SELECT count(*)::text FROM kv_store WHERE key LIKE 'ratecount:%'")
            .await
            .as_deref(),
        Some("0")
    );
}

#[tokio::test]
async fn concurrent_requests_enforce_exact_quota_and_benchmark_native_reads() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.exec(&format!(
        "INSERT INTO user_quotas (user_id, max_api_calls_per_minute) VALUES ('{ALICE}', 2)"
    ))
    .await;
    let headers = [("authorization", "Bearer tok-alice")];
    let (first, second, third, fourth) = tokio::join!(
        w.call("GET", "/api/notifications", &headers),
        w.call("GET", "/api/notifications", &headers),
        w.call("GET", "/api/notifications", &headers),
        w.call("GET", "/api/notifications", &headers),
    );
    let responses = [first, second, third, fourth];
    assert_eq!(
        responses.iter().filter(|r| r.0 == StatusCode::OK).count(),
        2
    );
    assert_eq!(
        responses
            .iter()
            .filter(|r| r.0 == StatusCode::TOO_MANY_REQUESTS)
            .count(),
        2
    );
    let mut remaining: Vec<_> = responses
        .iter()
        .filter(|r| r.0 == StatusCode::OK)
        .map(|r| r.3["x-ratelimit-remaining"].to_str().unwrap())
        .collect();
    remaining.sort_unstable();
    assert_eq!(remaining, ["0", "1"]);
    for (_, body, _, h) in responses
        .iter()
        .filter(|r| r.0 == StatusCode::TOO_MANY_REQUESTS)
    {
        assert_eq!(
            body["quota"],
            json!({"kind": "apiCallsPerMinute", "max": 2})
        );
        assert_eq!(h["x-ratelimit-remaining"], "0");
        let retry: u64 = h["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((1..=60).contains(&retry));
    }

    // Expire by SQL, not wall-clock sleeps. The next window starts at one.
    w.exec(
        "UPDATE kv_store SET expires_at = now() - interval '1 second' WHERE key LIKE 'ratecount:%'",
    )
    .await;
    let (status, _, _, h) = w.call("GET", "/api/notifications", &headers).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h["x-ratelimit-remaining"], "1");

    // Observational benchmark: no host-speed assertion or shared fixtures.
    w.exec(&format!(
        "UPDATE user_quotas SET max_api_calls_per_minute = 0 WHERE user_id = '{ALICE}'"
    ))
    .await;
    w.node_write("PATCH", &format!("/api/admin/quotas/{ALICE}"))
        .await;
    let started = Instant::now();
    for _ in 0..20 {
        let (status, body, kind, _) = w.call("GET", "/api/notifications", &headers).await;
        assert_eq!(status, StatusCode::OK);
        // In-process native replies have no override; metrics assigns Native.
        assert_eq!(kind, None);
        assert_eq!(body["notifications"].as_array().unwrap().len(), 2);
    }
    eprintln!(
        "native notification read benchmark: 20 requests in {:?}",
        started.elapsed()
    );
}

/// Settings and quota changes reach native requests when they reach Node:
/// a notified change before the answer to the write that made it, a row
/// written behind the service's back not at all, CORS never after boot, and
/// a per-user cap after the admin route or Node's 10 s TTL.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, one ordered scenario
async fn settings_and_quota_changes_follow_node_timing() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let limit = |h: &axum::http::HeaderMap| h["x-ratelimit-limit"].to_str().unwrap().to_owned();
    let cors = |h: &axum::http::HeaderMap| h.get("access-control-allow-origin").cloned();
    let clear_counts = || w.exec("DELETE FROM kv_store WHERE key LIKE 'ratecount:%'");

    // Cold: the boot snapshot.
    let (s, _, _, h) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!((s, limit(&h)), (StatusCode::OK, "600".to_owned()));

    // A row written without the notification: Node never sees it.
    w.exec("INSERT INTO settings (key, value, value_type, category) VALUES ('api.rateLimitMax', '5', 'number', 'api')").await;
    w.node_write("PATCH", &format!("/api/admin/quotas/{ALICE}"))
        .await;
    let (_, _, _, h) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!(limit(&h), "600");

    // Hot: a notified change. The cached effective cap keeps the old default
    // (Node's quotaCache does too) until the admin route or the TTL drops it.
    w.set_setting("api.rateLimitMax", "7", "number", json!(7))
        .await;
    w.node_write("PUT", "/api/node-only-write").await;
    let (_, _, _, h) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!(limit(&h), "600");
    w.node_write("DELETE", &format!("/api/admin/quotas/{ALICE}"))
        .await;
    let (_, _, _, h) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!(limit(&h), "7");

    // An override written behind Node's back shows after the TTL, like an
    // override another Node instance wrote.
    clear_counts().await;
    w.exec(&format!(
        "INSERT INTO user_quotas (user_id, max_api_calls_per_minute) VALUES ('{ALICE}', 3)"
    ))
    .await;
    let (_, _, _, h) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!(limit(&h), "7");
    tokio::time::sleep(Duration::from_millis(10_100)).await;
    let (_, _, _, h) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!(limit(&h), "3");

    // CORS is fixed at boot, in the row and in the event alike.
    let origin = |o: &'static str| [alice[0], ("origin", o)];
    w.set_setting(
        "api.corsOrigins",
        r#"["http://new.example"]"#,
        "string_array",
        json!(["http://new.example"]),
    )
    .await;
    w.node_write("PUT", "/api/node-only-write").await;
    clear_counts().await;
    let (_, _, _, h) = w
        .call("GET", "/api/notifications", &origin("http://new.example"))
        .await;
    assert_eq!(cors(&h), None);
    let (_, _, _, h) = w
        .call(
            "GET",
            "/api/notifications",
            &origin("http://localhost:3001"),
        )
        .await;
    assert_eq!(
        cors(&h).as_ref().and_then(|v| v.to_str().ok()),
        Some("http://localhost:3001")
    );
    // A front booted after the change has the new list.
    let later = World::new(pool.clone(), &[]);
    let (_, _, _, h) = later
        .call("GET", "/api/notifications", &origin("http://new.example"))
        .await;
    assert_eq!(
        cors(&h).as_ref().and_then(|v| v.to_str().ok()),
        Some("http://new.example")
    );

    // Node's delete publishes the registry default, not the variable.
    clear_counts().await;
    w.exec("DELETE FROM user_quotas").await;
    octipus_db::pubsub::publish(
        &pool,
        "settings:changed",
        &json!({ "key": "api.rateLimitMax", "value": 600, "oldValue": 7 }),
    )
    .await
    .unwrap();
    w.node_write("DELETE", &format!("/api/admin/quotas/{ALICE}"))
        .await;
    let (_, _, _, h) = w.call("GET", "/api/notifications", &alice).await;
    assert_eq!(limit(&h), "600");

    // A lost listener connection reloads the rows (events were missed),
    // keeping the boot CORS list.
    w.exec("UPDATE settings SET value = '9' WHERE key = 'api.rateLimitMax'")
        .await;
    w.exec(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
         WHERE pid <> pg_backend_pid() AND query LIKE 'LISTEN%'",
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        clear_counts().await;
        w.node_write("DELETE", &format!("/api/admin/quotas/{ALICE}"))
            .await;
        let (_, _, _, h) = w
            .call("GET", "/api/notifications", &origin("http://new.example"))
            .await;
        if limit(&h) == "9" {
            assert_eq!(cors(&h), None);
            break;
        }
        assert!(Instant::now() < deadline, "no reload after a lost listener");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn hot_settings_table_outage_keeps_snapshot_and_applies_notifications() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let headers = [
        ("authorization", "Bearer tok-alice"),
        ("origin", "http://localhost:3001"),
    ];
    let (status, _, _, h) = w.call("GET", "/api/notifications", &headers).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h["x-ratelimit-limit"], "600");

    // This database belongs only to this test. Queries for settings now fail,
    // while auth, quotas, the listener and the notification handler stay usable.
    w.exec("ALTER TABLE settings RENAME TO settings_unavailable")
        .await;
    let (status, _, _, h) = w.call("GET", "/api/notifications", &headers).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h["x-ratelimit-limit"], "600");
    octipus_db::pubsub::publish(
        &w.pool,
        "settings:changed",
        &json!({ "key": "api.rateLimitMax", "value": 17 }),
    )
    .await
    .unwrap();
    octipus_db::pubsub::publish(
        &w.pool,
        "settings:changed",
        &json!({ "key": "api.corsOrigins", "value": ["http://new.example"] }),
    )
    .await
    .unwrap();
    w.node_write("DELETE", &format!("/api/admin/quotas/{ALICE}"))
        .await;
    let (status, _, _, h) = w.call("GET", "/api/notifications", &headers).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h["x-ratelimit-limit"], "17");
    assert_eq!(h["access-control-allow-origin"], "http://localhost:3001");
}

#[tokio::test]
async fn failed_quota_lookup_is_not_cached_and_recovers_on_next_request() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let headers = [("authorization", "Bearer tok-alice")];
    w.exec("ALTER TABLE user_quotas RENAME TO quotas_unavailable")
        .await;
    let (status, _, _, h) = w.call("GET", "/api/notifications", &headers).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!h.contains_key("x-ratelimit-limit"));
    w.exec("ALTER TABLE quotas_unavailable RENAME TO user_quotas")
        .await;
    w.exec(&format!(
        "INSERT INTO user_quotas (user_id, max_api_calls_per_minute) VALUES ('{ALICE}', 1)"
    ))
    .await;
    // No invalidation and no TTL sleep: a failed lookup must not become a cap.
    let (status, _, _, h) = w.call("GET", "/api/notifications", &headers).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h["x-ratelimit-limit"], "1");
    let (status, body, _, _) = w.call("GET", "/api/notifications", &headers).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body["quota"],
        json!({ "kind": "apiCallsPerMinute", "max": 1 })
    );
    assert!(body["retryAfter"].as_i64().unwrap() > 0);
}

/// No settings snapshot since start (database unreachable): the request goes
/// to Node, which answers from the settings it holds, instead of a 500.
#[tokio::test]
async fn unreadable_settings_since_start_hand_the_request_to_node() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(500))
        .connect_lazy("postgres://x@127.0.0.1:1/x")
        .unwrap();
    let w = World::new(pool, &[]);
    for _ in 0..2 {
        let (status, _, kind, _) = w.call("GET", "/api/notifications", &[]).await;
        assert_eq!(
            (status, kind),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
        );
    }
}

/// With a readable settings snapshot every registered route answers natively
/// (anonymous: the auth guard's 401 for `/api` routes).
#[tokio::test]
async fn router_serves_every_registered_route_natively_with_a_database() {
    let (_pg, pool) = start().await;
    let w = World::cutover(pool);
    let mut wrong = vec![];
    for r in native_route_table() {
        // A built-in role: the arm routes hand any other role to Node.
        // A credential id Postgres takes: the vault routes hand any other to Node.
        // Likewise a memory or run id (a non-uuid is Node's uuid input error).
        let path = r
            .path
            .replace("{role}", "review")
            .replace(
                "/api/vault/{id}",
                "/api/vault/2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d",
            )
            .replace(
                "/api/memory/{id}",
                "/api/memory/2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d",
            )
            .replace(
                "/api/verification/{sessionId}",
                "/api/verification/2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d",
            )
            .replace("/runs/{id}", "/runs/2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d")
            .replace(['{', '}'], "");
        // `actionConfig`: a recurring task created without one is Node's.
        // The host-bound routes take their own body shapes only.
        let body = if path.ends_with("/test") {
            json!({})
        } else if path.contains("/cli-tools-kubeconfig") {
            json!({"path": null})
        } else if path.contains("/cli-tools/") {
            json!({"path": "/bin/sh"})
        } else {
            json!({"value": "x", "settings": {}, "actionConfig": {}})
        };
        let (status, _, kind) = w.call_json(r.method, &path, &[], &body).await;
        assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{r:?}");
        // A socket route without an upgrade answers 404 locally.
        if kind.is_some() {
            wrong.push(format!("{} {} {status} {kind:?}", r.method, r.path));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Native settings writes leave what `SettingsService.set` leaves (row,
/// shared cache key, `settings:changed` payload, audit row), the next native
/// read sees them, and the requests Node keeps are handed over untouched.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario, read top to bottom
async fn settings_group_writes_like_node_and_hands_over_what_node_keeps() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[("HOME", "/home/conf")]);
    seed(&w).await;
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer tok-admin")];
    let alice = [("authorization", "Bearer tok-alice")];
    let mut sub = octipus_db::pubsub::Subscriber::connect(&pool)
        .await
        .unwrap();
    sub.subscribe("settings:changed").await.unwrap();

    // A plain write: row, cache key, notification, audit, and the next read.
    let (status, body, kind) = w
        .call_json(
            "PUT",
            "/api/settings/logging.level",
            &admin,
            &json!({"value": "warn"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body, json!({"success": true, "key": "logging.level"}));
    let row = w
        .scalar("SELECT concat_ws('|', value, value_type, category, default_value, is_secret, updated_by, description IS NOT NULL) FROM settings WHERE key = 'logging.level'")
        .await
        .unwrap();
    assert_eq!(row, format!("warn|string|logging|info|f|{ADMIN}|t"));
    let cached = w
        .scalar("SELECT value || '|' || (expires_at > now() + interval '50 seconds' AND expires_at <= now() + interval '60 seconds') FROM kv_store WHERE key = 'settings:logging.level'")
        .await
        .unwrap();
    assert_eq!(cached, "warn|true");
    let (_, event) = tokio::time::timeout(Duration::from_secs(5), sub.try_recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        event.to_string(),
        format!(
            r#"{{"key":"logging.level","value":"warn","oldValue":"info","updatedBy":"{ADMIN}"}}"#
        )
    );
    let details = w
        .scalar("SELECT details::text FROM audit_log WHERE action = 'settings_changed' AND resource_id = 'logging.level'")
        .await
        .unwrap();
    assert_eq!(details, r#"{"key": "logging.level", "isSecret": false}"#);
    let (_, body, kind, _) = w.call("GET", "/api/settings/logging.level", &admin).await;
    assert_eq!((body["value"].clone(), kind), (json!("warn"), None));

    // JavaScript JSON text: `1.0` is `1`, index-like keys first.
    let profiles = json!({"value": [{"w": 1.0, "t": {"2": "b", "1": "a"}}]});
    let (_, body, _) = w
        .call_json("PUT", "/api/settings/voice.profiles", &admin, &profiles)
        .await;
    assert_eq!(body["success"], json!(true), "{body}");
    let raw = w
        .scalar("SELECT value FROM settings WHERE key = 'voice.profiles'")
        .await
        .unwrap();
    assert_eq!(raw, r#"[{"w":1,"t":{"1":"a","2":"b"}}]"#);

    // Refused values write nothing and answer like Node's catch.
    let (_, body, kind) = w
        .call_json(
            "PUT",
            "/api/settings/sessions.retentionDays",
            &admin,
            &json!({"value": 2.5}),
        )
        .await;
    assert_eq!(kind, None);
    assert_eq!(
        body,
        json!({"error": "Invalid value for sessions.retentionDays: Invalid input: expected int, received number"})
    );
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'sessions.retentionDays'")
            .await,
        None
    );

    // Reset writes the default; batch reports per key.
    let (_, body, _) = w
        .call_json(
            "POST",
            "/api/settings/sessions.retentionDays/reset",
            &admin,
            &json!({}),
        )
        .await;
    assert_eq!(
        body,
        json!({"success": true, "key": "sessions.retentionDays", "value": 14})
    );
    let (_, body, kind) = w
        .call_json(
            "PUT",
            "/api/settings/batch",
            &admin,
            &json!({"settings": {"logging.level": "error", "no.key": 1}}),
        )
        .await;
    assert_eq!(kind, None);
    assert_eq!(
        body,
        json!({"updated": ["logging.level"], "errors": {"no.key": "Unknown setting: no.key"}})
    );

    // The setup flag and the home-relative default.
    let (_, body, _, _) = w.call("GET", "/api/settings/setup-status", &[]).await;
    assert_eq!(body, json!({"setupComplete": false}));
    let (_, body, _) = w
        .call_json("POST", "/api/settings/setup-complete", &admin, &json!({}))
        .await;
    assert_eq!(body, json!({"success": true}));
    let (_, body, _, _) = w.call("GET", "/api/settings/setup-status", &[]).await;
    assert_eq!(body, json!({"setupComplete": true}));
    let (_, body, _, _) = w
        .call("GET", "/api/settings/workspace.rootPath", &admin)
        .await;
    assert_eq!(body["defaultValue"], json!("/home/conf/.octipus/workspace"));

    // Non-admins: 200 refusal on writes, 403 on the single read.
    let (status, body, _) = w
        .call_json(
            "PUT",
            "/api/settings/logging.level",
            &alice,
            &json!({"value": "info"}),
        )
        .await;
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({"error": "Admin access required"}))
    );
    let (status, _, kind, _) = w.call("GET", "/api/settings/logging.level", &alice).await;
    assert_eq!((status, kind), (StatusCode::FORBIDDEN, None));

    // Bodies the route schemas refuse: Node's 422, natively.
    for (method, uri, body) in [
        ("PUT", "/api/settings/logging.level", json!({})),
        ("PUT", "/api/settings/batch", json!({"settings": "nope"})),
        (
            "PUT",
            "/api/settings/cli-tools-kubeconfig",
            json!({"path": 1}),
        ),
        (
            "POST",
            "/api/settings/execution-environments/e1/test",
            json!({"command": 5}),
        ),
    ] {
        let (status, body, kind) = w.call_json(method, uri, &admin, &body).await;
        assert_eq!(
            (status, kind, body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                None,
                json!({"error": "Invalid request data"})
            ),
            "{method} {uri}"
        );
    }
    // A percent-encoded unreserved character: `isNonCanonicalPath`'s 400.
    let (status, body, kind, _) = w.call("GET", "/api/settings/logging%2Elevel", &admin).await;
    assert_eq!(
        (status, kind, body["code"].clone()),
        (StatusCode::BAD_REQUEST, None, json!("non_canonical_path"))
    );
    // The host-bound routes are native (item 58c5fd42).
    for uri in [
        "/api/settings/egress",
        "/api/settings/cli-tools",
        "/api/settings/execution-environments",
        "/api/settings/companion-maintenance",
    ] {
        let (status, _, kind, _) = w.call("GET", uri, &admin).await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{uri}");
    }
    let (status, body, kind) = w
        .call_json(
            "PUT",
            "/api/settings/companion-maintenance",
            &admin,
            &json!({"value": 1}),
        )
        .await;
    assert_eq!(
        (status, body["error"].clone(), kind),
        (
            StatusCode::BAD_REQUEST,
            json!("Choose valid existing directories and runtime options"),
            None
        )
    );
    // Native now: every boot-schema check, resets of Node-checked keys,
    // workspace paths (relative ones against this process's directory),
    // artifact hosts (item c6c64a58; a set one hands all routing to Node,
    // so only the refusal and the empty value are asserted here).
    for (method, uri, body, want) in [
        (
            "PUT",
            "/api/settings/n8n.url",
            json!({"value": "http://x"}),
            json!({"success": true, "key": "n8n.url"}),
        ),
        (
            "PUT",
            "/api/settings/workspace.rootPath",
            json!({"value": "relative/dir"}),
            json!({"error": "Invalid path: relative/dir (does not exist or is not a directory)"}),
        ),
        (
            "PUT",
            "/api/settings/workspace.rootPath",
            json!({"value": "/tmp/../tmp"}),
            json!({"success": true, "key": "workspace.rootPath"}),
        ),
        (
            "PUT",
            "/api/settings/security.trustedProxies",
            json!({"value": ["fe80::1%eth0"]}),
            json!({"success": true, "key": "security.trustedProxies"}),
        ),
        (
            "PUT",
            "/api/settings/artifacts.host",
            json!({"value": "not a host"}),
            json!({"error": "artifacts.host: \"not a host\" is not a host name"}),
        ),
        (
            "PUT",
            "/api/settings/batch",
            json!({"settings": {"n8n.url": "x"}}),
            json!({"updated": [], "errors": {"n8n.url": "Invalid value for n8n.url: Invalid URL"}}),
        ),
        (
            "PUT",
            "/api/settings/security.trustedProxies",
            json!({"value": ["10.0.0.0/8", "x"]}),
            json!({"error": "Invalid value for security.trustedProxies: must be an IP address or CIDR range (e.g. 127.0.0.1, 10.0.0.0/8, fd00::/8)"}),
        ),
        (
            "POST",
            "/api/settings/n8n.url/reset",
            json!({}),
            json!({"error": "Invalid value for n8n.url: Invalid URL"}),
        ),
        (
            "POST",
            "/api/settings/security.egressPolicy/reset",
            json!({}),
            json!({"success": true, "key": "security.egressPolicy", "value": {"default": "allow", "rules": [], "tools": {}, "roles": {}, "requireEnforcement": false}}),
        ),
        (
            "PUT",
            "/api/settings/workspace.rootPath",
            json!({"value": "/nonexistent-settings-dir"}),
            json!({"error": "Invalid path: /nonexistent-settings-dir (does not exist or is not a directory)"}),
        ),
        (
            "PUT",
            "/api/settings/workspace.rootPath",
            json!({"value": "/tmp"}),
            json!({"success": true, "key": "workspace.rootPath"}),
        ),
        (
            "PUT",
            "/api/settings/artifacts.host",
            json!({"value": ""}),
            json!({"success": true, "key": "artifacts.host"}),
        ),
    ] {
        let (status, got, kind) = w.call_json(method, uri, &admin, &body).await;
        assert_eq!(
            (status, kind),
            (StatusCode::OK, None),
            "{method} {uri} {got}"
        );
        if uri.ends_with("egressPolicy/reset") {
            assert_eq!(got["success"], json!(true), "{got}");
        } else {
            assert_eq!(got, want, "{method} {uri}");
        }
    }
    // A vault secret no key decrypts reads as absent, natively, like
    // `getSystemSecret`'s catch (vault reads: `vault_writes_are_native…`).
    w.exec(
        "INSERT INTO vault (user_id, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, scope)
         VALUES ('system', 'litellm_api_key', 'api_key', 'x', 'x', 'x', 'system')",
    )
    .await;
    for uri in [
        "/api/settings/litellm.apiKey",
        "/api/settings/category/litellm",
        "/api/settings",
    ] {
        let (status, _, kind, _) = w.call("GET", uri, &admin).await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{uri}");
    }
    let (_, body, _, _) = w.call("GET", "/api/settings/litellm.apiKey", &admin).await;
    assert_eq!(body["value"], json!(""));
}

#[tokio::test]
async fn settings_notifications_obey_utf8_spill_boundary_and_read_your_write() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    w.session("settings-boundary-admin", ADMIN, 3_600_000, 0)
        .await;
    let admin = [("authorization", "Bearer settings-boundary-admin")];
    let started = Instant::now();

    for target in [6999, 7000, 7001] {
        let (_, body, kind) = w
            .call_json(
                "PUT",
                "/api/settings/voice.profiles",
                &admin,
                &json!({"value": []}),
            )
            .await;
        assert_eq!((body["success"].clone(), kind), (json!(true), None));
        let mut wire = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        wire.listen("settings_changed_1ufqc0t").await.unwrap();
        let mut consumer = octipus_db::pubsub::Subscriber::connect(&pool)
            .await
            .unwrap();
        consumer.subscribe("settings:changed").await.unwrap();
        let overhead = octipus_models::js::stringify(&json!({
            "key": "voice.profiles", "value": [""], "oldValue": [], "updatedBy": ADMIN
        }))
        .len();
        // Multibyte data distinguishes UTF-8 bytes from character/UTF-16 counts.
        let remaining = target - overhead;
        let text = format!("{}{}", "é".repeat(remaining / 2), "x".repeat(remaining % 2));
        let value = json!([text]);
        let expected = json!({
            "key": "voice.profiles", "value": value, "oldValue": [], "updatedBy": ADMIN
        });
        let serialized = octipus_models::js::stringify(&expected);
        assert_eq!(serialized.len(), target);
        let (status, body, kind) = w
            .call_json(
                "PUT",
                "/api/settings/voice.profiles",
                &admin,
                &json!({"value": value}),
            )
            .await;
        assert_eq!(
            (status, body["success"].clone(), kind),
            (StatusCode::OK, json!(true), None)
        );
        let note = tokio::time::timeout(Duration::from_secs(5), wire.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(note.channel(), "settings_changed_1ufqc0t");
        let payload: Value = serde_json::from_str(note.payload()).unwrap();
        if target <= 7000 {
            assert_eq!(payload, expected);
            assert_eq!(note.payload(), serialized);
        } else {
            let key = payload["__spill"].as_str().unwrap();
            assert!(key.starts_with("pubsub:spill:settings:changed:"));
            let row: (String, bool) = sqlx::query_as(
                "SELECT value, expires_at > now() + interval '290 seconds' AND expires_at <= now() + interval '300 seconds' FROM kv_store WHERE key = $1",
            )
            .bind(key).fetch_one(&pool).await.unwrap();
            assert_eq!(row, (serialized, true));
        }
        let (_, message) = tokio::time::timeout(Duration::from_secs(5), consumer.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message, expected);
        let (_, read, kind, _) = w.call("GET", "/api/settings/voice.profiles", &admin).await;
        assert_eq!((read["value"].clone(), kind), (value.clone(), None));
        assert_eq!(
            w.scalar("SELECT value FROM settings WHERE key = 'voice.profiles'")
                .await,
            Some(octipus_models::js::stringify(&value))
        );
        assert_eq!(
            w.scalar("SELECT value FROM kv_store WHERE key = 'settings:voice.profiles'")
                .await,
            Some(octipus_models::js::stringify(&value))
        );
    }
    eprintln!(
        "settings spill boundary flow (6 writes, 3 reads): {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn settings_rejections_and_delegated_batches_leave_no_partial_writes() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    w.session("settings-refusal-admin", ADMIN, 3_600_000, 0)
        .await;
    w.session("settings-refusal-alice", ALICE, 3_600_000, 0)
        .await;
    let admin = [("authorization", "Bearer settings-refusal-admin")];
    let alice = [("authorization", "Bearer settings-refusal-alice")];
    let (_, body, _) = w
        .call_json(
            "PUT",
            "/api/settings/logging.level",
            &admin,
            &json!({"value": "warn"}),
        )
        .await;
    assert_eq!(body["success"], json!(true));
    let before = settings_rows(&pool).await;
    let audits = w
        .scalar("SELECT count(*)::text FROM audit_log WHERE action = 'settings_changed'")
        .await;

    for (headers, uri, body, delegated) in [
        (
            &admin,
            "/api/settings/logging.level",
            json!({"value": "invalid"}),
            false,
        ),
        (
            &admin,
            "/api/settings/sessions.retentionDays",
            json!({"value": 2.5}),
            false,
        ),
        (
            &admin,
            "/api/settings/batch",
            json!({"settings": {"no.key": 1, "logging.level": "invalid"}}),
            false,
        ),
        (
            &alice,
            "/api/settings/batch",
            json!({"settings": {"logging.level": "error"}}),
            false,
        ),
        (
            &admin,
            "/api/settings/batch",
            json!({"settings": {}}),
            false,
        ),
        (
            &admin,
            "/api/settings/batch",
            json!({"settings": {"logging.level": "invalid", "n8n.url": "example.invalid"}}),
            false,
        ),
        (
            &admin,
            "/api/settings/batch",
            json!({"settings": {"logging.level": "invalid", "artifacts.host": "not a host"}}),
            false,
        ),
    ] {
        let (status, result, kind) = w.call_json("PUT", uri, headers, &body).await;
        if delegated {
            assert_eq!(
                (status, kind),
                (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
            );
        } else {
            assert_eq!((status, kind), (StatusCode::OK, None), "{result}");
            assert!(
                result.get("error").is_some() || result["updated"] == json!([]),
                "{result}"
            );
        }
        let after = settings_rows(&pool).await;
        assert_eq!(after, before, "{uri}: {body}");
        assert_eq!(
            w.scalar("SELECT value FROM kv_store WHERE key = 'settings:logging.level'")
                .await,
            Some("warn".into())
        );
        assert_eq!(
            w.scalar("SELECT count(*)::text FROM audit_log WHERE action = 'settings_changed'")
                .await,
            audits
        );
        assert_eq!(
            w.scalar(
                "SELECT count(*)::text FROM kv_store WHERE key = 'settings:sessions.retentionDays'"
            )
            .await,
            Some("0".into())
        );
    }
}

async fn settings_rows(pool: &PgPool) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT key, value, updated_at::text FROM settings ORDER BY key")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one isolated database, ordered persona lifecycle
async fn persona_lifecycle_boundaries_and_isolation_against_postgres() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("persona-alice", ALICE, 3_600_000, 0).await;
    w.session("persona-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer persona-alice")];
    let bob = [("authorization", "Bearer persona-bob")];

    for path in ["/api/persona", "/api/persona/arms", "/api/persona/presets"] {
        let (status, _, kind, _) = w.call("GET", path, &[]).await;
        assert_eq!((status, kind), (StatusCode::UNAUTHORIZED, None));
    }
    let (status, initial, kind, _) = w.call("GET", "/api/persona", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(initial["name"], "Octipus");
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM profiles WHERE category = 'assistant'")
            .await,
        Some("0".into())
    );
    let (status, presets, _, _) = w.call("GET", "/api/persona/presets", &alice).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        presets["presets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "mentor")
    );

    // Diagnostic benchmark only: no wall-clock assertion that could make CI flaky.
    let started = Instant::now();
    for _ in 0..32 {
        let (status, _, kind, _) = w.call("GET", "/api/persona", &alice).await;
        assert_eq!((status, kind), (StatusCode::OK, None));
    }
    eprintln!(
        "persona native GET benchmark: 32 requests in {:?} (debug build, isolated Postgres)",
        started.elapsed()
    );

    // JS counts UTF-16 units: twenty emoji fit the 40-unit name limit.
    let name = "🦀".repeat(20);
    let (status, saved, kind) = w
        .call_json(
            "PATCH",
            "/api/persona",
            &alice,
            &json!({"name": name, "tone": "terse", "narration": "minimal"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(saved["persona"]["name"], name);
    for invalid in [
        json!({"name": "🦀".repeat(21)}),
        json!({"name": null}),
        json!([]),
    ] {
        let (status, _, kind) = w.call_json("PATCH", "/api/persona", &alice, &invalid).await;
        assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
    }
    let (status, _, _) = w
        .call_json("PATCH", "/api/persona", &alice, &json!({}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, unchanged, _, _) = w.call("GET", "/api/persona", &alice).await;
    assert_eq!(unchanged["name"], name);
    assert_eq!(unchanged["tone"], "terse");

    for (body, expected) in [
        (json!({"form": "ink", "color": "coral"}), StatusCode::OK),
        (
            json!({"form": "ink", "color": "coral", "extra": true}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"form": "ink", "color": "toString"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, _, kind) = w
            .call_json("PUT", "/api/persona/appearance", &alice, &body)
            .await;
        assert_eq!((status, kind), (expected, None));
    }
    let fact = "🦀".repeat(140);
    for (value, expected) in [
        (fact.clone(), StatusCode::OK),
        ("🦀".repeat(141), StatusCode::UNPROCESSABLE_ENTITY),
        ("abc".into(), StatusCode::UNPROCESSABLE_ENTITY),
        ("    ".into(), StatusCode::BAD_REQUEST),
    ] {
        let (status, _, kind) = w
            .call_json(
                "POST",
                "/api/persona/facts",
                &alice,
                &json!({"fact": value}),
            )
            .await;
        assert_eq!((status, kind), (expected, None));
    }
    let (status, _, kind) = w
        .call_json(
            "PUT",
            "/api/persona/arms/qa",
            &alice,
            &json!({"presetId": "mentor"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let (_, arms, _, _) = w.call("GET", "/api/persona/arms", &alice).await;
    assert_eq!(arms["arms"]["qa"], "mentor");
    let (_, bob_persona, _, _) = w.call("GET", "/api/persona", &bob).await;
    assert_eq!(bob_persona, initial);
    let (_, bob_arms, _, _) = w.call("GET", "/api/persona/arms", &bob).await;
    assert_eq!(bob_arms["arms"], json!({}));
    let (status, _, _, _) = w.call("DELETE", "/api/persona/facts/0", &bob).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Native ownership proves these work with no Node server listening.
    for (index, expected) in [
        ("-1", StatusCode::BAD_REQUEST),
        ("Infinity", StatusCode::BAD_REQUEST),
        ("0.5", StatusCode::NOT_FOUND),
        ("99", StatusCode::NOT_FOUND),
    ] {
        let (status, _, kind, _) = w
            .call("DELETE", &format!("/api/persona/facts/{index}"), &alice)
            .await;
        assert_eq!((status, kind), (expected, None));
    }
    let (_, current, _, _) = w.call("GET", "/api/persona", &alice).await;
    assert_eq!(current["userFacts"], json!([fact]));
    assert_eq!(
        current["appearance"],
        json!({"form": "ink", "color": "coral"})
    );
    for path in ["/api/persona/facts/-0", "/api/persona/arms/qa"] {
        let (status, _, kind, _) = w.call("DELETE", path, &alice).await;
        assert_eq!((status, kind), (StatusCode::OK, None));
    }
    // An unregistered role is the command's refusal text, natively.
    let (status, body, kind, _) = w
        .call("DELETE", "/api/persona/arms/custom-runtime-role", &alice)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("Unknown role \"custom-runtime-role\". Valid roles: ")
    );
    let (status, _, kind, _) = w.call("DELETE", "/api/persona/facts/%30", &alice).await;
    assert_eq!(kind, None, "{status}");
    let (status, _, kind, _) = w.call("POST", "/api/persona/reset", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let (_, reset, _, _) = w.call("GET", "/api/persona", &alice).await;
    assert_eq!(reset, initial);
    let (_, arms, _, _) = w.call("GET", "/api/persona/arms", &alice).await;
    assert_eq!(arms["arms"], json!({}));
}

/// A native save's deferred re-index stands down when Node rewrote the body
/// meanwhile (a to-do promotion, still proxied): Node's own timer then owns
/// the re-index, as its single timer would have been replaced in a Node-only
/// run. A write that keeps the body (pin) does not stop it. Without that the
/// catch-up row of a note came earlier than Node's (item df06c7a4).
#[tokio::test]
async fn deferred_note_reindex_yields_to_a_later_node_body_write() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let mut ids = vec![];
    for title in ["rewritten", "pinned"] {
        let (status, body, kind) = w
            .call_json(
                "POST",
                "/api/notes",
                &alice,
                &json!({"title": title, "body": "quiet"}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(body["indexQueued"], true);
        ids.push(body["note"]["id"].as_str().unwrap().to_owned());
    }
    // What Node's to-do write and a pin leave in the row.
    w.exec(&format!(
        "UPDATE notes SET body = 'quiet ^todo-abcdef12', body_sha256 = 'other', updated_at = clock_timestamp() WHERE id = '{}';
         UPDATE notes SET pinned = true, updated_at = clock_timestamp() WHERE id = '{}';",
        ids[0], ids[1]
    ))
    .await;
    tokio::time::sleep(Duration::from_millis(6_500)).await;
    let backlog =
        |id: &str| format!("SELECT count(*)::text FROM index_backlog WHERE source_id = '{id}'");
    assert_eq!(
        w.scalar(&backlog(&ids[0])).await.as_deref(),
        Some("0"),
        "re-indexed over Node's body write"
    );
    assert_eq!(
        w.scalar(&backlog(&ids[1])).await.as_deref(),
        Some("1"),
        "a pin stopped the re-index"
    );
}

/// A later native save must take ownership back after a Node body rewrite.
/// Deleted/empty notes must not reach catch-up; rejected writes must not
/// suppress the valid save's timer. Each case shares only this private DB.
#[tokio::test]
async fn deferred_note_reindex_resave_delete_empty_and_refused_write() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("reindex-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer reindex-alice")];
    let mut ids = Vec::new();
    for title in ["resaved", "deleted", "empty", "refused"] {
        let (status, reply, kind) = w
            .call_json(
                "POST",
                "/api/notes",
                &alice,
                &json!({"title": title, "body": "original"}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{reply}");
        assert_eq!(reply["indexQueued"], true);
        ids.push(reply["note"]["id"].as_str().unwrap().to_owned());
    }
    sqlx::query("UPDATE notes SET body = $1, body_sha256 = $2 WHERE id = $3::uuid")
        .bind("Node rewrite")
        .bind(sha256_hex(b"Node rewrite"))
        .bind(&ids[0])
        .execute(&w.pool)
        .await
        .unwrap();
    for (id, title, body) in [
        (&ids[0], "resaved", "latest native body"),
        (&ids[2], "empty", " \t\n"),
    ] {
        let (status, reply, kind) = w
            .call_json(
                "POST",
                "/api/notes",
                &alice,
                &json!({"id": id, "title": title, "body": body}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{reply}");
        assert_eq!(reply["note"]["bodySha256"], sha256_hex(body.as_bytes()));
    }
    let (status, _, kind, _) = w
        .call(
            "DELETE",
            &format!("/api/notes/{}?hard=true", ids[1]),
            &alice,
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let (status, _, kind) = w
        .call_json(
            "POST",
            "/api/notes",
            &alice,
            &json!({"id": ids[3], "title": "refused", "body": "must not save", "ifSha256": "0".repeat(64)}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::CONFLICT, None));

    // Allow the production debounce, then poll for both positive witnesses
    // rather than assuming database work completed at a fixed instant. The
    // bound only stops a hang: 15 s was sized for an idle host and expired
    // under full-workspace load (b7d90047) while the catch-up was still due.
    tokio::time::sleep(Duration::from_millis(6_500)).await;
    let deadline = Instant::now() + Duration::from_mins(3);
    loop {
        if w.scalar("SELECT count(*)::text FROM index_backlog")
            .await
            .as_deref()
            == Some("2")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "valid notes did not reach catch-up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for (id, expected) in ids.iter().zip(["1", "0", "0", "1"]) {
        assert_eq!(
            w.scalar(&format!(
                "SELECT count(*)::text FROM index_backlog WHERE source_id = '{id}'"
            ))
            .await
            .as_deref(),
            Some(expected),
            "unexpected deferred indexing for {id}"
        );
    }
}

/// Deferred re-indexes record their catch-up rows in save order, as Node's
/// in-order timers do; the catch-up embeds in that order and a semantic
/// search tie follows it (item 0b02b7f4: Lesson one / Session learning
/// swapped). The first note's re-index is held on a row lock of its earlier
/// chunk: before the fix the second note's ran past it and was recorded first.
#[tokio::test]
async fn deferred_note_reindexes_record_catch_up_rows_in_save_order() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("order-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer order-alice")];
    let mut ids = Vec::new();
    for title in ["Lesson one", "Session learning"] {
        let (status, reply, kind) = w
            .call_json(
                "POST",
                "/api/notes",
                &alice,
                &json!({"title": title, "body": title}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{reply}");
        assert_eq!(reply["indexQueued"], true);
        ids.push(reply["note"]["id"].as_str().unwrap().to_owned());
    }
    w.exec(&format!(
        "INSERT INTO embeddings (source_id, content, model, purpose, user_id, embedding, content_sha256, embedding_version)
         VALUES ('note:{}', 'old', 'qa', 'note', '{ALICE}', '[1,0,0]', md5('old'), 'qa-v1')",
        ids[0]
    ))
    .await;
    let mut hold = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM embeddings WHERE source_id = $1 FOR UPDATE")
        .bind(format!("note:{}", ids[0]))
        .execute(&mut *hold)
        .await
        .unwrap();
    // Superseding the second timer must release its old queue slot without
    // letting the new timer overtake the blocked first note. A rejected save
    // must leave that latest valid timer intact.
    let (status, reply, kind) = w
        .call_json(
            "POST",
            "/api/notes",
            &alice,
            &json!({"id": ids[1], "title": "Session learning", "body": "latest revision"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{reply}");
    assert_eq!(reply["indexQueued"], true);
    let (status, _, kind) = w
        .call_json(
            "POST",
            "/api/notes",
            &alice,
            &json!({"id": ids[1], "title": "Session learning", "body": "rejected revision", "ifSha256": "0".repeat(64)}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::CONFLICT, None));
    // Both timers have fired; the first re-index waits on the lock.
    tokio::time::sleep(Duration::from_millis(6_500)).await;
    let count = || w.scalar("SELECT count(*)::text FROM index_backlog");
    assert_eq!(
        count().await.as_deref(),
        Some("0"),
        "second overtook the first"
    );
    hold.commit().await.unwrap();
    // Hang guard only; 15 s expired under full-workspace load (b7d90047).
    let deadline = Instant::now() + Duration::from_mins(3);
    while count().await.as_deref() != Some("2") {
        assert!(Instant::now() < deadline, "catch-up rows not recorded");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let order = w
        .scalar("SELECT string_agg(source_id, ',' ORDER BY created_at) FROM index_backlog")
        .await;
    assert_eq!(order, Some(ids.join(",")));
    let body: String = sqlx::query_scalar("SELECT body FROM notes WHERE id = $1::uuid")
        .bind(&ids[1])
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(body, "latest revision");
}

/// The native notes reads and pin follow the personal workspace rule (own
/// workspace plus user-level rows, never another workspace's or user's), the
/// space-only routes answer 404 in the personal scope, personal writes are
/// native, and every request acting in a space is handed to Node.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, one ordered scenario
async fn notes_group_reads_personal_scope_and_hands_spaces_to_node() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    let note = |id: &str, user: &str, ws: &str, slug: &str, tags: &str, extra: &str| {
        format!(
            "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, tags{c}) VALUES
             ('{id}', '{user}', {ws}, '{slug}', '{slug}', 'Body of {slug}', 'x', '{tags}'{v});",
            c = if extra.is_empty() { "" } else { ", frontmatter" },
            v = if extra.is_empty() { String::new() } else { format!(", '{extra}'") },
        )
    };
    let ids = [
        "c1c1c1c1-c1c1-41c1-81c1-c1c1c1c1c1c1",
        "c2c2c2c2-c2c2-42c2-82c2-c2c2c2c2c2c2",
        "c3c3c3c3-c3c3-43c3-83c3-c3c3c3c3c3c3",
        "c4c4c4c4-c4c4-44c4-84c4-c4c4c4c4c4c4",
        "c5c5c5c5-c5c5-45c5-85c5-c5c5c5c5c5c5",
    ];
    w.exec(&[
        note(ids[0], ALICE, &format!("'{WS_A}'"), "own", "{a,Zeta}", r#"{"movedFrom": ["old", 1, ""]}"#),
        note(ids[1], ALICE, "NULL", "user-level", "{a,beta}", ""),
        note(ids[2], ALICE, &format!("'{WS_A2}'"), "side", "{side}", ""),
        note(ids[3], BOB, "NULL", "bobs", "{b}", ""),
        note(ids[4], ALICE, &format!("'{SPACE}'"), "space", "{s}", ""),
        format!("UPDATE notes SET note_kind = 'daily' WHERE id = '{}'; UPDATE notes SET slug = 'daily/2026-03-04' WHERE id = '{}';", ids[1], ids[1]),
    ]
    .concat())
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let slugs = |v: &Value| -> Vec<String> {
        v["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["slug"].as_str().unwrap().to_owned())
            .collect()
    };

    let (status, body, kind, _) = w.call("GET", "/api/notes", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    let mut got = slugs(&body);
    got.sort();
    assert_eq!(got, ["daily/2026-03-04", "own"]);
    assert_eq!(body["total"], 2);
    let (_, body, _, _) = w
        .call(
            "GET",
            "/api/notes",
            &[alice[0], ("x-octipus-workspace", WS_A2)],
        )
        .await;
    let mut got = slugs(&body);
    got.sort();
    assert_eq!(got, ["daily/2026-03-04", "side"]);
    let (_, body, _, _) = w.call("GET", "/api/notes?q=own&preview=true", &alice).await;
    assert_eq!(slugs(&body), ["own"]);
    assert_eq!(body["notes"][0]["preview"], "Body of own");
    assert!(body["notes"][0].get("body").is_none());
    let (status, _, _, _) = w.call("GET", "/api/notes?archived=no", &alice).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (_, body, _, _) = w.call("GET", "/api/notes/index", &alice).await;
    let own = body["notes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["slug"] == "own")
        .unwrap();
    assert_eq!(own["movedFrom"], json!(["old"]));
    let (_, body, _, _) = w.call("GET", "/api/notes/tags", &alice).await;
    assert_eq!(
        body["tags"],
        json!([{"tag": "a", "count": 2}, {"tag": "beta", "count": 1}, {"tag": "Zeta", "count": 1}])
    );
    let (_, body, _, _) = w
        .call("GET", "/api/notes/daily?date=2026-03-04", &alice)
        .await;
    assert_eq!(body["note"]["id"], ids[1]);
    let (status, body, _, _) = w
        .call("GET", "/api/notes/daily?date=2026-02-30", &alice)
        .await;
    assert_eq!(
        (status, &body["error"]),
        (
            StatusCode::BAD_REQUEST,
            &json!("Invalid date for daily note: 2026-02-30")
        )
    );
    let (status, body, _) = w
        .call_json(
            "POST",
            "/api/notes/query",
            &alice,
            &json!({"sort": "title", "order": "asc", "limit": 1}),
        )
        .await;
    assert_eq!(
        (status, slugs(&body)),
        // Titles stay as inserted: `own` before `user-level`.
        (StatusCode::OK, vec!["own".to_owned()])
    );
    let (status, _, _) = w
        .call_json("POST", "/api/notes/query", &alice, &json!({"limit": 1.5}))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    for path in [
        "/api/notes/proposals",
        &format!("/api/notes/{}/revisions", ids[0]),
    ] {
        let (status, body, kind, _) = w.call("GET", path, &alice).await;
        assert_eq!(
            (status, kind, body),
            (StatusCode::NOT_FOUND, None, json!({"error": "Not found"}))
        );
    }

    let (status, body, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/notes/{}/pin", ids[1]),
            &alice,
            &json!({"pinned": true}),
        )
        .await;
    assert_eq!(
        (status, kind, body),
        (StatusCode::OK, None, json!({"id": ids[1], "pinned": true}))
    );
    for id in [ids[2], ids[3], ids[4]] {
        let (status, _, _) = w
            .call_json(
                "PATCH",
                &format!("/api/notes/{id}/pin"),
                &alice,
                &json!({"pinned": true}),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
    }
    let (status, body, _, _) = w
        .call("GET", "/api/notes", &[("authorization", "Bearer tok-bob")])
        .await;
    assert_eq!(
        (status, slugs(&body)),
        (StatusCode::OK, vec!["bobs".to_owned()])
    );

    // Node's: the space scope, writes, the note read, escaped paths, other bodies.
    let space = [alice[0], ("x-octipus-workspace", SPACE)];
    let (_, _, kind, _) = w.call("GET", "/api/notes", &space).await;
    assert_eq!(kind, Some(RouteKind::Proxied));
    // Personal writes and the note read are native, to-do markers, capture days and credential
    // templates too.
    let (status, body, kind) = w
        .call_json(
            "POST",
            "/api/notes",
            &alice,
            &json!({"title": "x", "body": "see [[own]] #t"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(body["created"], true);
    assert_eq!(body["indexQueued"], true);
    assert_eq!(body["links"], json!({"added": 2, "removed": 0}));
    for (body, want) in [
        (
            json!({"title": "y", "body": "- [ ] a ^todo-abcdef12"}),
            StatusCode::OK,
        ),
        (
            json!({"title": "{{ secret:k }}"}),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let (status, _, kind) = w.call_json("POST", "/api/notes", &alice, &body).await;
        assert_eq!((status, kind), (want, None), "{body}");
    }
    for (body, want) in [
        (
            json!({"text": "x", "date": "2026-03-04T10:00:00Z"}),
            StatusCode::OK,
        ),
        (json!({"text": "- [x] ^todo-abcdef12"}), StatusCode::OK),
    ] {
        let (status, _, kind) = w
            .call_json("POST", "/api/notes/capture", &alice, &body)
            .await;
        assert_eq!((status, kind), (want, None), "{body}");
    }
    for path in [
        format!("/api/notes/{}", ids[0]),
        format!("/api/notes/{}/suggestions", ids[0]),
    ] {
        let (status, _, kind, _) = w.call("GET", &path, &alice).await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{path}");
    }
    let (_, body, _, _) = w
        .call("GET", &format!("/api/notes/{}", ids[0]), &alice)
        .await;
    assert_eq!(body["backlinks"][0]["endpoint"]["slug"], "x", "{body}");
    assert_eq!(body["backlinks"][0]["endpoint"]["resolved"], true);
    assert_eq!(body["linkedTasks"], json!([]));
    let (_, _, kind, _) = w.call("GET", "/api/notes/a%2Fb/revisions", &alice).await;
    assert_eq!(kind, Some(RouteKind::Proxied));
    // A note owed to-do ticks (an embedding model configured or not: the
    // heal's save re-indexes natively since the C5 transfer, 29c7ff8e).
    w.exec(&format!(
        "UPDATE notes SET body = '- [ ] t ^todo-abcdef12', body_sha256 = encode(sha256('- [ ] t ^todo-abcdef12'::bytea), 'hex') WHERE id = '{n}';
         INSERT INTO tasks (id, user_id, workspace_id, title) VALUES ('c6c6c6c6-c6c6-46c6-86c6-c6c6c6c6c6c6', '{ALICE}', '{WS_A}', 't');
         INSERT INTO task_note_links (task_id, note_id, anchor, pending_checked, created_by)
           VALUES ('c6c6c6c6-c6c6-46c6-86c6-c6c6c6c6c6c6', '{n}', 'abcdef12', true, '{ALICE}');
         INSERT INTO model_config (name, provider, model_id, topics, is_enabled)
           VALUES ('emb', 'openai', 'e', ARRAY['embedding'], true);",
        n = ids[0]
    ))
    .await;
    let (_, _, kind, _) = w.call("GET", "/api/notes/not-a-uuid", &alice).await;
    assert_eq!(kind, None);
    // The read is native and makes the owed tick first (`healNoteLines`):
    // the line is ticked and nothing is owed any more.
    w.exec("DELETE FROM model_config WHERE name = 'emb'").await;
    // A reader the note is not found for (another user, another workspace
    // of its owner) gets a 404 and leaves line and owed tick alone.
    for headers in [
        vec![("authorization", "Bearer tok-bob")],
        vec![alice[0], ("x-octipus-workspace", WS_A2)],
    ] {
        let (status, _, kind, _) = w
            .call("GET", &format!("/api/notes/{}", ids[0]), &headers)
            .await;
        assert_eq!((status, kind), (StatusCode::NOT_FOUND, None), "{headers:?}");
        let state: (String, Option<bool>) = sqlx::query_as(
            "SELECT n.body, l.pending_checked FROM notes n JOIN task_note_links l ON l.note_id = n.id WHERE n.id = $1::uuid",
        )
        .bind(ids[0])
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(
            state,
            ("- [ ] t ^todo-abcdef12".to_owned(), Some(true)),
            "{headers:?}"
        );
    }
    let (status, body, kind, _) = w
        .call("GET", &format!("/api/notes/{}", ids[0]), &alice)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body["body"], "- [x] t ^todo-abcdef12", "{body}");
    let owed: Option<bool> = sqlx::query_scalar(
        "SELECT pending_checked FROM task_note_links WHERE task_id = 'c6c6c6c6-c6c6-46c6-86c6-c6c6c6c6c6c6'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(owed, None);
    // Heal owes both directions. Missing, fenced and already-correct lines
    // clear the debt too; a second read must leave body and sha untouched.
    for (before, checked, expected) in [
        ("- [x] t ^todo-abcdef12", false, "- [ ] t ^todo-abcdef12"),
        ("- [x] t ^todo-abcdef12", true, "- [x] t ^todo-abcdef12"),
        ("- [ ] no marker", true, "- [ ] no marker"),
        (
            "```\n- [ ] example ^todo-abcdef12\n```",
            true,
            "```\n- [ ] example ^todo-abcdef12\n```",
        ),
    ] {
        sqlx::query("UPDATE notes SET body = $1, body_sha256 = encode(sha256($1::bytea), 'hex') WHERE id = $2::uuid")
            .bind(before).bind(ids[0]).execute(&w.pool).await.unwrap();
        sqlx::query("UPDATE task_note_links SET pending_checked = $1 WHERE note_id = $2::uuid")
            .bind(checked)
            .bind(ids[0])
            .execute(&w.pool)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        for _ in 0..2 {
            let (status, body, kind, _) = w
                .call("GET", &format!("/api/notes/{}", ids[0]), &alice)
                .await;
            assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
            assert_eq!(body["body"], expected, "{before}");
            let state: (String, bool, Option<bool>) = sqlx::query_as(
                "SELECT n.body, n.body_sha256 = encode(sha256(n.body::bytea), 'hex'), l.pending_checked FROM notes n JOIN task_note_links l ON l.note_id = n.id WHERE n.id = $1::uuid",
            )
            .bind(ids[0]).fetch_one(&w.pool).await.unwrap();
            assert_eq!(state, (expected.to_owned(), true, None));
        }
        eprintln!(
            "native owed-tick heal plus repeat read: {:?}",
            started.elapsed()
        );
    }
    // Node's 36-character guard reads a compact uuid without healing it.
    w.exec(&format!(
        "UPDATE notes SET body = '- [ ] t ^todo-abcdef12' WHERE id = '{n}';
         UPDATE task_note_links SET pending_checked = true WHERE note_id = '{n}';",
        n = ids[0]
    ))
    .await;
    let compact = ids[0].replace('-', "");
    let (status, body, kind, _) = w
        .call("GET", &format!("/api/notes/{compact}"), &alice)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body["body"], "- [ ] t ^todo-abcdef12");
    let owed: Option<bool> =
        sqlx::query_scalar("SELECT pending_checked FROM task_note_links WHERE note_id = $1::uuid")
            .bind(ids[0])
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(owed, Some(true));
    let (_, body, _, _) = w
        .call("GET", &format!("/api/notes/{}", ids[0]), &alice)
        .await;
    assert_eq!(body["body"], "- [x] t ^todo-abcdef12");
    // With an embedding model, indexing writes and suggestions stay native
    // (C5 transfer 29c7ff8e; agent_tools covers the embedding itself).
    w.exec(
        "INSERT INTO model_config (name, provider, model_id, topics, is_enabled)
         VALUES ('emb', 'openai', 'e', ARRAY['embedding'], true)",
    )
    .await;
    let (status, _, kind) = w
        .call_json("POST", "/api/notes", &alice, &json!({"title": "z"}))
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let (status, body, kind, _) = w
        .call("GET", &format!("/api/notes/{}/suggestions", ids[0]), &alice)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    let (status, _, kind, _) = w
        .call("POST", &format!("/api/notes/{}/restore", ids[0]), &alice)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    w.exec("DELETE FROM model_config WHERE name = 'emb'").await;
    let (_, _, kind, _) = w.call("GET", "/api/notes?q=%ZZ", &alice).await;
    assert_eq!(kind, Some(RouteKind::Proxied));
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one isolated database, ordered boundary checks
async fn notes_validation_archive_and_delegation_boundaries() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let id = "c1c1c1c1-c1c1-41c1-81c1-c1c1c1c1c1c1";
    w.exec(&format!(
        "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, tags)
         VALUES ('{id}', '{ALICE}', '{WS_A}', 'daily/2026-03-04', 'Boundary', 'Body', 'x', '{{boundary}}');"
    )).await;

    // Length uses JS UTF-16 units, not Rust bytes or Unicode scalars.
    for (word, count, expected) in [
        ("a", 200, StatusCode::OK),
        ("a", 201, StatusCode::UNPROCESSABLE_ENTITY),
        ("%F0%9F%98%80", 100, StatusCode::OK),
        ("%F0%9F%98%80", 101, StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let path = format!("/api/notes?q={}", word.repeat(count));
        let (status, _, kind, _) = w.call("GET", &path, &alice).await;
        assert_eq!((status, kind), (expected, None), "{path}");
    }
    let (status, _, _, _) = w.call("GET", "/api/notes?archived=bad", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for body in [
        json!(null),
        json!([]),
        json!({"limit": "1"}),
        json!({"frontmatter": []}),
    ] {
        let (status, _, kind) = w.call_json("POST", "/api/notes/query", &alice, &body).await;
        assert_eq!(
            (status, kind),
            (StatusCode::UNPROCESSABLE_ENTITY, None),
            "{body}"
        );
    }
    let (_, _, kind, _) = w.call("POST", "/api/notes/query", &alice).await;
    assert_eq!(kind, Some(RouteKind::Proxied));

    // Refused pin writes must preserve every note column, including updated_at.
    let snapshot_sql = "SELECT jsonb_agg(to_jsonb(n) ORDER BY id)::text FROM notes n";
    let before = w.scalar(snapshot_sql).await;
    for body in [json!({}), json!({"pinned": 1}), json!({"pinned": null})] {
        let (status, _, kind) = w
            .call_json("PATCH", &format!("/api/notes/{id}/pin"), &alice, &body)
            .await;
        assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
    }
    let denied = [
        ("authorization", "Bearer tok-bob"),
        ("x-octipus-workspace", SPACE),
    ];
    let (status, body, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/notes/{id}/pin"),
            &denied,
            &json!({"pinned": true}),
        )
        .await;
    assert_eq!(
        (status, body, kind),
        (
            StatusCode::NOT_FOUND,
            json!({"error": "Space not found", "code": "workspace_denied"}),
            None
        )
    );
    assert_eq!(w.scalar(snapshot_sql).await, before);

    // Every registered notes route delegates when workspace resolution finds a space.
    let space = [alice[0], ("x-octipus-workspace", SPACE)];
    for route in native_route_table()
        .into_iter()
        .filter(|r| r.group == Some("notes"))
    {
        let path = route.path.replace("{id}", id).replace("{revisionId}", id);
        let body = if route.method == "PATCH" {
            json!({"pinned": true})
        } else {
            json!({})
        };
        let (_, _, kind) = w.call_json(route.method, &path, &space, &body).await;
        assert_eq!(kind, Some(RouteKind::Proxied), "{} {path}", route.method);
    }
    assert_eq!(w.scalar(snapshot_sql).await, before);

    // Archive affects all active-only reads; daily lookup remains read-only.
    w.exec(&format!(
        "UPDATE notes SET archived_at = '2026-03-05T00:00:00Z' WHERE id = '{id}'"
    ))
    .await;
    for path in ["/api/notes", "/api/notes/index", "/api/notes/tags"] {
        let (status, body, kind, _) = w.call("GET", path, &alice).await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        let key = if path.ends_with("/tags") {
            "tags"
        } else {
            "notes"
        };
        assert_eq!(body[key], json!([]), "{path}");
    }
    let (status, body, _) = w
        .call_json("POST", "/api/notes/query", &alice, &json!({}))
        .await;
    assert_eq!((status, body["total"].clone()), (StatusCode::OK, json!(0)));
    for path in [
        "/api/notes?archived=only",
        "/api/notes?includeArchived=true",
    ] {
        let (_, body, _, _) = w.call("GET", path, &alice).await;
        assert_eq!(body["notes"][0]["id"], id);
        assert_eq!(body["total"], 1);
    }
    let before = w.scalar(snapshot_sql).await;
    for (day, found) in [("2026-03-04", true), ("2026-03-06", false)] {
        let (status, body, kind, _) = w
            .call("GET", &format!("/api/notes/daily?date={day}"), &alice)
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(!body["note"].is_null(), found);
    }
    assert_eq!(w.scalar(snapshot_sql).await, before);
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // isolated database, ordered note lifecycle
async fn notes_write_conflicts_lifecycle_and_owner_isolation() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("notes-write-alice", ALICE, 3_600_000, 0).await;
    w.session("notes-write-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer notes-write-alice")];
    let bob = [("authorization", "Bearer notes-write-bob")];
    let input = json!({"title": "QA lifecycle", "slug": "qa-lifecycle", "body": "Original #qa"});
    let (status, body, kind) = w.call_json("POST", "/api/notes", &alice, &input).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    let id = w
        .scalar("SELECT id::text FROM notes WHERE slug = 'qa-lifecycle'")
        .await
        .unwrap();
    let path = format!("/api/notes/{id}");
    let snapshot = "SELECT to_jsonb(n)::text FROM notes n WHERE slug = 'qa-lifecycle'";
    let before = w.scalar(snapshot).await;

    // Both optimistic-concurrency refusals preserve the entire stored row.
    for rejected in [
        json!({"title": "Changed", "slug": "qa-lifecycle", "body": "Lost", "createOnly": true}),
        json!({"id": id, "title": "Changed", "body": "Lost", "ifSha256": "0".repeat(64)}),
    ] {
        let (status, _, kind) = w.call_json("POST", "/api/notes", &alice, &rejected).await;
        assert_eq!((status, kind), (StatusCode::CONFLICT, None));
        assert_eq!(w.scalar(snapshot).await, before);
    }
    // Invalid inputs and cross-owner mutations cannot alter Alice's note.
    for invalid in [
        json!({}),
        json!({"title": 1}),
        json!({"title": "x", "tags": [1]}),
    ] {
        let (status, _, kind) = w.call_json("POST", "/api/notes", &alice, &invalid).await;
        assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
    }
    for (method, endpoint, payload) in [
        ("POST", format!("{path}/move"), json!({"slug": "stolen"})),
        ("POST", format!("{path}/restore"), json!({})),
        ("DELETE", path.clone(), json!({})),
    ] {
        let (status, _, kind) = w.call_json(method, &endpoint, &bob, &payload).await;
        assert_eq!((status, kind), (StatusCode::NOT_FOUND, None), "{endpoint}");
        assert_eq!(w.scalar(snapshot).await, before);
    }

    let sha = w
        .scalar("SELECT body_sha256 FROM notes WHERE slug = 'qa-lifecycle'")
        .await;
    let (status, _, kind) = w
        .call_json(
            "POST",
            "/api/notes",
            &alice,
            &json!({"id": id, "title": "QA lifecycle", "body": "Updated #qa", "ifSha256": sha}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(
        w.scalar("SELECT body FROM notes WHERE slug = 'qa-lifecycle'")
            .await
            .unwrap(),
        "Updated #qa"
    );

    for slug in [String::new(), "a".repeat(301)] {
        let (status, _, kind) = w
            .call_json(
                "POST",
                &format!("{path}/move"),
                &alice,
                &json!({"slug": slug}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
    }
    let (status, _, kind) = w
        .call_json(
            "POST",
            &format!("{path}/move"),
            &alice,
            &json!({"slug": "qa-renamed"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(
        w.scalar("SELECT frontmatter->'movedFrom'->>0 FROM notes WHERE slug = 'qa-renamed'")
            .await
            .unwrap(),
        "qa-lifecycle"
    );

    let (status, _, kind, _) = w.call("DELETE", &path, &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(
        w.scalar("SELECT (archived_at IS NOT NULL)::text FROM notes WHERE slug = 'qa-renamed'")
            .await
            .unwrap(),
        "true"
    );
    let (status, _, kind) = w
        .call_json("POST", &format!("{path}/restore"), &alice, &json!({}))
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(
        w.scalar("SELECT (archived_at IS NULL)::text FROM notes WHERE slug = 'qa-renamed'")
            .await
            .unwrap(),
        "true"
    );

    // Fixed workload reports latency without a flaky wall-clock threshold.
    let started = Instant::now();
    for _ in 0..16 {
        let (status, body, kind, _) = w.call("GET", &path, &alice).await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(body["body"], "Updated #qa");
    }
    eprintln!(
        "notes read benchmark: 16 authenticated DB-backed requests in {:?}",
        started.elapsed()
    );
    let (status, _, kind, _) = w.call("DELETE", &format!("{path}?hard=true"), &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let (status, _, kind, _) = w.call("GET", &path, &alice).await;
    assert_eq!((status, kind), (StatusCode::NOT_FOUND, None));
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM notes WHERE slug = 'qa-renamed'")
            .await
            .unwrap(),
        "0"
    );
}

#[tokio::test]
async fn notes_hard_delete_preserves_incoming_refs_and_rebinds_recreated_slug() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("notes-links-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer notes-links-alice")];
    for (slug, body) in [
        ("qa-target", "[[qa-source]]"),
        ("qa-source", "[[qa-target]] #retained"),
    ] {
        let (status, reply, kind) = w
            .call_json(
                "POST",
                "/api/notes",
                &alice,
                &json!({"title": slug, "slug": slug, "body": body}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{reply}");
    }
    let target = w
        .scalar("SELECT id::text FROM notes WHERE slug = 'qa-target'")
        .await
        .unwrap();
    let incoming = "SELECT to_jsonb(k)::text FROM knowledge_links k
        WHERE to_ref = 'qa-target' AND origin = 'wikilink'";
    let edge: Value = serde_json::from_str(&w.scalar(incoming).await.unwrap()).unwrap();
    assert_eq!(edge["to_id"], target);
    let path = format!("/api/notes/{target}?hard=true");
    let (status, reply, kind, _) = w.call("DELETE", &path, &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(reply, json!({"deleted": true, "hard": true}));
    let ghost: Value = serde_json::from_str(&w.scalar(incoming).await.unwrap()).unwrap();
    assert_eq!(ghost["id"], edge["id"]);
    assert_eq!(ghost["to_ref"], "qa-target");
    assert!(ghost["to_id"].is_null());
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM knowledge_links WHERE from_id = '{target}'"
        ))
        .await
        .unwrap(),
        "0"
    );
    let snapshot = w.scalar(incoming).await;
    let (status, _, kind, _) = w.call("DELETE", &path, &alice).await;
    assert_eq!((status, kind), (StatusCode::NOT_FOUND, None));
    assert_eq!(w.scalar(incoming).await, snapshot);

    let (status, reply, kind) = w
        .call_json(
            "POST",
            "/api/notes",
            &alice,
            &json!({"title": "Recreated", "slug": "qa-target", "body": "Replacement"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{reply}");
    let replacement = w
        .scalar("SELECT id::text FROM notes WHERE slug = 'qa-target'")
        .await
        .unwrap();
    assert_ne!(replacement, target);
    let rebound: Value = serde_json::from_str(&w.scalar(incoming).await.unwrap()).unwrap();
    assert_eq!(rebound["id"], edge["id"]);
    assert_eq!(rebound["to_id"], replacement);
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM knowledge_links WHERE link_type = 'tagged'")
            .await
            .unwrap(),
        "1"
    );
}

#[tokio::test]
async fn notes_daily_leap_day_capture_and_archived_restore() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("notes-daily-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer notes-daily-alice")];
    for endpoint in ["/api/notes/daily", "/api/notes/capture"] {
        let (status, _, kind) = w
            .call_json(
                "POST",
                endpoint,
                &alice,
                &json!({"date": "2025-02-29", "text": "invalid day"}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));
    }
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM notes").await.unwrap(),
        "0"
    );
    let day = json!({"date": "2024-02-29"});
    let (status, _, kind) = w.call_json("POST", "/api/notes/daily", &alice, &day).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let id = w
        .scalar("SELECT id::text FROM notes WHERE slug = 'daily/2024-02-29'")
        .await
        .unwrap();
    let (status, _, kind) = w
        .call_json(
            "POST",
            "/api/notes/capture",
            &alice,
            &json!({"date": "2024-02-29", "text": "Captured once"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let body = w
        .scalar("SELECT body FROM notes WHERE slug = 'daily/2024-02-29'")
        .await
        .unwrap();
    assert_eq!(body.matches("Captured once").count(), 1);
    let (status, _, kind, _) = w.call("DELETE", &format!("/api/notes/{id}"), &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let snapshot = "SELECT to_jsonb(n)::text FROM notes n WHERE slug = 'daily/2024-02-29'";
    let before = w.scalar(snapshot).await;
    for endpoint in ["/api/notes/daily", "/api/notes/capture"] {
        let (status, _, kind) = w
            .call_json(
                "POST",
                endpoint,
                &alice,
                &json!({"date": "2024-02-29", "text": "Must not append"}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::CONFLICT, None));
        assert_eq!(w.scalar(snapshot).await, before);
    }
    let (status, _, kind) = w
        .call_json(
            "POST",
            "/api/notes/daily",
            &alice,
            &json!({"date": "2024-02-29", "restore": true}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(
        w.scalar("SELECT id::text FROM notes WHERE slug = 'daily/2024-02-29'")
            .await
            .unwrap(),
        id
    );
    assert_eq!(
        w.scalar("SELECT body FROM notes WHERE slug = 'daily/2024-02-29'")
            .await
            .unwrap(),
        body
    );
    assert_eq!(
        w.scalar("SELECT (archived_at IS NULL)::text FROM notes WHERE slug = 'daily/2024-02-29'")
            .await
            .unwrap(),
        "true"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, one ordered scenario
async fn tasks_reads_and_recurring_tasks_native_writes_stay_with_node() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    let t = [
        "e1e1e1e1-e1e1-41e1-81e1-e1e1e1e1e1e1",
        "e2e2e2e2-e2e2-42e2-82e2-e2e2e2e2e2e2",
        "e3e3e3e3-e3e3-43e3-83e3-e3e3e3e3e3e3",
        "e4e4e4e4-e4e4-44e4-84e4-e4e4e4e4e4e4",
        "e5e5e5e5-e5e5-45e5-85e5-e5e5e5e5e5e5",
        "e6e6e6e6-e6e6-46e6-86e6-e6e6e6e6e6e6",
    ];
    let hook = "f1f1f1f1-f1f1-41f1-81f1-f1f1f1f1f1f1";
    w.exec(&format!(
        "INSERT INTO tasks (id, user_id, workspace_id, title, status, category, priority, created_at, updated_at, checked_out_by, checked_out_at) VALUES
           ('{}', '{ALICE}', '{WS_A}', 'open low', 'open', 'zeta', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL, NULL),
           ('{}', '{ALICE}', NULL, 'in progress', 'in_progress', 'Äpfel', 2, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', 'agent', '2026-01-02T00:00:00.123456Z'),
           ('{}', '{ALICE}', '{WS_A}', 'done', 'done', NULL, 0, '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z', NULL, NULL),
           ('{}', '{ALICE}', '{WS_A2}', 'side', 'open', 'side', 0, '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z', NULL, NULL),
           ('{}', '{BOB}', NULL, 'bobs', 'open', 'b', 0, '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z', NULL, NULL),
           ('{}', '{ALICE}', '{SPACE}', 'space', 'open', 's', 0, '2026-01-06T00:00:00Z', '2026-01-06T00:00:00Z', NULL, NULL);
         INSERT INTO task_user_state (task_id, user_id, important, my_day_on, sort_order) VALUES ('{}', '{ALICE}', true, '2026-01-01', 7);
         INSERT INTO task_comments (task_id, user_id, author_kind, author_ref, body) VALUES ('{}', '{ALICE}', 'user', '{ALICE}', 'hi');
         INSERT INTO task_lists (user_id, workspace_id, name) VALUES ('{ALICE}', '{WS_A}', 'apples'), ('{ALICE}', '{WS_A}', 'ZETA');
         INSERT INTO hooks (id, user_id, name, trigger, trigger_config, action, action_config) VALUES
           ('{hook}', '{ALICE}', 'daily', 'schedule', '{{\"cronExpression\": \"0 9 * * *\", \"timezone\": \"Europe/Berlin\", \"watchState\": {{\"k\": 1}}}}', 'spawn_agent', '{{}}');",
        t[0], t[1], t[2], t[3], t[4], t[5], t[0], t[0]
    ))
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let titles = |v: &Value| -> Vec<String> {
        v["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["title"].as_str().unwrap().to_owned())
            .collect()
    };

    let (status, body, kind, _) = w.call("GET", "/api/tasks", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(titles(&body), ["in progress", "open low", "done"]);
    assert_eq!(
        body["done"],
        json!({"total": 1, "offset": 0, "limit": 50, "hasMore": false})
    );
    let first = &body["tasks"][1];
    assert_eq!(
        (&first["important"], &first["myDayOn"], &first["sortOrder"]),
        (&json!(true), &json!("2026-01-01"), &json!(7))
    );
    // The lease ends 30 minutes after the millisecond the driver read.
    assert_eq!(
        body["tasks"][0]["leaseExpiresAt"],
        "2026-01-02T00:30:00.123Z"
    );
    let (_, body, _, _) = w
        .call("GET", "/api/tasks?status=open&limit=1&offset=0", &alice)
        .await;
    assert_eq!(
        body["page"],
        json!({"total": 1, "offset": 0, "limit": 1, "hasMore": false})
    );
    let (status, _, _, _) = w.call("GET", "/api/tasks?status=bogus", &alice).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, body, _, _) = w.call("GET", "/api/tasks?category=none", &alice).await;
    assert_eq!(titles(&body), ["done"]);
    let (_, body, _, _) = w.call("GET", "/api/tasks/lists", &alice).await;
    assert_eq!(
        body["lists"],
        json!([
            {"name": "Äpfel", "open": 1}, {"name": "apples", "open": 0}, {"name": "zeta", "open": 1}
        ])
    );
    let (status, body, kind, _) = w.call("GET", &format!("/api/tasks/{}", t[4]), &alice).await;
    assert_eq!(
        (status, kind, body),
        (
            StatusCode::NOT_FOUND,
            None,
            json!({"error": "Task not found"})
        )
    );
    for id in [t[3], t[5], "nope"] {
        let (status, _, _, _) = w.call("GET", &format!("/api/tasks/{id}"), &alice).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
    }
    let (_, body, _, _) = w
        .call(
            "GET",
            &format!("/api/tasks/{}", t[0].to_uppercase()),
            &alice,
        )
        .await;
    assert_eq!(
        (&body["title"], &body["linkedNotes"]),
        (&json!("open low"), &json!([]))
    );
    let (_, body, _, _) = w
        .call("GET", &format!("/api/tasks/{}/comments", t[0]), &alice)
        .await;
    assert_eq!(
        (&body["comments"][0]["body"], &body["truncated"]),
        (&json!("hi"), &json!(false))
    );
    let (_, body, _, _) = w
        .call("GET", "/api/tasks", &[("authorization", "Bearer tok-bob")])
        .await;
    assert_eq!(titles(&body), ["bobs"]);
    let (status, body, kind, _) = w.call("GET", "/api/me/work", &alice).await;
    assert_eq!(
        (status, kind, body),
        (StatusCode::OK, None, json!({"groups": []}))
    );

    // Task writes stay Node's without the dark switch; reads are native.
    let (_, _, kind) = w
        .call_json("POST", "/api/tasks", &alice, &json!({"title": "x"}))
        .await;
    assert_eq!(kind, Some(RouteKind::Proxied));
    // Product gap: GET role-agents is mounted only with the dark switch, so
    // here `/api/tasks/{id}` answers 404 where Node lists the roles.
    let (_, _, kind, _) = w.call("GET", "/api/tasks/role-agents", &alice).await;
    assert_ne!(kind, Some(RouteKind::Proxied));
    // A repeated key keeps the last value (`Object.fromEntries`).
    let (status, body, kind, _) = w
        .call("GET", "/api/tasks?status=open&status=done", &alice)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    let tasks = body["tasks"].as_array().unwrap();
    assert!(
        !tasks.is_empty() && tasks.iter().all(|t| t["status"] == "done"),
        "{body}"
    );
    // An escaped slash is canonical: `a/b` is no uuid, so not found.
    let (status, body, kind, _) = w.call("GET", "/api/tasks/a%2Fb", &alice).await;
    assert_eq!(
        (status, body, kind),
        (
            StatusCode::NOT_FOUND,
            json!({"error": "Task not found"}),
            None
        )
    );
    // My Day, the next-action view and a reported zone are native (item 2-g4b).
    for path in [
        "/api/tasks/my-day",
        "/api/tasks?view=next",
        "/api/tasks?tz=UTC",
        "/api/tasks?due=today",
    ] {
        let (status, _, kind, _) = w.call("GET", path, &alice).await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{path}");
    }
    let (s, b, kind, _) = w
        .call(
            "GET",
            "/api/tasks",
            &[alice[0], ("x-octipus-workspace", SPACE)],
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{b}");
    assert!(
        b["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["workspaceId"] == SPACE),
        "{b}"
    );

    // Recurring tasks: native CRUD, delivery-target check and bad-cron failure.
    let (status, body, kind, _) = w.call("GET", "/api/recurring-tasks", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(
        (
            &body["tasks"][0]["cronExpression"],
            &body["tasks"][0]["status"]
        ),
        (&json!("0 9 * * *"), &json!("active"))
    );
    let (status, body, kind) = w.call_json("POST", "/api/recurring-tasks", &alice,
        &json!({"name": "q", "cronExpression": "*/15 * * * *", "actionType": "other", "actionConfig": {"prompt": "p"}})).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(
        (&body["task"]["actionType"], &body["task"]["timezone"]),
        (&json!("spawn_agent"), &json!("UTC"))
    );
    assert!(
        body["task"]["nextRunAt"]
            .as_str()
            .unwrap()
            .ends_with(":00.000Z")
    );
    let (s, b, kind) = w.call_json("POST", "/api/recurring-tasks", &alice,
        &json!({"name": "n", "cronExpression": "0 8 * * *", "actionType": "spawn_agent", "actionConfig": {"notifyChannels": ["telegram:1"]}})).await;
    assert_eq!(
        (s, kind, b),
        (
            StatusCode::BAD_REQUEST,
            None,
            json!({"error": "telegram:1 is not linked to you and not an approved shared destination; ask an admin to add it under Admin → Notification destinations"})
        )
    );
    let (s, b, kind) = w.call_json("POST", "/api/recurring-tasks", &alice,
        &json!({"name": "n", "cronExpression": "0 8 * * *", "actionType": "spawn_agent", "actionConfig": null})).await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{b}");
    assert_eq!(b["task"]["actionConfig"], Value::Null);
    let (s, b, kind) = w.call_json("POST", "/api/recurring-tasks", &alice,
        &json!({"name": "n", "cronExpression": "*/0 * * * *", "actionType": "spawn_agent", "actionConfig": {}})).await;
    // Node's `getNextCronDate` yields an Invalid Date for `*/0`; the insert throws.
    assert_eq!(
        (s, kind, b),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            None,
            json!({"error": "Internal server error"})
        )
    );
    let (status, body, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/recurring-tasks/{hook}"),
            &alice,
            &json!({"cronExpression": "30 6 * * *", "isEnabled": false}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(
        (&body["task"]["timezone"], &body["task"]["status"]),
        (&json!("Europe/Berlin"), &json!("paused"))
    );
    let kept: String =
        sqlx::query_scalar("SELECT trigger_config::text FROM hooks WHERE id = $1::uuid")
            .bind(hook)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let kept: Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(
        kept["watchState"],
        json!({"k": 1}),
        "server-owned keys stay"
    );
    let (status, body, _, _) = w
        .call(
            "GET",
            &format!("/api/recurring-tasks/{hook}"),
            &[("authorization", "Bearer tok-bob")],
        )
        .await;
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({"error": "Task not found"}))
    );
    let (_, body, _, _) = w
        .call(
            "GET",
            &format!("/api/recurring-tasks/{hook}/executions?limit=-1"),
            &alice,
        )
        .await;
    assert_eq!(body, json!({"executions": [], "total": 0}));
    let (status, _, _, _) = w
        .call(
            "GET",
            &format!("/api/recurring-tasks/{hook}/executions?offset=-1"),
            &alice,
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let (status, body, kind, _) = w
        .call("DELETE", &format!("/api/recurring-tasks/{hook}"), &alice)
        .await;
    assert_eq!(
        (status, kind, body),
        (StatusCode::OK, None, json!({"deleted": true}))
    );
}

/// Explicit dates avoid the wall clock; every request uses an isolated database.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn qa_task_parse_dst_utf16_and_preference_guards() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("qa-task-alice", ALICE, 3_600_000, 0).await;
    w.session("qa-task-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer qa-task-alice")];
    let path = "/api/tasks/parse";
    let prefs_sql = format!("SELECT preferences::text FROM users WHERE id = '{ALICE}'");
    w.exec(&format!("UPDATE users SET preferences = '{{\"timezone\":\"Europe/Berlin\",\"timezoneSource\":\"user\",\"keep\":42}}' WHERE id = '{ALICE}'")).await;
    let before = w.scalar(&prefs_sql).await;
    let bob_sql = format!("SELECT preferences::text FROM users WHERE id = '{BOB}'");
    let bob_before = w.scalar(&bob_sql).await;
    let settings_before = w.scalar("SELECT coalesce(jsonb_agg(to_jsonb(s) ORDER BY key), '[]'::jsonb)::text FROM settings s").await;
    let mut listener = octipus_db::pubsub::Subscriber::connect(&w.pool)
        .await
        .unwrap();
    listener.subscribe("settings:changed").await.unwrap();

    // These are Node's two-pass localDateTimeIn results, including nonexistent
    // and ambiguous wall times. They must not be silently rejected or shifted
    // by a different DST disambiguation policy.
    for (date, time, tz, expected) in [
        (
            "2026-03-29",
            "02:30",
            "Europe/Berlin",
            "2026-03-29T01:30:00.000Z",
        ),
        (
            "2026-10-25",
            "02:30",
            "Europe/Berlin",
            "2026-10-25T01:30:00.000Z",
        ),
        (
            "2026-03-08",
            "02:30",
            "America/New_York",
            "2026-03-08T06:30:00.000Z",
        ),
        (
            "2026-11-01",
            "01:30",
            "America/New_York",
            "2026-11-01T05:30:00.000Z",
        ),
    ] {
        let (status, body, kind) = w
            .call_json(
                "POST",
                path,
                &alice,
                &json!({"text":format!("call {date} at {time}"), "tz":tz}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
        assert_eq!(body["dueAt"], expected, "{date} {time} {tz}: {body}");
        assert_eq!(body["timezone"], tz);
        assert_eq!(
            w.scalar(&prefs_sql).await,
            before,
            "a request may override its zone but not the user's saved choice"
        );
    }
    for tz in ["Mars/Base", "+05:30", ""] {
        let (status, body, kind) = w
            .call_json(
                "POST",
                path,
                &alice,
                &json!({"text":"call 2028-02-29", "tz":tz}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
        assert_eq!(body["timezone"], "Europe/Berlin");
        assert_eq!(body["dueAt"], "2028-02-29", "date-only stays date-only");
    }
    // UTF-16 code units, not Rust UTF-8 bytes or Unicode scalar counts.
    for (text, expected) in [
        ("x".repeat(500), StatusCode::OK),
        ("x".repeat(501), StatusCode::UNPROCESSABLE_ENTITY),
        ("🦞".repeat(250), StatusCode::OK),
        ("🦞".repeat(251), StatusCode::UNPROCESSABLE_ENTITY),
        (String::new(), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let (status, body, kind) = w
            .call_json(
                "POST",
                path,
                &alice,
                &json!({"text":text, "tz":"America/New_York"}),
            )
            .await;
        assert_eq!((status, kind), (expected, None), "{body}");
    }
    for invalid in [
        json!({}),
        json!({"text":42}),
        json!({"text":"call", "tz":"x".repeat(65)}),
    ] {
        let (status, _, kind) = w.call_json("POST", path, &alice, &invalid).await;
        assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
    }
    assert_eq!(w.scalar(&prefs_sql).await, before);

    // Device writes keep unrelated preferences and do not touch another user.
    w.exec(&format!("UPDATE users SET preferences = '{{\"timezone\":\"UTC\",\"timezoneSource\":\"device\",\"keep\":42}}' WHERE id = '{ALICE}'")).await;
    let (status, _, kind, _) = w
        .call("GET", "/api/tasks?view=next&tz=Europe%2FBerlin", &alice)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let saved: Value = serde_json::from_str(&w.scalar(&prefs_sql).await.unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({"timezone":"Europe/Berlin", "timezoneSource":"device", "keep":42})
    );
    let updated_sql = format!("SELECT updated_at::text FROM users WHERE id = '{ALICE}'");
    let updated = w.scalar(&updated_sql).await;
    for tz in [
        "Europe%2FBerlin",
        "Etc%2FGMT-1",
        "Mars%2FBase",
        "%2B05%3A30",
    ] {
        let (status, _, kind, _) = w
            .call("GET", &format!("/api/tasks/my-day?tz={tz}"), &alice)
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(
            w.scalar(&updated_sql).await,
            updated,
            "unchanged/invalid/fixed zone must not rewrite a named zone"
        );
    }
    assert_eq!(w.scalar(&bob_sql).await, bob_before);
    assert_eq!(w.scalar("SELECT coalesce(jsonb_agg(to_jsonb(s) ORDER BY key), '[]'::jsonb)::text FROM settings s").await, settings_before);
    // A sentinel on the same connection makes absence observable without
    // sleeping or relying on a timeout to mean no notification was sent.
    octipus_db::pubsub::publish(&w.pool, "settings:changed", &json!({"qa":"sentinel"}))
        .await
        .unwrap();
    let (_, message) = tokio::time::timeout(Duration::from_secs(5), listener.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message, json!({"qa":"sentinel"}));

    let (status, _, kind) = w
        .call_json("POST", path, &[], &json!({"text":"call"}))
        .await;
    assert_eq!((status, kind), (StatusCode::UNAUTHORIZED, None));
    let (s, b, kind) = w
        .call_json(
            "POST",
            path,
            &[alice[0], ("x-octipus-workspace", SPACE)],
            &json!({"text":"call"}),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{b}");
    assert_eq!(b["title"], "call");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, one ordered scenario
async fn skills_exports_topic_writes_and_registry_routes_native() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    let org = "0a0a0a0a-0a0a-4a0a-8a0a-0a0a0a0a0a0a";
    let (t1, t2, t3) = (
        "c1c1c1c1-c1c1-41c1-81c1-c1c1c1c1c1c1",
        "c2c2c2c2-c2c2-42c2-82c2-c2c2c2c2c2c2",
        "c3c3c3c3-c3c3-43c3-83c3-c3c3c3c3c3c3",
    );
    w.exec(&format!(
        "INSERT INTO organizations (id, slug, name) VALUES ('{org}', 'o', 'O');
         INSERT INTO org_members (org_id, user_id) VALUES ('{org}', '{BOB}');
         INSERT INTO skills (id, name, description, content, principles, is_system, user_id, org_id) VALUES
           ('s-sys', 'Sys', 'system', '', '[\"p\"]', true, NULL, NULL),
           ('s-alice', 'Alice', 'alice''s', ' body ', '[]', false, '{ALICE}', NULL),
           ('s-bob', 'Bob', 'bob''s', NULL, '[]', false, '{BOB}', NULL),
           ('s-org', 'Org', 'org', '  ', '[]', false, NULL, '{org}');
         INSERT INTO skill_topic_assignments (id, skill_id, topic, updated_at) VALUES
           ('{t1}', 's-alice', 'a', '2026-01-01T00:00:00Z'),
           ('{t2}', 's-alice', 'b', '2026-01-01T00:00:00Z'),
           ('{t3}', 's-bob', 'a', '2026-01-01T00:00:00Z');"
    ))
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    let (alice, bob, admin) = (
        [("authorization", "Bearer tok-alice")],
        [("authorization", "Bearer tok-bob")],
        [("authorization", "Bearer tok-admin")],
    );
    let names = |v: &Value| -> Vec<String> {
        v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect()
    };

    // Exports: own custom skills; by ids the visible ones ordered by id; admin any.
    // (The migrated column default is 'engineering', not the schema file's 'general'.)
    let (status, body, kind, _) = w.call("GET", "/api/skills/export", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(
        body,
        json!({"skills": [{"name": "Alice", "category": "engineering", "description": "alice's", "content": " body "}]})
    );
    let ids = "/api/skills/export?ids=s-sys,%20s-org%20,,s-alice,s-bob";
    let (_, body, kind, _) = w.call("GET", ids, &bob).await;
    assert_eq!(
        (kind, names(&body)),
        (None, vec!["Bob".to_owned(), "Org".into(), "Sys".into()])
    );
    assert_eq!(body["skills"][2]["principles"], json!(["p"]));
    let (_, body, _, _) = w.call("GET", ids, &admin).await;
    assert_eq!(names(&body), ["Alice", "Bob", "Org", "Sys"]);
    let (_, body, _, _) = w.call("GET", "/api/skills/export?ids=,,", &alice).await;
    assert_eq!(body, json!({"skills": []}));
    let (status, body, kind, _) = w.call("GET", "/api/skills/s-bob/export", &alice).await;
    assert_eq!(
        (status, kind, body),
        (
            StatusCode::NOT_FOUND,
            None,
            json!({"error": "Skill not found"})
        )
    );
    let (status, body, _, _) = w
        .call("GET", "/api/skills/s-bob/export?format=x", &admin)
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::OK,
            json!({"name": "Bob", "category": "engineering", "description": "bob's"})
        )
    );
    let (status, _, _, _) = w.call("GET", "/api/skills/s-sys/export", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Topic writes: admin only, route schema first, Drizzle's row shape.
    let path = format!("/api/skills/topics/{t1}");
    let (status, _, kind) = w
        .call_json("PATCH", &path, &alice, &json!({"isActive": false}))
        .await;
    assert_eq!((status, kind), (StatusCode::FORBIDDEN, None));
    let (status, _, _) = w
        .call_json("PATCH", &path, &admin, &json!({"isActive": "no"}))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body, kind) = w
        .call_json("PATCH", &path, &admin, &json!({"isActive": false, "x": 1}))
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(
        (
            &body["id"],
            &body["skillId"],
            &body["topic"],
            &body["isActive"]
        ),
        (&json!(t1), &json!("s-alice"), &json!("a"), &json!(false))
    );
    assert_ne!(body["updatedAt"], "2026-01-01T00:00:00.000Z");
    let (_, body, _) = w
        .call_json(
            "PATCH",
            &format!("/api/skills/topics/{t3}"),
            &admin,
            &json!({}),
        )
        .await;
    assert_eq!(body["isActive"], true);
    let missing = "/api/skills/topics/99999999-9999-4999-8999-999999999999";
    let (status, body, _) = w
        .call_json("PATCH", missing, &admin, &json!({"isActive": true}))
        .await;
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({"error": "Assignment not found"}))
    );
    let (status, _, _) = w
        .call_json("PATCH", "/api/skills/topics/nope", &admin, &json!({}))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    let (status, _, _) = w
        .call_json(
            "PATCH",
            "/api/skills/topics/bulk/s-alice",
            &admin,
            &json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body, kind) = w
        .call_json(
            "PATCH",
            "/api/skills/topics/bulk/s-alice",
            &admin,
            &json!({"isActive": true}),
        )
        .await;
    assert_eq!(
        (status, kind, &body["updated"]),
        (StatusCode::OK, None, &json!(2)),
        "{body}"
    );
    let active: Option<String> = w
        .scalar("SELECT string_agg(is_active::text, ',' ORDER BY topic) FROM skill_topic_assignments WHERE skill_id = 's-alice'")
        .await;
    assert_eq!(active.as_deref(), Some("true,true"));

    let (status, _, kind, _) = w
        .call("DELETE", &format!("/api/skills/topics/{t2}"), &bob)
        .await;
    assert_eq!((status, kind), (StatusCode::FORBIDDEN, None));
    let (_, body, _, _) = w
        .call("DELETE", &format!("/api/skills/topics/{t2}"), &admin)
        .await;
    assert_eq!(body, json!({"deleted": true}));
    let (_, body, _, _) = w
        .call("DELETE", &format!("/api/skills/topics/{t2}"), &admin)
        .await;
    assert_eq!(body, json!({"deleted": false}));

    // Registry reads and writes (no mounted skills: the test env has no HOME).
    let (status, body, kind, _) = w.call("GET", "/api/skills", &bob).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    let listed = names(&body);
    assert!(listed.contains(&"Org".to_owned()) && !listed.contains(&"Alice".to_owned()));
    let org_row = body["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s-org")
        .unwrap();
    assert_eq!(
        (
            &org_row["mounted"],
            &org_row["canEdit"],
            &org_row["canDelete"],
            &org_row["removeOnly"]
        ),
        (&json!(false), &json!(false), &json!(true), &json!(true))
    );
    assert!(org_row.get("descriptionEmbedding").is_none());
    let (status, _, kind, _) = w.call("GET", "/api/skills/s-alice", &bob).await;
    assert_eq!((status, kind), (StatusCode::NOT_FOUND, None));
    let (status, body, _, _) = w.call("GET", "/api/skills/s-sys", &alice).await;
    assert_eq!((status, &body["name"]), (StatusCode::OK, &json!("Sys")));
    let (status, body, kind) = w
        .call_json(
            "PATCH",
            "/api/skills/usage",
            &alice,
            &json!({"skillId": "s-sys", "mode": "always"}),
        )
        .await;
    assert_eq!(
        (status, kind, body),
        (StatusCode::OK, None, json!({"saved": true}))
    );
    let (status, body, kind, _) = w.call("GET", "/api/skills/usage", &alice).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let sys = body["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s-sys")
        .unwrap();
    assert_eq!(sys["mode"], "always");
    let (status, _, _, _) = w
        .call("GET", "/api/skills/usage?sessionId=nope", &alice)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, body, kind, _) = w.call("GET", "/api/skills/topics", &bob).await;
    let topic_skills: Vec<&str> = body["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["skillId"].as_str().unwrap())
        .collect();
    assert_eq!((kind, topic_skills), (None, vec!["s-bob"]));
    let (_, body, kind) = w
        .call_json(
            "POST",
            "/api/skills/topics",
            &admin,
            &json!({"skillId": "s-sys", "topic": "z"}),
        )
        .await;
    assert_eq!(
        (kind, &body["skillId"], &body["isActive"]),
        (None, &json!("s-sys"), &json!(true))
    );
    let (_, body, _) = w
        .call_json(
            "POST",
            "/api/skills/topics",
            &admin,
            &json!({"skillId": "s-sys", "topic": "z"}),
        )
        .await;
    assert_eq!(body["error"], "Assignment already exists");
    let (status, body, kind, _) = w.call("DELETE", "/api/skills/s-org", &bob).await;
    assert_eq!(
        (status, kind, body),
        (
            StatusCode::OK,
            None,
            json!({"deleted": true, "removal": "personal"})
        )
    );
    let hidden: Option<String> = w
        .scalar(&format!(
            "SELECT skill_id FROM hidden_skills WHERE user_id = '{BOB}'"
        ))
        .await;
    assert_eq!(hidden.as_deref(), Some("s-org"));
    let (status, _, _, _) = w.call("DELETE", "/api/skills/s-alice", &bob).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body, kind) = w
        .call_json(
            "PATCH",
            "/api/skills/topics/bulk/external:a:b",
            &admin,
            &json!({"isActive": true}),
        )
        .await;
    assert_eq!(
        (status, kind, &body["updated"]),
        (StatusCode::OK, None, &json!(0))
    );

    // The proposal list is native (e90fc75b); an unknown query key is Node's.
    let (status, body, kind, _) = w.call("GET", "/api/skills/proposals", &admin).await;
    assert_eq!(
        (status, kind, body),
        (
            StatusCode::OK,
            None,
            json!({"proposals": [], "candidateCount": 0})
        )
    );

    // The bundle export, the empty registry listing and a SKILL.md preview
    // are native (e90fc75b); a pasted bundle is Node's.
    let (status, body, kind, _) = w
        .call("GET", "/api/skills/exchange/export?ids=missing", &admin)
        .await;
    assert_eq!(
        (status, kind, body),
        (
            StatusCode::NOT_FOUND,
            None,
            json!({"error": "1 of the requested skills were not found"})
        )
    );
    let (status, body, kind, _) = w.call("GET", "/api/skills/exchange/registry", &admin).await;
    assert_eq!(
        (status, kind, &body["truncated"]),
        (StatusCode::OK, None, &json!(false))
    );
    let md = "---\nname: Imported\ndescription: d\nlicense: MIT\n---\nbody";
    let (status, body, kind) = w
        .call_json(
            "POST",
            "/api/skills/exchange/preview",
            &admin,
            &json!({"skillMd": md}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body["source"], "skill_md");
    assert_eq!(body["skills"][0]["skill"]["content"], "body");
    assert_eq!(body["warnings"].as_array().map(Vec::len), Some(1));
    let (status, _, kind) = w
        .call_json(
            "POST",
            "/api/skills/exchange/preview",
            &admin,
            &json!({"bundle": "{}"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));

    for (uri, filename) in [
        ("/api/skills/export?format=markdown", "skills-export.md"),
        ("/api/skills/s-alice/export?format=markdown", "Alice.md"),
    ] {
        let response = w
            .app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header(alice[0].0, alice[0].1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "text/markdown; charset=utf-8"
        );
        assert_eq!(
            response.headers()["content-disposition"],
            format!("attachment; filename=\"{filename}\"")
        );
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap(),
            "---\nname: Alice\ncategory: engineering\ndescription: alice's\n---\n\nbody\n"
        );
    }

    let (status, body, kind, _) = w
        .call("GET", "/api/skills/export?ids=s-bob&ids=s-alice", &admin)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(names(&body), ["Alice"]);
    let (status, _, kind, _) = w.call("GET", "/api/skills/proposals?order=x", &admin).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
}

#[tokio::test]
async fn pasted_skill_install_is_bound_to_preview_hash_and_publisher_policy() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let headers = [("authorization", "Bearer tok-alice")];
    let mut bundle = json!({
        "bundle": "{\"name\":\"Imported example\",\"description\":\"Example owned by caller\",\"isSystem\":true}"
    });
    let (status, preview, kind) = w
        .call_json("POST", "/api/skills/exchange/preview", &headers, &bundle)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{preview}");
    assert_eq!(preview["source"], "legacy_export");
    assert_eq!(preview["signature"]["status"], "unsigned");
    assert_eq!(preview["installable"], true);
    assert!(preview["skills"][0]["skill"].get("isSystem").is_none());
    bundle["contentHash"] = json!(format!("sha256:{}", "0".repeat(64)));
    let (status, _, kind) = w
        .call_json("POST", "/api/skills/exchange/install", &headers, &bundle)
        .await;
    assert_eq!((status, kind), (StatusCode::CONFLICT, None));
    bundle["contentHash"] = preview["contentHash"].clone();
    let (status, installed, kind) = w
        .call_json("POST", "/api/skills/exchange/install", &headers, &bundle)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{installed}");
    let record: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM skills WHERE name = 'Imported example' AND NOT is_system AND user_id = $1::uuid)"
    ).bind(ALICE).fetch_one(&w.pool).await.unwrap();
    assert!(record);
    let (status, _, kind) = w
        .call_json(
            "POST",
            "/api/skills/exchange/preview",
            &headers,
            &json!({"url":"https://example.invalid/bundle"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::FORBIDDEN, None));
    w.exec(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('plugins.requireSignature', 'true', 'boolean', 'plugins')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, value_type = EXCLUDED.value_type"
    ).await;
    let guarded = World::new(w.pool.clone(), &[]);
    let (status, preview, kind) = guarded
        .call_json("POST", "/api/skills/exchange/preview", &headers, &bundle)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{preview}");
    assert_eq!(preview["installable"], false);
    let (status, denied, kind) = guarded
        .call_json("POST", "/api/skills/exchange/install", &headers, &bundle)
        .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None), "{denied}");
    assert!(
        denied["error"]
            .as_str()
            .unwrap()
            .contains("plugins.requireSignature")
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, one ordered scenario
async fn skill_create_and_edit_stamp_owner_edits_only_in_person() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    // A web login, the MCP server's password login, an API token, an admin.
    for (token, agent) in [
        ("tok-web", "Mozilla/5.0"),
        ("tok-mcp", "Mobile: Octipus MCP server"),
    ] {
        let now = chrono_ms();
        let value = json!({
            "userId": ALICE, "username": "alice", "isAdmin": false, "userAgent": agent,
            "createdAt": sqlx_iso(now), "expiresAt": sqlx_iso(now + 3_600_000),
            "lastActivityAt": sqlx_iso(now),
        });
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(session_cache_key(token))
            .bind(value.to_string())
            .execute(&w.pool)
            .await
            .unwrap();
    }
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    let api = format!("octi_{}", "k".repeat(43));
    w.exec(&format!(
        "INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes) VALUES
           ('{ALICE}', 'k', '{}', 'octi_k', '{{}}');
         INSERT INTO skills (id, name, description, user_id, description_embedding, description_hash) VALUES
           ('e-keep', 'Keep', 'kept', '{ALICE}', array_fill(0.5::real, ARRAY[768])::vector, 'h'),
           ('e-drop', 'Drop', 'dropped', '{ALICE}', array_fill(0.5::real, ARRAY[768])::vector, 'h');
         INSERT INTO skills (id, name, description, is_system) VALUES ('e-sys', 'Sys', 'system', true);",
        hash_api_token(&api)
    ))
    .await;
    let bearer = |t: &str| format!("Bearer {t}");
    let (web, mcp, token, admin) = (
        bearer("tok-web"),
        bearer("tok-mcp"),
        bearer(&api),
        bearer("tok-admin"),
    );
    let call = |method: &'static str, uri: String, auth: String, body: Value| {
        let w = &w;
        async move {
            let hdr = [("authorization", auth.as_str())];
            w.call_json(method, &uri, &hdr, &body).await
        }
    };

    // Create: only the web login stamps the lock; the full row comes back.
    for (id, auth, stamped) in [
        ("c-web", &web, true),
        ("c-mcp", &mcp, false),
        ("c-api", &token, false),
    ] {
        let (status, body, kind) = call(
            "POST",
            "/api/skills".into(),
            auth.clone(),
            json!({"id": id, "name": "N", "description": "D", "principles": ["p"]}),
        )
        .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{id}");
        assert_eq!(body["ownerEditedAt"].is_string(), stamped, "{id}: {body}");
        assert_eq!(body["userId"], ALICE);
        assert_eq!(body["category"], "general");
        assert_eq!(body["content"], "");
        assert_eq!(body["principles"], json!(["p"]));
        assert_eq!(body["triggers"], json!([]));
        assert_eq!(body["isSystem"], false);
        assert!(
            body.as_object()
                .unwrap()
                .contains_key("descriptionEmbedding")
        );
        assert_eq!(body["descriptionEmbedding"], Value::Null);
    }
    let (_, generated, _) = call(
        "POST",
        "/api/skills".into(),
        web.clone(),
        json!({"name": "G", "description": ""}),
    )
    .await;
    assert_eq!(generated["id"].as_str().unwrap().len(), 36);
    let (status, body, _) = call(
        "POST",
        "/api/skills".into(),
        String::new(),
        json!({"name": "A", "description": "B"}),
    )
    .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::UNAUTHORIZED,
            json!({"error": "Authentication required"})
        )
    );
    for bad in [
        json!({"description": "no name"}),
        json!({"name": "X", "description": "Y", "principles": [1]}),
        json!({"name": null, "description": "Y"}),
        json!([]),
    ] {
        let (status, body, _) = call("POST", "/api/skills".into(), web.clone(), bad).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error": "Invalid request data"})
            )
        );
    }

    // Edit: the lock follows the same rule, on the owner's own skill only.
    let stamp =
        |id: &str| format!("SELECT owner_edited_at IS NOT NULL FROM skills WHERE id = '{id}'");
    let stamped = |id: &'static str| {
        let w = &w;
        let sql = stamp(id);
        async move {
            sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(sql))
                .fetch_one(&w.pool)
                .await
                .unwrap()
        }
    };
    for (auth, id) in [(&mcp, "c-mcp"), (&token, "c-api")] {
        let (status, body, kind) = call(
            "PATCH",
            format!("/api/skills/{id}"),
            auth.clone(),
            json!({"content": "x"}),
        )
        .await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(body["content"], "x");
        assert!(body["ownerEditedAt"].is_null(), "{id}");
    }
    // An admin editing Alice's skill is not Alice's edit.
    let (status, body, _) = call(
        "PATCH",
        "/api/skills/c-api".into(),
        admin.clone(),
        json!({"category": "ops"}),
    )
    .await;
    assert_eq!(
        (status, body["ownerEditedAt"].clone()),
        (StatusCode::OK, Value::Null)
    );
    assert!(!stamped("c-api").await);
    let (_, body, _) = call(
        "PATCH",
        "/api/skills/c-api".into(),
        web.clone(),
        json!({"frameworks": ["f"]}),
    )
    .await;
    assert!(body["ownerEditedAt"].is_string());
    assert_eq!(body["frameworks"], json!(["f"]));
    assert!(stamped("c-api").await);

    // A name or description change drops the embedding; other fields keep it.
    let (_, body, _) = call(
        "PATCH",
        "/api/skills/e-keep".into(),
        token.clone(),
        json!({"name": "Keep", "content": "c"}),
    )
    .await;
    assert_eq!(
        body["descriptionEmbedding"].as_array().map(Vec::len),
        Some(768)
    );
    assert_eq!(body["descriptionEmbedding"][0], json!(0.5));
    assert_eq!(body["descriptionHash"], "h");
    let (_, body, _) = call(
        "PATCH",
        "/api/skills/e-drop".into(),
        token.clone(),
        json!({"description": "new"}),
    )
    .await;
    assert_eq!(
        (
            body["descriptionEmbedding"].clone(),
            body["descriptionHash"].clone()
        ),
        (Value::Null, Value::Null)
    );

    for (auth, uri, body, want, error) in [
        (
            &web,
            "/api/skills/e-sys",
            json!({"name": "Mine"}),
            StatusCode::FORBIDDEN,
            "Not authorized to update this skill",
        ),
        (
            &web,
            "/api/skills/missing",
            json!({"name": "X"}),
            StatusCode::NOT_FOUND,
            "Skill not found",
        ),
        (
            &web,
            "/api/skills/external:x:y",
            json!({"name": "X"}),
            StatusCode::BAD_REQUEST,
            "Mounted skills are read-only in Octipus. Update the source SKILL.md and use Reload mounted skills.",
        ),
        (
            &web,
            "/api/skills/c-web",
            json!({}),
            StatusCode::BAD_REQUEST,
            "Provide at least one skill field to update",
        ),
        (
            &web,
            "/api/skills/c-web",
            json!({"name": " \u{feff}"}),
            StatusCode::BAD_REQUEST,
            "name must not be empty",
        ),
        (
            &web,
            "/api/skills/c-web",
            json!({"category": "", "name": ""}),
            StatusCode::BAD_REQUEST,
            "name must not be empty",
        ),
        (
            &String::new(),
            "/api/skills/c-web",
            json!({"name": "X"}),
            StatusCode::UNAUTHORIZED,
            "Authentication required",
        ),
    ] {
        let (status, got, kind) = call("PATCH", uri.into(), auth.clone(), body).await;
        assert_eq!(
            (status, got, kind),
            (want, json!({"error": error}), None),
            "{uri}"
        );
    }
    let (status, _, _) = call(
        "PATCH",
        "/api/skills/c-web".into(),
        web.clone(),
        json!({"name": 3}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn skills_membership_revocation_and_rejected_topic_writes_do_not_leak_or_mutate() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    let org = "dadadada-dada-4ada-8ada-dadadadadada";
    let assignment = "dbdbdbdb-dbdb-4bdb-8bdb-dbdbdbdbdbdb";
    let unrelated = "dcdcdcdc-dcdc-4cdc-8cdc-dcdcdcdcdcdc";
    w.exec(&format!(
        "INSERT INTO organizations (id, slug, name) VALUES ('{org}', 'skills-qa', 'Skills QA');
         INSERT INTO org_members (org_id, user_id) VALUES ('{org}', '{BOB}');
         INSERT INTO skills (id, name, description, org_id) VALUES ('qa-shared', 'Shared', 'org only', '{org}');
         INSERT INTO skill_topic_assignments (id, skill_id, topic, is_active, updated_at) VALUES
           ('{assignment}', 'qa-shared', 'coding', true, '2026-01-01T00:00:00Z'),
           ('{unrelated}', 'qa-other', 'coding', true, '2026-01-01T00:00:00Z');"
    ))
    .await;
    w.session("skills-qa-bob", BOB, 3_600_000, 0).await;
    w.session("skills-qa-admin", ADMIN, 3_600_000, 0).await;
    let bob = [("authorization", "Bearer skills-qa-bob")];
    let admin = [("authorization", "Bearer skills-qa-admin")];
    let export = "/api/skills/export?ids=%EF%BB%BFqa-shared%C2%A0,qa-shared,,missing";
    let (status, body, kind, _) = w.call("GET", export, &bob).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body["skills"].as_array().unwrap().len(), 1);
    assert_eq!(body["skills"][0]["name"], "Shared");

    // Fixed workload, no wall-clock assertion: report latency without a flaky gate.
    let started = Instant::now();
    for _ in 0..32 {
        let (status, body, kind, _) = w.call("GET", export, &bob).await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(body["skills"].as_array().unwrap().len(), 1);
    }
    eprintln!(
        "skills export benchmark: 32 authenticated DB-backed requests in {:?}",
        started.elapsed()
    );

    // Membership is read fresh on the same router and login session.
    w.exec(&format!(
        "DELETE FROM org_members WHERE org_id = '{org}' AND user_id = '{BOB}'"
    ))
    .await;
    let (status, body, kind, _) = w.call("GET", export, &bob).await;
    assert_eq!(
        (status, body, kind),
        (StatusCode::OK, json!({"skills": []}), None)
    );
    let (status, body, _, _) = w.call("GET", "/api/skills/qa-shared/export", &bob).await;
    assert_eq!(
        (status, body),
        (StatusCode::NOT_FOUND, json!({"error": "Skill not found"}))
    );
    let (status, body, _, _) = w.call("GET", export, &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["skills"].as_array().unwrap().len(), 1);

    assert_skills_topic_write_isolation(&w, assignment, unrelated, bob, admin).await;
}

async fn assert_skills_topic_write_isolation(
    w: &World,
    assignment: &str,
    unrelated: &str,
    bob: [(&str, &str); 1],
    admin: [(&str, &str); 1],
) {
    let before = w
        .scalar("SELECT json_agg(t ORDER BY id)::text FROM skill_topic_assignments t")
        .await;
    let single = format!("/api/skills/topics/{assignment}");
    for path in [single.as_str(), "/api/skills/topics/bulk/qa-shared"] {
        for value in [Value::Null, json!(0), json!("false"), json!([]), json!({})] {
            let (status, _, kind) = w
                .call_json("PATCH", path, &admin, &json!({"isActive": value}))
                .await;
            assert_eq!(
                (status, kind),
                (StatusCode::UNPROCESSABLE_ENTITY, None),
                "{path}"
            );
        }
        let (status, _, kind) = w
            .call_json("PATCH", path, &bob, &json!({"isActive": false}))
            .await;
        assert_eq!((status, kind), (StatusCode::FORBIDDEN, None));
        let (status, _, kind) = w
            .call_json("PATCH", path, &[], &json!({"isActive": false}))
            .await;
        assert_eq!((status, kind), (StatusCode::UNAUTHORIZED, None));
    }
    let (status, _, kind, _) = w.call("DELETE", &single, &bob).await;
    assert_eq!((status, kind), (StatusCode::FORBIDDEN, None));
    assert_eq!(
        w.scalar("SELECT json_agg(t ORDER BY id)::text FROM skill_topic_assignments t")
            .await,
        before
    );

    // A bulk false toggle must not include assignments for another skill.
    let (status, body, kind) = w
        .call_json(
            "PATCH",
            "/api/skills/topics/bulk/qa-shared",
            &admin,
            &json!({"isActive": false}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(body["updated"], 1);
    assert_eq!(body["assignments"].as_array().unwrap().len(), 1);
    assert_eq!(body["assignments"][0]["id"], assignment);
    assert_eq!(body["assignments"][0]["isActive"], false);
    assert_eq!(
        w.scalar(&format!(
            "SELECT is_active::text FROM skill_topic_assignments WHERE id = '{unrelated}'"
        ))
        .await
        .as_deref(),
        Some("true")
    );
    let (status, body, kind) = w
        .call_json(
            "PATCH",
            "/api/skills/topics/bulk/missing",
            &admin,
            &json!({"isActive": false}),
        )
        .await;
    assert_eq!(
        (status, body, kind),
        (
            StatusCode::OK,
            json!({"updated": 0, "assignments": []}),
            None
        )
    );
}

#[tokio::test]
async fn audit_log_read_is_native_for_admins_and_hands_node_its_error_answers() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO audit_log (user_id, action, details, ip_address, created_at) VALUES
           ('{ALICE}', 'login', '{{\"n\": 2.0}}', '10.0.0.1', '2099-01-01T00:00:01Z'),
           ('{ALICE}', 'logout', NULL, '10.1.0.0/16', '2099-01-01T00:00:02Z'),
           ('{BOB}', 'login', '{{}}', '2001:db8::1', '2099-01-01T00:00:03Z');"
    ))
    .await;
    w.session("au-admin", ADMIN, 3_600_000, 0).await;
    w.session("au-alice", ALICE, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer au-admin")];
    // Native answers carry no route-kind tag; a delegated one is `Proxied`.
    assert_eq!(
        w.call("GET", "/api/admin/audit", &[]).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, body, kind, _) = w
        .call(
            "GET",
            "/api/admin/audit",
            &[("authorization", "Bearer au-alice")],
        )
        .await;
    assert_eq!(
        (status, kind, body),
        (
            StatusCode::FORBIDDEN,
            None,
            json!({"error": "Admin access required"})
        )
    );
    let entries = |query: &str| {
        let w = &w;
        let uri = format!("/api/admin/audit{query}");
        async move {
            let (status, body, kind, _) = w.call("GET", &uri, &admin).await;
            assert_eq!((status, kind), (StatusCode::OK, None), "{uri}");
            body["entries"].as_array().unwrap().clone()
        }
    };
    let alice = entries(&format!("?userId={ALICE}&action=login")).await;
    assert_eq!(alice.len(), 2, "userId wins over action");
    assert_eq!(alice[0]["action"], "logout");
    assert_eq!(alice[0]["ipAddress"], "10.1.0.0/16");
    assert_eq!(alice[0]["details"], Value::Null);
    assert_eq!(alice[1]["ipAddress"], "10.0.0.1");
    assert_eq!(alice[1]["details"].to_string(), r#"{"n":2}"#);
    assert_eq!(alice[1]["createdAt"], "2099-01-01T00:00:01.000Z");
    assert_eq!(entries("?action=login").await.len(), 2);
    assert_eq!(entries("?limit=1").await[0]["ipAddress"], "2001:db8::1");
    assert_eq!(entries("?limit=0&action=").await.len(), 3);
    // Drizzle drops a negative limit; the last repeated key wins; `%zz`
    // stays literal (`parseInt` NaN: the default 100).
    assert_eq!(entries("?limit=-1").await.len(), 3);
    assert_eq!(entries("?limit=1&limit=2").await.len(), 2);
    assert_eq!(entries("?limit=%zz").await.len(), 3);
    // Postgres refuses an unknown label and a NUL: Node's uncaught 500.
    for query in ["?action=bogus", "?userId=%00"] {
        let (status, body, kind, _) = w
            .call("GET", &format!("/api/admin/audit{query}"), &admin)
            .await;
        assert_eq!(
            (status, kind, body),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                json!({"error": "Internal server error"})
            ),
            "{query}"
        );
    }
}

#[tokio::test]
async fn audit_action_labels_are_read_once_not_per_denied_request() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    // Anonymous: the guard answers before any label matters.
    for action in ["login", "qa_late"] {
        let (status, _, kind, _) = w
            .call("GET", &format!("/api/admin/audit?action={action}"), &[])
            .await;
        assert_eq!((status, kind), (StatusCode::UNAUTHORIZED, None));
    }
    w.session("al-admin", ADMIN, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer al-admin")];
    let (status, _, kind, _) = w
        .call("GET", "/api/admin/audit?action=qa_late", &admin)
        .await;
    assert_eq!((status, kind), (StatusCode::INTERNAL_SERVER_ERROR, None));
    // A label added later is Postgres's to know: no label cache.
    w.exec("ALTER TYPE audit_action ADD VALUE 'qa_late'").await;
    let (status, _, kind, _) = w
        .call("GET", "/api/admin/audit?action=qa_late", &admin)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let (status, _, kind, _) = w.call("GET", "/api/admin/audit?action=login", &admin).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
}

#[tokio::test]
async fn audit_log_caps_real_rows_preserves_filter_precedence_and_proxies_other_methods() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO audit_log (user_id, action, details, created_at)
         SELECT '{ALICE}', 'hook_triggered', jsonb_build_object('n', i),
                timestamptz '2099-01-01T00:00:00Z' + i * interval '1 second'
         FROM generate_series(1, 1005) AS i;
         INSERT INTO audit_log (user_id, action, details, created_at)
         VALUES ('{BOB}', 'logout', '{{\"n\":1006}}', '2099-01-02T00:00:00Z');"
    ))
    .await;
    w.session("audit-qa-admin", ADMIN, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer audit-qa-admin")];
    for (query, count, newest) in [
        (format!("?userId={ALICE}&limit=999"), 999, 1005),
        (format!("?userId={ALICE}&limit=1000"), 1000, 1005),
        (format!("?userId={ALICE}&limit=1001"), 1000, 1005),
        ("?action=hook_triggered&limit=5000".to_owned(), 1000, 1005),
        ("?limit=5000".to_owned(), 1000, 1006),
        (format!("?userId={ALICE}&action=bogus&limit=1"), 1, 1005),
        ("?userId=&action=hook_triggered&limit=1".to_owned(), 1, 1005),
        (format!("?userId={ALICE}&limit=-0.9"), 100, 1005),
        (format!("?userId={ALICE}&limit=0x10"), 100, 1005),
        (format!("?userId={ALICE}&limit=%2B001"), 1, 1005),
    ] {
        let (status, body, kind, _) = w
            .call("GET", &format!("/api/admin/audit{query}"), &admin)
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{query}");
        let entries = body["entries"].as_array().unwrap();
        assert_eq!(entries.len(), count, "{query}");
        assert_eq!(entries[0]["details"]["n"], newest, "{query}");
        assert_eq!(
            entries.last().unwrap()["details"]["n"],
            newest - count + 1,
            "rows must stay newest first: {query}"
        );
    }
    // A present user filter suppresses action validation, even with no matching rows.
    let (status, body, kind, _) = w
        .call(
            "GET",
            "/api/admin/audit?userId=missing&action=bogus",
            &admin,
        )
        .await;
    assert_eq!(
        (status, kind, body),
        (StatusCode::OK, None, json!({"entries": []}))
    );
    // The preflight is Node's CORS answer, served natively (D14).
    let (status, _, kind, _) = w.call("OPTIONS", "/api/admin/audit", &admin).await;
    assert_eq!((status, kind), (StatusCode::NO_CONTENT, None));
    for method in ["HEAD", "POST", "PUT", "PATCH", "DELETE"] {
        let (status, _, kind, _) = w.call(method, "/api/admin/audit", &admin).await;
        assert_eq!(
            (status, kind),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied)),
            "{method} must remain delegated"
        );
    }
    // Diagnostic only: fixed request count and isolated fixtures; no timing threshold.
    let began = Instant::now();
    for _ in 0..32 {
        let (status, body, kind, _) = w
            .call(
                "GET",
                "/api/admin/audit?action=hook_triggered&limit=1",
                &admin,
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(body["entries"][0]["details"]["n"], 1005);
    }
    eprintln!(
        "audit native read benchmark: 32 authenticated reads over 1006 rows in {:?}",
        began.elapsed()
    );
}

/// The vault keys of a ciphertext row, decrypted as Node's `decryptRow` does.
async fn vault_plain(
    w: &World,
    keys: &octipus_security::vault::VaultKeys,
    id: &str,
) -> (String, i32) {
    let (scope, user, ws, value, iv, tag, version): (String, String, Option<String>, String, String, String, i32) =
        sqlx::query_as(
            "SELECT scope::text, user_id, workspace_id::text, encrypted_value, encryption_iv, encryption_auth_tag, key_version
             FROM vault WHERE id = $1::uuid",
        )
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let row = octipus_security::vault::VaultKeyRow {
        scope: &scope,
        user_id: &user,
        workspace_id: ws.as_deref(),
    };
    let ct = octipus_security::vault::VaultCiphertext {
        encrypted_value: value,
        encryption_iv: iv,
        encryption_auth_tag: tag,
        key_version: version,
    };
    (keys.decrypt_row(row, &ct).unwrap().plaintext, version)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn vault_writes_logins_connections_and_telephony_are_native() {
    const MASTER: &str = "vault-test-master-key-0123456789abcdef";
    let (_pg, pool) = start().await;
    let home = tempfile::tempdir().unwrap();
    let home_dir = home.path().to_str().unwrap().to_owned();
    let w = World::new(pool, &[("MASTER_KEY", MASTER), ("HOME", &home_dir)]);
    seed(&w).await;
    let keys = octipus_security::vault::VaultKeys::new(MASTER).unwrap();
    w.session("v-alice", ALICE, 3_600_000, 0).await;
    w.session("v-admin", ADMIN, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer v-alice")];
    let admin = [("authorization", "Bearer v-admin")];
    let native = |r: &(StatusCode, Value, Option<RouteKind>)| r.2.is_none();

    // Anonymous: the API guard, natively.
    let r = w
        .call_json(
            "POST",
            "/api/vault",
            &[],
            &json!({"name": "x", "value": "v", "credentialType": "api_key"}),
        )
        .await;
    assert_eq!((r.0, native(&r)), (StatusCode::UNAUTHORIZED, true));

    // Create trims the value and seals it under the row's DEK; Node's scheme decrypts it.
    let r = w
        .call_json(
            "POST",
            "/api/vault",
            &alice,
            &json!({"name": "k1", "value": "  s1\n", "credentialType": "api_key", "tags": ["t"]}),
        )
        .await;
    assert!(native(&r) && r.0 == StatusCode::OK, "{r:?}");
    assert!(r.1.get("encryptedValue").is_none());
    assert_eq!(
        (r.1["accessCount"].clone(), r.1["tags"].clone()),
        (json!("0"), json!(["t"]))
    );
    let k1 = r.1["id"].as_str().unwrap().to_owned();
    assert_eq!(vault_plain(&w, &keys, &k1).await, ("s1".to_owned(), 2));

    // An existing name: read (counted, audited), re-sealed from a legacy key version, updated in place.
    w.exec(&format!(
        "UPDATE vault SET key_version = 1 WHERE id = '{k1}'"
    ))
    .await;
    let r = w
        .call_json(
            "POST",
            "/api/vault",
            &alice,
            &json!({"name": "k1", "value": "s2", "credentialType": "api_key", "description": "d"}),
        )
        .await;
    assert!(native(&r) && r.0 == StatusCode::OK, "{r:?}");
    assert_eq!(
        (r.1["id"].as_str(), r.1["accessCount"].clone()),
        (Some(k1.as_str()), json!("1"))
    );
    assert_eq!(vault_plain(&w, &keys, &k1).await, ("s2".to_owned(), 2));
    let actions = w
        .scalar(&format!(
            "SELECT string_agg(action::text || ':' || details::text, ',' ORDER BY created_at, action) FROM audit_log WHERE resource_id = '{k1}'"
        ))
        .await
        .unwrap();
    assert_eq!(
        actions,
        r#"credential_created:{"name": "k1", "scope": "user", "credentialType": "api_key"},credential_accessed:{},credential_updated:{}"#
    );

    // Rotate seals the value as given; PATCH trims it.
    let r = w
        .call_json(
            "POST",
            &format!("/api/vault/{k1}/rotate"),
            &alice,
            &json!({"value": " r "}),
        )
        .await;
    assert_eq!(
        (r.0, r.1.clone(), native(&r)),
        (StatusCode::OK, json!({"success": true}), true)
    );
    assert_eq!(vault_plain(&w, &keys, &k1).await.0, " r ");
    let r = w
        .call_json(
            "PATCH",
            &format!("/api/vault/{k1}"),
            &alice,
            &json!({"value": " p "}),
        )
        .await;
    assert!(native(&r) && r.0 == StatusCode::OK, "{r:?}");
    assert_eq!(vault_plain(&w, &keys, &k1).await.0, "p");

    // Another user's row: not found; the reserved system row: 403.
    let r = w
        .call_json(
            "POST",
            &format!("/api/vault/{k1}/rotate"),
            &admin,
            &json!({"value": "x"}),
        )
        .await;
    assert_eq!((r.0, native(&r)), (StatusCode::BAD_REQUEST, true));
    w.exec(
        "INSERT INTO vault (id, user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag)
         VALUES ('2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c', 'system', 'system', 'federation.identity', 'other', 'A', 'A', 'A')",
    )
    .await;
    for (method, uri, body) in [
        (
            "PATCH",
            "/api/vault/2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c",
            json!({}),
        ),
        (
            "POST",
            "/api/vault/2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c/rotate",
            json!({"value": "x"}),
        ),
        (
            "DELETE",
            "/api/vault/2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c",
            json!({}),
        ),
    ] {
        let r = w.call_json(method, uri, &admin, &body).await;
        assert_eq!(
            (r.0, native(&r)),
            (StatusCode::FORBIDDEN, true),
            "{method} {uri}"
        );
    }

    // A system secret written natively is readable under Node's system key.
    let r = w
        .call_json(
            "POST",
            "/api/vault",
            &admin,
            &json!({"name": "sys1", "value": "sv", "credentialType": "other", "systemLevel": true}),
        )
        .await;
    assert!(native(&r) && r.1["userId"] == "system", "{r:?}");
    assert_eq!(
        vault_plain(&w, &keys, r.1["id"].as_str().unwrap()).await.0,
        "sv"
    );
    let listed = w.call("GET", "/api/vault", &admin).await;
    let names: Vec<&str> = listed.1["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"sys1") && !names.contains(&"federation.identity"),
        "{names:?}"
    );
    assert_eq!(listed.1["credentials"][0]["apiConnections"], json!([]));

    // Native since 67921d0e: logins, telephony names (create and by id), expiry, a bad id.
    for body in [
        json!({"name": "l", "credentialType": "login", "username": "u", "password": "p", "domain": "https://e.com"}),
        json!({"name": "twilio_auth_token", "value": "v", "credentialType": "api_key", "systemLevel": true}),
        json!({"name": "e", "value": "v", "credentialType": "api_key", "expiresAt": "2099-01-01"}),
    ] {
        let r = w.call_json("POST", "/api/vault", &admin, &body).await;
        assert!(native(&r) && r.0 == StatusCode::OK, "{body} {r:?}");
    }
    w.exec(
        "INSERT INTO vault (id, user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag)
         VALUES ('2e2e2e2e-2e2e-4e2e-8e2e-2e2e2e2e2e2e', 'system', 'system', 'telnyx_api_key', 'api_key', 'A', 'A', 'A')",
    )
    .await;
    for (method, uri) in [
        (
            "POST",
            "/api/vault/2e2e2e2e-2e2e-4e2e-8e2e-2e2e2e2e2e2e/rotate",
        ),
        ("DELETE", "/api/vault/2e2e2e2e-2e2e-4e2e-8e2e-2e2e2e2e2e2e"),
        ("PATCH", "/api/vault/nope"),
    ] {
        let r = w
            .call_json(method, uri, &admin, &json!({"value": "x"}))
            .await;
        assert!(native(&r), "{method} {uri} {r:?}");
    }

    // Lists beside an API connection or an operator connection file are native too.
    let r = w.call("GET", "/api/vault", &alice).await;
    assert_eq!((r.0, r.2), (StatusCode::OK, None));
    w.exec(&format!(
        "UPDATE vault SET metadata = '{{\"apiConnection\": {{}}}}' WHERE id = '{k1}'"
    ))
    .await;
    let r = w.call("GET", "/api/vault", &alice).await;
    assert_eq!((r.0, r.2), (StatusCode::OK, None));
    let r = w
        .call("GET", "/api/vault", &[("authorization", "Bearer v-admin")])
        .await;
    assert_eq!(
        (r.0, r.2),
        (StatusCode::OK, None),
        "an admin's list holds no connection"
    );
    std::fs::create_dir_all(home.path().join(".octipus")).unwrap();
    std::fs::write(
        home.path().join(".octipus/credential-connections.json"),
        "[]",
    )
    .unwrap();
    let r = w.call("GET", "/api/vault", &admin).await;
    assert_eq!((r.0, r.2), (StatusCode::OK, None));

    // Delete twice: both succeed and are audited, like Node's update without an active filter.
    for _ in 0..2 {
        let r = w.call("DELETE", &format!("/api/vault/{k1}"), &alice).await;
        assert_eq!(
            (r.0, r.1, r.2),
            (StatusCode::OK, json!({"success": true}), None)
        );
    }
    assert_eq!(
        w.scalar(&format!("SELECT count(*)::text FROM audit_log WHERE resource_id = '{k1}' AND action = 'credential_deleted'")).await,
        Some("2".to_owned())
    );
    let r = w
        .call(
            "DELETE",
            "/api/vault/2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d",
            &alice,
        )
        .await;
    assert_eq!(
        (r.0, r.1),
        (StatusCode::OK, json!({"error": "Credential not found"}))
    );

    // Settings vault secrets (item fb310266): `setSystemSecret`, the vault
    // name through `set`, and masked reads that count the access.
    let r = w.call("GET", "/api/settings/litellm.apiKey", &admin).await;
    assert_eq!((r.1["value"].clone(), r.2), (json!(""), None));
    let r = w
        .call_json(
            "PUT",
            "/api/settings/litellm.apiKey",
            &admin,
            &json!({"value": " sk-1 "}),
        )
        .await;
    assert_eq!(
        (r.1, r.2),
        (json!({"success": true, "key": "litellm.apiKey"}), None)
    );
    let id = w
        .scalar("SELECT id::text FROM vault WHERE user_id = 'system' AND scope = 'system' AND name = 'litellm_api_key' AND is_active")
        .await
        .unwrap();
    assert_eq!(vault_plain(&w, &keys, &id).await.0, "sk-1");
    assert_eq!(
        w.scalar(&format!("SELECT credential_type::text || ' ' || array_to_string(tags, ',') || ' ' || (description IS NOT NULL)::text FROM vault WHERE id = '{id}'")).await,
        Some("api_key system,settings-ui true".to_owned())
    );
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'litellm.apiKey'")
            .await,
        Some("litellm_api_key".to_owned())
    );
    assert_eq!(
        w.scalar(&format!("SELECT details::text FROM audit_log WHERE resource_id = '{id}' AND action = 'credential_created'")).await,
        Some(r#"{"name": "litellm_api_key", "scope": "system", "credentialType": "api_key"}"#.to_owned())
    );
    for uri in [
        "/api/settings/litellm.apiKey",
        "/api/settings/category/litellm",
        "/api/settings",
    ] {
        let r = w.call("GET", uri, &admin).await;
        assert_eq!((r.0, r.2), (StatusCode::OK, None), "{uri}");
    }
    let r = w.call("GET", "/api/settings/litellm.apiKey", &admin).await;
    assert_eq!(r.1["value"], json!("••••••••"));
    assert_eq!(
        w.scalar(&format!("SELECT access_count || ' ' || (SELECT count(*) FROM audit_log WHERE resource_id = '{id}' AND action = 'credential_accessed') FROM vault WHERE id = '{id}'")).await,
        Some("5 5".to_owned())
    );
    // An empty value keeps the ciphertext (`if (updates.value)`); the row is updated in place.
    let r = w
        .call_json(
            "PUT",
            "/api/settings/batch",
            &admin,
            &json!({"settings": {"litellm.apiKey": "", "openai.apiKey": 5}}),
        )
        .await;
    assert_eq!(
        (r.1, r.2),
        (
            json!({"updated": ["litellm.apiKey"], "errors": {"openai.apiKey": "Secret value must be a string"}}),
            None
        )
    );
    assert_eq!(vault_plain(&w, &keys, &id).await.0, "sk-1");
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM vault WHERE name = 'litellm_api_key'")
            .await,
        Some("1".to_owned())
    );
    assert_eq!(
        w.scalar(&format!("SELECT count(*)::text FROM audit_log WHERE resource_id = '{id}' AND action = 'credential_updated'")).await,
        Some("1".to_owned())
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn vault_telephony_writes_are_native_and_list_is_metadata_only() {
    let (_pg, pool) = start().await;
    let home = tempfile::tempdir().unwrap();
    let home_dir = home.path().to_str().unwrap().to_owned();
    let w = World::new(
        pool,
        &[
            ("MASTER_KEY", "vault-test-master-key-0123456789abcdef"),
            ("HOME", &home_dir),
        ],
    );
    seed(&w).await;
    w.session("qa-vault", ADMIN, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer qa-vault")];
    let names = [
        "twilio_account_sid",
        "twilio_auth_token",
        "twilio_phone_number",
        "telnyx_api_key",
        "telnyx_connection_id",
        "telnyx_phone_number",
        "telnyx_public_key",
        "plivo_auth_id",
        "plivo_auth_token",
        "plivo_phone_number",
    ];
    for name in names {
        let r = w
            .call_json(
                "POST",
                "/api/vault",
                &admin,
                &json!({"name": name, "value": "first", "credentialType": "api_key", "systemLevel": true}),
            )
            .await;
        assert_eq!((r.0, r.2), (StatusCode::OK, None), "{name} POST {:?}", r.1);
        let id = r.1["id"].as_str().unwrap().to_owned();
        for (method, uri) in [
            ("POST", "/api/vault".to_owned()),
            // PATCH is the caller's own user-scoped row only: a system row is 400, as in Node.
            ("POST", format!("/api/vault/{id}/rotate")),
        ] {
            let body = if uri == "/api/vault" {
                json!({"name": name, "value": "replacement", "credentialType": "api_key", "systemLevel": true})
            } else {
                json!({"value": "replacement"})
            };
            let r = w.call_json(method, &uri, &admin, &body).await;
            assert_eq!(
                (r.0, r.2),
                (StatusCode::OK, None),
                "{name} {method} {:?}",
                r.1
            );
        }
        let anonymous = w
            .call_json(
                "PATCH",
                &format!("/api/vault/{id}"),
                &[],
                &json!({"value": "replacement"}),
            )
            .await;
        assert_eq!((anonymous.0, anonymous.2), (StatusCode::UNAUTHORIZED, None));
    }
    let started = Instant::now();
    for _ in 0..16 {
        let r = w.call("GET", "/api/vault", &admin).await;
        assert_eq!((r.0, r.2), (StatusCode::OK, None));
        let credentials = r.1["credentials"].as_array().unwrap();
        assert_eq!(credentials.len(), names.len());
        for row in credentials {
            for secret_field in [
                "encryptedValue",
                "encryptionIv",
                "encryptionAuthTag",
                "value",
            ] {
                assert!(
                    row.get(secret_field).is_none(),
                    "list leaked {secret_field}"
                );
            }
            assert_eq!(row["apiConnections"], json!([]));
        }
    }
    eprintln!(
        "16 authenticated metadata-only vault reads: {:?} (observational)",
        started.elapsed()
    );
    // A telephony credential change re-probes the voice capability (resetTelephonyProvider).
    let mut probed = None;
    for _ in 0..50 {
        probed = w
            .scalar("SELECT installer_kind FROM capabilities WHERE tool_id = 'voice'")
            .await;
        if probed.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(probed.as_deref(), Some("manual"));
}

/// Happy writes, optimistic concurrency and account boundaries through the
/// actual HTTP pipeline; each scenario owns its database and filesystem.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn host_environments_preserve_revision_ownership_and_default_invariants() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer tok-admin")];
    let alice = [("authorization", "Bearer tok-alice")];
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let link = dir.path().join("alias");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let mut profile = json!({
        "id": "qa-env", "name": " QA ", "userId": ADMIN,
        "backend": "sandbox", "roots": [root, link], "isDefault": true
    });
    let uri = "/api/settings/execution-environments/qa-env";
    let started = Instant::now();
    let (status, response, kind) = w.call_json("PUT", uri, &admin, &profile).await;
    eprintln!(
        "environment create HTTP round trip: {:?}",
        started.elapsed()
    );
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    let saved = response["environment"].clone();
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["name"], "QA");
    assert_eq!(saved["roots"], json!([root]));
    let before = w
        .scalar("SELECT value FROM settings WHERE key = 'security.executionEnvironments'")
        .await;
    let (status, response, kind) = w.call_json("PUT", uri, &admin, &profile).await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));
    assert_eq!(
        response["error"],
        "Environment changed. Refresh before saving."
    );
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'security.executionEnvironments'")
            .await,
        before
    );

    profile = saved;
    profile["name"] = "changed".into();
    let (status, response, _) = w.call_json("PUT", uri, &admin, &profile).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["environment"]["revision"], 2);

    let mut second = profile.clone();
    second["id"] = "qa-second".into();
    second["revision"] = 0.into();
    let (status, response, kind) = w
        .call_json(
            "PUT",
            "/api/settings/execution-environments/qa-second",
            &admin,
            &second,
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    let (_, response, _, _) = w
        .call("GET", "/api/settings/execution-environments", &admin)
        .await;
    let all = response["environments"].as_array().unwrap();
    assert_eq!(
        all.iter().find(|e| e["id"] == "qa-env").unwrap()["isDefault"],
        false
    );
    assert_eq!(
        all.iter().find(|e| e["id"] == "qa-second").unwrap()["isDefault"],
        true
    );
    // Node checks the revision only against an existing entry: a new ID
    // saves whatever revision the client sent, as revision 1.
    let mut third = second.clone();
    third["id"] = "qa-third".into();
    third["revision"] = 7.into();
    third["isDefault"] = false.into();
    let (status, response, kind) = w
        .call_json(
            "PUT",
            "/api/settings/execution-environments/qa-third",
            &admin,
            &third,
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    assert_eq!(response["environment"]["revision"], 1);

    let before = w
        .scalar("SELECT value FROM settings WHERE key = 'security.executionEnvironments'")
        .await;
    let (status, _, kind) = w.call_json("PUT", uri, &alice, &profile).await;
    assert_eq!((status, kind), (StatusCode::FORBIDDEN, None));
    let mut invalid = profile.clone();
    invalid["userId"] = ALICE.into();
    let (_, response, kind) = w.call_json("PUT", uri, &admin, &invalid).await;
    assert_eq!(kind, None);
    assert_eq!(
        response["error"],
        "Choose your own account and the matching environment ID"
    );
    invalid = profile.clone();
    invalid["revision"] = 2.into();
    invalid["workspaceId"] = "99999999-9999-4999-8999-999999999999".into();
    let (_, response, _) = w.call_json("PUT", uri, &admin, &invalid).await;
    assert_eq!(response["error"], "Choose your own personal workspace");
    invalid = profile.clone();
    invalid["revision"] = 2.into();
    invalid["roots"] = json!([root.join("missing")]);
    let (status, _, kind) = w.call_json("PUT", uri, &admin, &invalid).await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'security.executionEnvironments'")
            .await,
        before
    );

    // Disabled profiles may retain absent directories; readiness stays native.
    invalid["enabled"] = false.into();
    let (status, response, kind) = w.call_json("PUT", uri, &admin, &invalid).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    let (status, response, kind) = w
        .call_json(
            "POST",
            "/api/settings/execution-environments/qa-env/test",
            &admin,
            &json!({}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::NOT_FOUND, None));
    assert_eq!(response["error"], "Enabled environment not found");
    let (status, response, _, _) = w.call("DELETE", uri, &admin).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let (_, response, _, _) = w
        .call("GET", "/api/settings/execution-environments", &admin)
        .await;
    assert!(
        response["environments"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["id"] != "qa-env")
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn host_cli_approval_and_companion_scope_follow_saved_filesystem_identity() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer tok-admin")];
    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("qa-tool");
    let target = dir.path().join("target");
    std::fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&target, &executable).unwrap();
    let payload = json!({"path": executable});
    let (status, response, kind) = w
        .call_json("PUT", "/api/settings/cli-tools/wrong", &admin, &payload)
        .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));
    assert_eq!(
        response["error"],
        "Command name must match the executable filename."
    );
    let (status, response, kind) = w
        .call_json("PUT", "/api/settings/cli-tools/qa-tool", &admin, &payload)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    assert_eq!(response["tool"]["resolvedPath"], json!(target));
    let (_, response, _, _) = w.call("GET", "/api/settings/cli-tools", &admin).await;
    assert_eq!(
        response["approved"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "qa-tool")
            .unwrap()["available"],
        true
    );
    // Retargeting an approved path must invalidate its saved filesystem identity.
    let other = dir.path().join("other");
    std::fs::write(&other, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_file(&executable).unwrap();
    symlink(&other, &executable).unwrap();
    let (_, response, _, _) = w.call("GET", "/api/settings/cli-tools", &admin).await;
    assert_eq!(
        response["approved"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "qa-tool")
            .unwrap()["available"],
        false
    );
    let (status, _, _, _) = w
        .call("DELETE", "/api/settings/cli-tools/qa-tool", &admin)
        .await;
    assert_eq!(status, StatusCode::OK);

    // `SettingsService.update` runs the boot schema on the whole list: a
    // 201st entry is refused and nothing is written.
    let full: Vec<Value> = (0..200)
        .map(|i| json!({"name": format!("t{i}"), "path": "/bin/t", "resolvedPath": "/bin/t"}))
        .collect();
    w.set_setting(
        "security.cliRuntimes",
        &Value::Array(full.clone()).to_string(),
        "json",
        Value::Array(full),
    )
    .await;
    std::fs::remove_file(&executable).unwrap();
    symlink(&target, &executable).unwrap();
    let before = w
        .scalar("SELECT value FROM settings WHERE key = 'security.cliRuntimes'")
        .await;
    let (status, response, kind) = w
        .call_json("PUT", "/api/settings/cli-tools/qa-tool", &admin, &payload)
        .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));
    assert_eq!(
        response["error"],
        "Invalid value for security.cliRuntimes: Too big: expected array to have <=200 items"
    );
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'security.cliRuntimes'")
            .await,
        before
    );
    w.set_setting("security.cliRuntimes", "[]", "json", json!([]))
        .await;

    let scope = json!({"enabled": false, "userId": ALICE, "roots": [dir.path(), dir.path()]});
    let (status, response, kind) = w
        .call_json("PUT", "/api/settings/companion-maintenance", &admin, &scope)
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    assert_eq!(response["runtime"]["userId"], ADMIN);
    assert_eq!(
        response["runtime"]["roots"],
        json!([std::fs::canonicalize(dir.path()).unwrap()])
    );
    let before = w
        .scalar("SELECT value FROM settings WHERE key = 'security.companionMaintenance'")
        .await;
    let (status, _, kind) = w
        .call_json(
            "PUT",
            "/api/settings/companion-maintenance",
            &admin,
            &json!({"enabled": true, "roots": [target]}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'security.companionMaintenance'")
            .await,
        before
    );
    // A short link to a directory whose canonical path exceeds 2000 characters
    // passes the request schema but not `set`'s boot schema: refused, nothing
    // written, and GET still parses the stored value.
    let mut deep = std::fs::canonicalize(dir.path()).unwrap();
    while deep.as_os_str().len() <= 2000 {
        deep.push("d".repeat(200));
    }
    std::fs::create_dir_all(&deep).unwrap();
    let link = dir.path().join("deep");
    symlink(&deep, &link).unwrap();
    let (status, response, kind) = w
        .call_json(
            "PUT",
            "/api/settings/companion-maintenance",
            &admin,
            &json!({"roots": [link]}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));
    assert_eq!(
        response["error"],
        "Choose valid existing directories and runtime options"
    );
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'security.companionMaintenance'")
            .await,
        before
    );
    let (status, _, _, _) = w
        .call("GET", "/api/settings/companion-maintenance", &admin)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, response, kind) = w
        .call_json(
            "POST",
            "/api/settings/companion-maintenance/test",
            &admin,
            &json!({}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, None));
    assert_eq!(
        response["error"],
        "Maintenance runtime is unavailable; check saved scope and host prerequisites"
    );
}

/// Item C4 (d9d25684) review: a credential binding is authorized and read
/// from one vault row; its allowed tools refuse or admit the readiness check.
#[tokio::test]
async fn readiness_credentials_follow_the_vault_row_acl() {
    let (_pg, pool) = start().await;
    let home = tempfile::tempdir().unwrap();
    let home_dir = home.path().to_str().unwrap().to_owned();
    let w = World::new(
        pool,
        &[
            ("MASTER_KEY", "vault-test-master-key-0123456789abcdef"),
            ("HOME", &home_dir),
        ],
    );
    seed(&w).await;
    w.session("tok-acl-admin", ADMIN, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer tok-acl-admin")];
    let (status, created, kind) = w
        .call_json(
            "POST",
            "/api/vault",
            &admin,
            &json!({"name": "probe-key", "value": "s3", "credentialType": "api_key", "allowedTools": ["execution-environment"]}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{created}");
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let uri = "/api/settings/execution-environments/acl-probe";
    let profile = json!({"id": "acl-probe", "name": "Probe", "userId": ADMIN, "backend": "host", "roots": [root],
        "credentials": [{"variable": "PROBE_TOKEN", "secret": "probe-key"}]});
    let (status, response, kind) = w.call_json("PUT", uri, &admin, &profile).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    let test = format!("{uri}/test");
    let (_, ready, _) = w.call_json("POST", &test, &admin, &json!({})).await;
    assert_eq!(ready["status"], "ready", "{ready}");
    let id = created["id"].as_str().unwrap();
    let (status, patched, _) = w
        .call_json(
            "PATCH",
            &format!("/api/vault/{id}"),
            &admin,
            &json!({"allowedAgents": ["other-agent"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    let (status, refused, kind) = w.call_json("POST", &test, &admin, &json!({})).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{refused}");
    assert_eq!(refused["status"], "unreachable", "{refused}");
    assert!(
        refused["summary"]
            .as_str()
            .unwrap()
            .contains("not permitted for execution environments")
    );
}

/// Item C4 (d9d25684): the readiness check of an enabled host environment
/// and the write probe of an enabled maintenance runtime run natively, in
/// the saved folder, and leave no probe file behind.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn enabled_runtime_probes_run_natively() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("tok-probe-admin", ADMIN, 3_600_000, 0).await;
    let admin = [("authorization", "Bearer tok-probe-admin")];
    let dir = tempfile::tempdir().unwrap();
    // Both shell probes must treat quotes and shell syntax as path data.
    let quoted = dir.path().join("scope ' with spaces ; $(false)");
    std::fs::create_dir(&quoted).unwrap();
    let root = std::fs::canonicalize(&quoted).unwrap();
    let uri = "/api/settings/execution-environments/qa-probe";
    let profile = json!({"id": "qa-probe", "name": "Probe", "userId": ADMIN, "backend": "host", "roots": [root]});
    let (status, response, kind) = w.call_json("PUT", uri, &admin, &profile).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    let test = format!("{uri}/test");
    let (status, ready, kind) = w.call_json("POST", &test, &admin, &json!({})).await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{ready}");
    assert_eq!(ready["status"], "ready", "{ready}");
    assert_eq!(
        ready["summary"],
        "Execution and project access work. Account and runtime checks are listed below."
    );
    let names: Vec<&str> = ready["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "Connected credentials",
            "Execution",
            "Project files",
            "GitHub login (optional)"
        ]
    );
    assert_eq!(ready["checks"][2]["passed"], true);
    assert!(ready.get("inventory").is_none() && ready.get("result").is_none());
    // Node's `command ? … : undefined`: an empty command runs no check.
    let (_, empty, _) = w
        .call_json("POST", &test, &admin, &json!({"command": ""}))
        .await;
    assert_eq!(empty["status"], "ready", "{empty}");
    assert_eq!(empty["checks"], ready["checks"]);
    assert!(empty.get("result").is_none());
    let (_, passing, _) = w
        .call_json(
            "POST",
            &test,
            &admin,
            &json!({"command": "printf probe-out"}),
        )
        .await;
    assert_eq!(passing["status"], "ready");
    assert_eq!(
        passing["result"],
        json!({"exitCode": 0, "stdout": "probe-out", "stderr": "", "timedOut": false})
    );
    let (_, failing, _) = w
        .call_json("POST", &test, &admin, &json!({"command": "false"}))
        .await;
    assert_eq!(failing["status"], "check_failed", "{failing}");
    assert_eq!(failing["checks"][4]["name"], "Your runtime check");
    assert_eq!(failing["result"]["exitCode"], 1);
    let (status, refused, kind) = w
        .call_json(
            "POST",
            &test,
            &admin,
            &json!({"command": "printf out; false"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{refused}");
    assert_eq!(refused["status"], "unreachable", "{refused}");
    assert!(
        refused["summary"]
            .as_str()
            .unwrap()
            .contains("Shell command rejected")
    );
    assert!(refused.get("result").is_none());
    let started = Instant::now();
    let (status, failing, kind) = w
        .call_json(
            "POST",
            &test,
            &admin,
            &json!({"command": "sh -c 'printf out; printf err >&2; exit 7'"}),
        )
        .await;
    eprintln!(
        "native readiness with failed custom check: {:?}",
        started.elapsed()
    );
    assert_eq!((status, kind), (StatusCode::OK, None), "{failing}");
    assert_eq!(failing["status"], "check_failed", "{failing}");
    assert_eq!(
        failing["result"],
        json!({"exitCode": 7, "stdout": "out", "stderr": "err", "timedOut": false})
    );
    let (status, bounded, kind) = w
        .call_json(
            "POST",
            &test,
            &admin,
            &json!({"command": "printf '%08001d' 0"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{bounded}");
    assert_eq!(bounded["status"], "ready");
    assert_eq!(bounded["result"]["stdout"], "0".repeat(8000));
    // A body of another shape is the route schema's 422, natively.
    let (status, _, kind) = w
        .call_json("POST", &test, &admin, &json!({"command": 5}))
        .await;
    assert_eq!((status, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));

    let (status, response, kind) = w
        .call_json(
            "PUT",
            "/api/settings/companion-maintenance",
            &admin,
            &json!({"enabled": true, "roots": [root], "hostServices": true}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{response}");
    let (status, probe, kind) = w
        .call_json(
            "POST",
            "/api/settings/companion-maintenance/test",
            &admin,
            &json!({}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{probe}");
    assert_eq!(
        probe,
        json!({
            "passed": true,
            "exitCode": 0,
            "summary": "Maintenance runtime launched and wrote to the approved directory.",
            "capabilities": {"hostServices": true, "sshAgent": false, "activation": false},
        })
    );
    assert_eq!(
        std::fs::read_dir(&root).unwrap().count(),
        0,
        "probe files left behind"
    );
}

async fn assert_settings_secret_invalid_values(w: &World, admin: &[(&str, &str)]) {
    for value in [Value::Null, json!(1), json!(false), json!([]), json!({})] {
        let (status, body, kind) = w
            .call_json(
                "PUT",
                "/api/settings/litellm.apiKey",
                admin,
                &json!({"value": value}),
            )
            .await;
        assert_eq!(
            (status, body, kind),
            (
                StatusCode::OK,
                json!({"error": "Secret value must be a string"}),
                None
            )
        );
    }
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM vault")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM settings WHERE key = 'litellm.apiKey'")
            .await
            .as_deref(),
        Some("0")
    );
}

async fn assert_settings_secret_counts(w: &World, accesses: i64, created: i64, updated: i64) {
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT access_count::bigint,
            (SELECT count(*) FROM audit_log WHERE action = 'credential_accessed'),
            (SELECT count(*) FROM audit_log WHERE action = 'credential_created'),
            (SELECT count(*) FROM audit_log WHERE action = 'credential_updated')
         FROM vault WHERE name = 'litellm_api_key' AND user_id = 'system'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(counts, (accesses, accesses, created, updated));
}

async fn assert_settings_secret_reads(w: &World, admin: &[(&str, &str)]) {
    for (index, uri) in [
        "/api/settings/litellm.apiKey",
        "/api/settings/category/litellm",
        "/api/settings",
    ]
    .iter()
    .enumerate()
    {
        let (status, body, kind, _) = w.call("GET", uri, admin).await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{uri}");
        assert!(!body.to_string().contains("qa-settings-first"), "{uri}");
        if index == 0 {
            assert_eq!(body["value"], json!("••••••••"));
        }
        assert_settings_secret_counts(w, i64::try_from(index + 2).unwrap(), 1, 0).await;
    }
}

#[tokio::test]
async fn settings_secret_lifecycle_counts_access_and_keeps_empty_update_ciphertext() {
    // Synthetic key and values belong only to this disposable database.
    const MASTER: &str = "vault-test-master-key-0123456789abcdef";
    let (_pg, pool) = start().await;
    let home = tempfile::tempdir().unwrap();
    let w = World::new(
        pool.clone(),
        &[
            ("MASTER_KEY", MASTER),
            ("HOME", home.path().to_str().unwrap()),
        ],
    );
    seed(&w).await;
    w.session("settings-secret-admin", ADMIN, 3_600_000, 0)
        .await;
    let admin = [("authorization", "Bearer settings-secret-admin")];
    let keys = octipus_security::vault::VaultKeys::new(MASTER).unwrap();
    let started = Instant::now();

    assert_settings_secret_invalid_values(&w, &admin).await;

    let (status, body, kind) = w
        .call_json(
            "PUT",
            "/api/settings/litellm.apiKey",
            &admin,
            &json!({"value": "qa-settings-first"}),
        )
        .await;
    assert_eq!(
        (status, body, kind),
        (
            StatusCode::OK,
            json!({"success": true, "key": "litellm.apiKey"}),
            None
        )
    );
    let id = w.scalar("SELECT id::text FROM vault WHERE user_id = 'system' AND name = 'litellm_api_key' AND scope = 'system'").await.unwrap();
    assert_eq!(vault_plain(&w, &keys, &id).await.0, "qa-settings-first");
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'litellm.apiKey'")
            .await
            .as_deref(),
        Some("litellm_api_key")
    );
    assert_settings_secret_counts(&w, 1, 1, 0).await;

    assert_settings_secret_reads(&w, &admin).await;

    // Empty update changes metadata/settings, preserving the existing secret.
    let before = w.scalar("SELECT encrypted_value || ':' || encryption_iv || ':' || encryption_auth_tag FROM vault WHERE name = 'litellm_api_key'").await;
    let (status, body, kind) = w
        .call_json(
            "PUT",
            "/api/settings/litellm.apiKey",
            &admin,
            &json!({"value": ""}),
        )
        .await;
    assert_eq!(
        (status, body["success"].clone(), kind),
        (StatusCode::OK, json!(true), None)
    );
    assert_eq!(w.scalar("SELECT encrypted_value || ':' || encryption_iv || ':' || encryption_auth_tag FROM vault WHERE name = 'litellm_api_key'").await, before);
    assert_eq!(vault_plain(&w, &keys, &id).await.0, "qa-settings-first");
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM vault WHERE name = 'litellm_api_key'")
            .await
            .as_deref(),
        Some("1")
    );
    assert_settings_secret_counts(&w, 5, 1, 1).await;

    let (status, body, kind) = w
        .call_json(
            "POST",
            "/api/settings/litellm.apiKey/reset",
            &admin,
            &json!({}),
        )
        .await;
    assert_eq!(
        (status, body, kind),
        (
            StatusCode::OK,
            json!({"success": true, "key": "litellm.apiKey", "value": ""}),
            None
        )
    );
    assert_eq!(vault_plain(&w, &keys, &id).await.0, "qa-settings-first");
    assert_settings_secret_counts(&w, 6, 1, 1).await;
    assert_eq!(
        w.scalar("SELECT value FROM settings WHERE key = 'litellm.apiKey'")
            .await
            .as_deref(),
        Some("")
    );
    eprintln!(
        "settings secret lifecycle (8 writes/reset, 3 reads): {:?}",
        started.elapsed()
    );
}

/// A percent in a revoked key reaches native validation, and so does an
/// IPv6 zone in an address list (item c6c64a58).
#[tokio::test]
async fn settings_percent_values_are_checked_natively() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("settings-percent-admin", ADMIN, 3_600_000, 0)
        .await;
    let admin = [("authorization", "Bearer settings-percent-admin")];
    let valid = format!("ed25519:{}", "ab".repeat(32));
    let (status, body, kind) = w
        .call_json(
            "PUT",
            "/api/settings/plugins.revokedKeys",
            &admin,
            &json!({"value": [valid]}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body, json!({"success": true, "key": "plugins.revokedKeys"}));
    let before = settings_rows(&w.pool).await;
    let audit_query = "SELECT count(*)::text FROM audit_log WHERE action = 'settings_changed'";
    let audits = w.scalar(audit_query).await;
    let started = Instant::now();
    let error = "Invalid value for plugins.revokedKeys: a key id, ed25519:<64 hex>";

    for invalid in [
        json!(["%"]),
        json!(["ed25519:%41"]),
        json!([valid, "ed25519:%41"]),
        json!(["ed25519:%41", valid]),
        json!([format!("ed25519:{}", "a".repeat(63))]),
        json!([format!("ed25519:{}", "a".repeat(65))]),
        json!([valid.to_uppercase()]),
    ] {
        for (uri, request, want) in [
            (
                "/api/settings/plugins.revokedKeys",
                json!({"value": invalid}),
                json!({"error": error}),
            ),
            (
                "/api/settings/batch",
                json!({"settings": {"plugins.revokedKeys": invalid}}),
                json!({"updated": [], "errors": {"plugins.revokedKeys": error}}),
            ),
        ] {
            let (status, body, kind) = w.call_json("PUT", uri, &admin, &request).await;
            assert_eq!((status, kind), (StatusCode::OK, None), "{uri} {request}");
            assert_eq!(body, want, "{uri} {request}");
        }
    }
    eprintln!(
        "settings revoked-key validation (14 API requests): {:?}",
        started.elapsed()
    );

    assert_eq!(settings_rows(&w.pool).await, before);
    assert_eq!(w.scalar(audit_query).await, audits);
    let (_, body, kind, _) = w
        .call("GET", "/api/settings/plugins.revokedKeys", &admin)
        .await;
    assert_eq!((body["value"].clone(), kind), (json!([valid]), None));

    for key in ["security.trustedProxies", "federation.lanCidrs"] {
        for (uri, request, want) in [
            (
                format!("/api/settings/{key}"),
                json!({"value": ["fe80::1%eth0"]}),
                json!({"success": true, "key": key}),
            ),
            (
                "/api/settings/batch".to_owned(),
                json!({"settings": {"logging.level": "warn", key: ["fe80::1%_x"]}}),
                json!({"updated": ["logging.level"], "errors": {key: format!("Invalid value for {key}: {}", if key == "federation.lanCidrs" {
                    "must be an IP address or a CIDR range (e.g. 192.168.1.0/24)"
                } else {
                    "must be an IP address or CIDR range (e.g. 127.0.0.1, 10.0.0.0/8, fd00::/8)"
                })}}),
            ),
        ] {
            let (status, body, kind) = w.call_json("PUT", &uri, &admin, &request).await;
            assert_eq!(
                (status, kind),
                (StatusCode::OK, None),
                "{uri} {request} {body}"
            );
            assert_eq!(body, want, "{uri} {request}");
        }
    }
}

/// Mounted aliases share personal removal, while other users retain access.
/// A failed upstream reload must leave the front's cached snapshot intact.
#[tokio::test]
async fn mounted_skill_aliases_are_user_scoped_and_failed_reload_preserves_snapshot() {
    let (home, _pg, w) = mounted_skill_world().await;
    let canonical = "external:agents-user:qa-mounted:SKILL";
    let alias = "external:codex-user:.system:qa-mounted:SKILL";
    let alice = [("authorization", "Bearer mounted-alice")];
    let bob = [("authorization", "Bearer mounted-bob")];
    let admin = [("authorization", "Bearer mounted-admin")];
    let canonical_path = format!("/api/skills/{canonical}");
    let alias_path = format!("/api/skills/{alias}");
    let (status, _, _, _) = w.call("GET", &alias_path, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for path in [&canonical_path, &alias_path] {
        let (status, body, kind, _) = w.call("GET", path, &alice).await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
        assert_eq!(body["id"], canonical);
        assert_eq!(body["name"], "QA mounted");
        assert_eq!(body["sources"].as_array().unwrap().len(), 2);
    }
    let (status, body, _, _) = w.call("GET", "/api/skills", &alice).await;
    assert_eq!(status, StatusCode::OK);
    let mounted: Vec<_> = body["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["id"] == canonical)
        .collect();
    assert_eq!(mounted.len(), 1);
    assert_eq!(mounted[0]["mounted"], true);
    assert_eq!(mounted[0]["removeOnly"], true);

    let topic = json!({"skillId": alias, "topic": "qa-mounted"});
    let (status, _, _) = w
        .call_json("POST", "/api/skills/topics", &alice, &topic)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body, _) = w
        .call_json("POST", "/api/skills/topics", &admin, &topic)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body, _) = w
        .call_json(
            "POST",
            "/api/skills/topics",
            &admin,
            &json!({"skillId": canonical, "topic": "qa-mounted"}),
        )
        .await;
    assert_eq!(body["error"], "Assignment already exists");

    // Exercise the warm native read path, recording elapsed time without a
    // machine-speed assertion. Every response must retain the canonical id.
    let begin = Instant::now();
    for _ in 0..20 {
        let (status, body, kind, _) = w.call("GET", &alias_path, &bob).await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(body["id"], canonical);
    }
    eprintln!(
        "mounted alias: 20 warm native GETs in {:?}",
        begin.elapsed()
    );

    for location in [
        ".agents/skills/qa-mounted",
        ".codex/skills/.system/qa-mounted",
    ] {
        std::fs::remove_file(home.path().join(location).join("SKILL.md")).unwrap();
    }
    let (status, _, kind, _) = w.call("POST", "/api/skills/reload-mounted", &admin).await;
    assert_eq!(
        (status, kind),
        (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
    );
    let (status, body, _, _) = w.call("GET", &alias_path, &bob).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "QA mounted");

    let (status, body, kind, _) = w.call("DELETE", &alias_path, &alice).await;
    assert_eq!(
        (status, kind, body),
        (
            StatusCode::OK,
            None,
            json!({"deleted": true, "removal": "personal"})
        )
    );
    for path in [&canonical_path, &alias_path] {
        let (status, _, _, _) = w.call("GET", path, &alice).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body, _, _) = w.call("GET", path, &bob).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], canonical);
    }
    let (status, body, _, _) = w.call("GET", "/api/skills", &alice).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["id"] != canonical)
    );
    let hidden = w.scalar(&format!(
        "SELECT count(*)::text FROM hidden_skills WHERE user_id = '{ALICE}' AND skill_id IN ('{canonical}', '{alias}')"
    )).await;
    assert_eq!(hidden.as_deref(), Some("2"));
}

/// Elysia serves `/api/skills/reload-mounted/` as the same route; after
/// Node's 200 on that form the front must rescan too, or it keeps serving
/// the old mounted file while Node shows the new one.
#[tokio::test]
async fn slash_form_reload_refreshes_the_mounted_snapshot() {
    // A stand-in Node that accepts every request.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let ok = Router::new().fallback(|| async { axum::Json(json!({"reloaded": 1})) });
        axum::serve(listener, ok).await.unwrap();
    });
    let (home, _pg, w) = mounted_skill_world().await;
    let w = World::with_upstream(
        w.pool,
        &[("HOME", home.path().to_str().unwrap())],
        &upstream,
    );
    let admin = [("authorization", "Bearer mounted-admin")];
    let path = "/api/skills/external:agents-user:qa-mounted:SKILL";
    let (status, body, _, _) = w.call("GET", path, &admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "QA mounted");
    std::fs::write(
        home.path().join(".agents/skills/qa-mounted/SKILL.md"),
        "---\nname: QA changed\ndescription: Changed after mount\n---\nBody\n",
    )
    .unwrap();
    let (status, _, kind, _) = w.call("POST", "/api/skills/reload-mounted/", &admin).await;
    assert_eq!((status, kind), (StatusCode::OK, Some(RouteKind::Proxied)));
    let (status, body, _, _) = w.call("GET", path, &admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "QA changed");
}

async fn mounted_skill_world() -> (tempfile::TempDir, Pg, World) {
    let home = tempfile::tempdir().unwrap();
    for location in [
        ".agents/skills/qa-mounted",
        ".codex/skills/.system/qa-mounted",
    ] {
        let bundle = home.path().join(location);
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(
            bundle.join("SKILL.md"),
            "---\nname: QA mounted\ndescription: Isolated mounted fixture\n---\nBody\n",
        )
        .unwrap();
    }
    let (pg, pool) = start().await;
    let w = World::new(pool, &[("HOME", home.path().to_str().unwrap())]);
    seed(&w).await;
    for (token, user) in [
        ("mounted-alice", ALICE),
        ("mounted-bob", BOB),
        ("mounted-admin", ADMIN),
    ] {
        w.session(token, user, 3_600_000, 0).await;
    }
    (home, pg, w)
}

#[tokio::test]
async fn non_200_mounted_reload_preserves_snapshot_until_node_accepts() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU16, Ordering};

    let status = Arc::new(AtomicU16::new(403));
    let upstream_status = status.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move || {
            let code = upstream_status.load(Ordering::SeqCst);
            async move {
                (
                    StatusCode::from_u16(code).unwrap(),
                    axum::Json(json!({"upstreamStatus": code})),
                )
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let (home, _pg, w) = mounted_skill_world().await;
    let w = World::with_upstream(
        w.pool,
        &[("HOME", home.path().to_str().unwrap())],
        &upstream,
    );
    let admin = [("authorization", "Bearer mounted-admin")];
    let path = "/api/skills/external:agents-user:qa-mounted:SKILL";
    let (code, body, _, _) = w.call("GET", path, &admin).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["name"], "QA mounted");
    std::fs::write(
        home.path().join(".agents/skills/qa-mounted/SKILL.md"),
        "---\nname: QA accepted\ndescription: Changed file\n---\nBody\n",
    )
    .unwrap();

    // A transport-successful response is insufficient: only Node's exact
    // 200 acknowledges a completed reload. Exercise both loose path forms.
    for code in [403, 500, 201] {
        status.store(code, Ordering::SeqCst);
        for reload in ["/api/skills/reload-mounted", "/api/skills/reload-mounted/"] {
            let (actual, body, kind, _) = w.call("POST", reload, &admin).await;
            assert_eq!(actual.as_u16(), code);
            assert_eq!(kind, Some(RouteKind::Proxied));
            assert_eq!(body["upstreamStatus"], code);
            let (actual, body, _, _) = w.call("GET", path, &admin).await;
            assert_eq!(actual, StatusCode::OK);
            assert_eq!(body["name"], "QA mounted");
        }
    }

    status.store(200, Ordering::SeqCst);
    let (code, _, kind, _) = w.call("POST", "/api/skills/reload-mounted", &admin).await;
    assert_eq!((code, kind), (StatusCode::OK, Some(RouteKind::Proxied)));
    let (code, body, _, _) = w.call("GET", path, &admin).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["name"], "QA accepted");
    server.abort();
}

#[tokio::test]
async fn mounted_reload_promotes_remaining_source_and_removes_old_alias() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(|| async { axum::Json(json!({"reloaded": 1})) });
        axum::serve(listener, app).await.unwrap();
    });
    let (home, _pg, w) = mounted_skill_world().await;
    let w = World::with_upstream(
        w.pool,
        &[("HOME", home.path().to_str().unwrap())],
        &upstream,
    );
    let admin = [("authorization", "Bearer mounted-admin")];
    let canonical = "/api/skills/external:agents-user:qa-mounted:SKILL";
    let alias = "/api/skills/external:codex-user:.system:qa-mounted:SKILL";
    let (code, body, _, _) = w.call("GET", alias, &admin).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["id"], "external:agents-user:qa-mounted:SKILL");
    assert_eq!(body["sources"].as_array().unwrap().len(), 2);

    std::fs::remove_file(home.path().join(".agents/skills/qa-mounted/SKILL.md")).unwrap();
    // Filesystem changes remain invisible until the successful Node reload.
    let (code, body, _, _) = w.call("GET", canonical, &admin).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["sources"].as_array().unwrap().len(), 2);
    let (code, _, kind, _) = w.call("POST", "/api/skills/reload-mounted/", &admin).await;
    assert_eq!((code, kind), (StatusCode::OK, Some(RouteKind::Proxied)));

    let (code, body, kind, _) = w.call("GET", canonical, &admin).await;
    assert_eq!((code, kind), (StatusCode::NOT_FOUND, None), "{body}");
    let (code, body, kind, _) = w.call("GET", alias, &admin).await;
    assert_eq!((code, kind), (StatusCode::OK, None));
    assert_eq!(body["id"], "external:codex-user:.system:qa-mounted:SKILL");
    assert_eq!(body["sources"].as_array().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn mounted_reload_accepts_empty_snapshot_and_rediscovers_returning_sources() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(|| async { axum::Json(json!({"reloaded": 0})) });
        axum::serve(listener, app).await.unwrap();
    });
    let (home, _pg, w) = mounted_skill_world().await;
    let w = World::with_upstream(
        w.pool,
        &[("HOME", home.path().to_str().unwrap())],
        &upstream,
    );
    let admin = [("authorization", "Bearer mounted-admin")];
    let canonical = "/api/skills/external:agents-user:qa-mounted:SKILL";
    let alias = "/api/skills/external:codex-user:.system:qa-mounted:SKILL";
    let (code, body, _, _) = w.call("GET", alias, &admin).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["sources"].as_array().unwrap().len(), 2);

    // Both bundles become invalid rather than disappearing from disk.
    // A successful reload with no discovered skills must clear the old map.
    for location in [
        ".agents/skills/qa-mounted",
        ".codex/skills/.system/qa-mounted",
    ] {
        std::fs::write(
            home.path().join(location).join("SKILL.md"),
            "---\nname: Invalid\ndescription: d\nx: !!bool yes\n---\nBody",
        )
        .unwrap();
    }
    let (code, body, _, _) = w.call("GET", alias, &admin).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["name"], "QA mounted");
    let (code, body, kind, _) = w.call("POST", "/api/skills/reload-mounted/", &admin).await;
    assert_eq!((code, kind), (StatusCode::OK, Some(RouteKind::Proxied)));
    assert_eq!(body, json!({"reloaded": 0}));
    for path in [canonical, alias] {
        let (code, body, kind, _) = w.call("GET", path, &admin).await;
        assert_eq!((code, kind), (StatusCode::NOT_FOUND, None), "{body}");
    }
    let (code, body, _, _) = w.call("GET", "/api/skills", &admin).await;
    assert_eq!(code, StatusCode::OK);
    assert!(body["skills"].as_array().unwrap().iter().all(|s| {
        s["id"] != "external:agents-user:qa-mounted:SKILL"
            && s["id"] != "external:codex-user:.system:qa-mounted:SKILL"
    }));

    // Reappearance restores canonical/alias resolution on the next reload.
    for location in [
        ".agents/skills/qa-mounted",
        ".codex/skills/.system/qa-mounted",
    ] {
        std::fs::write(
            home.path().join(location).join("SKILL.md"),
            "---\nname: Returned\ndescription: Restored fixture\n---\nBody",
        )
        .unwrap();
    }
    let (code, _, kind, _) = w.call("POST", "/api/skills/reload-mounted", &admin).await;
    assert_eq!((code, kind), (StatusCode::OK, Some(RouteKind::Proxied)));
    for path in [canonical, alias] {
        let (code, body, kind, _) = w.call("GET", path, &admin).await;
        assert_eq!((code, kind), (StatusCode::OK, None), "{body}");
        assert_eq!(body["id"], "external:agents-user:qa-mounted:SKILL");
        assert_eq!(body["name"], "Returned");
        assert_eq!(body["sources"].as_array().unwrap().len(), 2);
    }
    server.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one isolated database and ordered write/read assertions
async fn skill_patch_preserves_locks_and_rejected_writes_are_atomic() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("skills-write-web", ALICE, 3_600_000, 0).await;
    w.session("skills-write-bob", BOB, 3_600_000, 0).await;
    let api = format!("octi_{}", "z".repeat(43));
    w.exec(&format!(
        "INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes) VALUES
         ('{ALICE}', 'qa-write', '{}', 'octi_z', '{{}}');
         INSERT INTO skills (id, name, description, user_id, owner_edited_at,
                             description_embedding, description_hash, principles) VALUES
         ('qa-lock', 'Original', 'Description', '{ALICE}', '2020-01-02T03:04:05Z',
          array_fill(0.5::real, ARRAY[768])::vector, 'before-hash', '[\"keep\"]');",
        hash_api_token(&api)
    ))
    .await;
    let token = format!("Bearer {api}");
    let auth = [("authorization", token.as_str())];
    let web = [("authorization", "Bearer skills-write-web")];
    let bob = [("authorization", "Bearer skills-write-bob")];
    let uri = "/api/skills/qa-lock";
    let before = w
        .scalar("SELECT row_to_json(s)::text FROM skills s WHERE id = 'qa-lock'")
        .await;

    // Every typed field rejects invalid JSON without touching any column,
    // including the embedding, timestamp and owner lock.
    let mut invalid = Vec::new();
    for field in [
        "name",
        "description",
        "category",
        "content",
        "principles",
        "bestPractices",
        "antiPatterns",
        "frameworks",
    ] {
        invalid.push(json!({(field): null}));
    }
    for field in ["principles", "bestPractices", "antiPatterns", "frameworks"] {
        invalid.push(json!({(field): ["ok", 1]}));
    }
    for body in invalid {
        let (status, got, kind) = w.call_json("PATCH", uri, &web, &body).await;
        assert_eq!(
            (status, got, kind),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error": "Invalid request data"}),
                None
            ),
            "{body}"
        );
    }
    for (body, error) in [
        (
            json!({"description": " \u{feff}"}),
            "description must not be empty",
        ),
        (json!({"category": "\t\n"}), "category must not be empty"),
        (
            json!({"ownerEditedAt": null, "isSystem": true}),
            "Provide at least one skill field to update",
        ),
    ] {
        let (status, got, kind) = w.call_json("PATCH", uri, &web, &body).await;
        assert_eq!(
            (status, got, kind),
            (StatusCode::BAD_REQUEST, json!({"error": error}), None)
        );
    }
    let (status, got, kind) = w
        .call_json("PATCH", uri, &bob, &json!({"content": "stolen"}))
        .await;
    assert_eq!(
        (status, got, kind),
        (
            StatusCode::FORBIDDEN,
            json!({"error": "Not authorized to update this skill"}),
            None
        )
    );
    assert_eq!(
        w.scalar("SELECT row_to_json(s)::text FROM skills s WHERE id = 'qa-lock'")
            .await,
        before
    );

    // Empty content and arrays clear those fields; omitted columns survive.
    // Attempts to forge ownership, timestamps and system status are ignored.
    let (status, got, kind) = w
        .call_json(
            "PATCH",
            uri,
            &auth,
            &json!({
                "name": "Original", "description": "Description", "content": "",
                "principles": [], "bestPractices": ["", " duplicate ", " duplicate "],
                "antiPatterns": [], "frameworks": ["框架"],
                "id": "stolen", "userId": BOB, "isSystem": true, "ownerEditedAt": null
            }),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(got["id"], "qa-lock");
    assert_eq!(got["userId"], ALICE);
    assert_eq!(got["isSystem"], false);
    assert_eq!(got["ownerEditedAt"], "2020-01-02T03:04:05.000Z");
    assert_eq!(got["principles"], json!([]));
    assert_eq!(
        got["bestPractices"],
        json!(["", " duplicate ", " duplicate "])
    );
    assert_eq!(got["antiPatterns"], json!([]));
    assert_eq!(got["frameworks"], json!(["框架"]));
    assert_eq!(got["content"], "");
    assert_eq!(got["descriptionHash"], "before-hash");
    assert_eq!(got["descriptionEmbedding"].as_array().unwrap().len(), 768);

    // A changed name resets both embedding columns while preserving the lock.
    let (status, got, kind) = w
        .call_json("PATCH", uri, &auth, &json!({"name": " Renamed "}))
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(got["name"], " Renamed ");
    assert_eq!(got["description"], "Description");
    assert_eq!(got["ownerEditedAt"], "2020-01-02T03:04:05.000Z");
    assert_eq!(got["descriptionEmbedding"], Value::Null);
    assert_eq!(got["descriptionHash"], Value::Null);
    let (status, got, kind) = w
        .call_json("PATCH", uri, &web, &json!({"content": "owner edit"}))
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let stamp = got["ownerEditedAt"].as_str().unwrap().to_owned();
    assert_ne!(stamp, "2020-01-02T03:04:05.000Z");

    // Fixed workload, isolated DB, no latency threshold that could flake.
    let started = Instant::now();
    for index in 0..16 {
        let (status, got, kind) = w
            .call_json(
                "PATCH",
                uri,
                &auth,
                &json!({"content": format!("agent edit {index}")}),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(got["content"], format!("agent edit {index}"));
        assert_eq!(got["ownerEditedAt"], stamp);
    }
    eprintln!(
        "skills PATCH benchmark: 16 authenticated DB-backed requests in {:?}",
        started.elapsed()
    );

    // Create strips server-owned properties as well.
    let (status, got, kind) = w
        .call_json(
            "POST",
            "/api/skills",
            &auth,
            &json!({
                "id": "qa-forged-create", "name": "", "description": "",
                "userId": BOB, "isSystem": true, "ownerEditedAt": "2000-01-01T00:00:00Z",
                "descriptionEmbedding": [1], "descriptionHash": "forged"
            }),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(got["name"], "");
    assert_eq!(got["description"], "");
    assert_eq!(got["userId"], ALICE);
    assert_eq!(got["isSystem"], false);
    assert_eq!(got["ownerEditedAt"], Value::Null);
    assert_eq!(got["descriptionEmbedding"], Value::Null);
    assert_eq!(got["descriptionHash"], Value::Null);
}

#[tokio::test]
async fn skill_patch_embedding_exponents_match_node_driver_json() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("skills-exponents", ALICE, 3_600_000, 0).await;
    // Include float32 extremes, exponent notation, signed zero, and ordinary
    // values. Read pgvector's own text, then run Node's real Drizzle converter.
    w.exec(&format!(
        "INSERT INTO skills (id, name, description, user_id, description_embedding, description_hash)
         VALUES ('qa-exponents', 'N', 'D', '{ALICE}',
         (SELECT array_agg(v)::vector FROM generate_series(1, 96) AS n
          CROSS JOIN unnest(ARRAY[1e-7::real, -2.5e-8::real, 1e20::real,
          1.40129846e-45::real, 3.4028235e38::real, -0.0::real, 0.5::real, -1.0::real]) AS v),
         'exponent-hash');"
    )).await;
    let raw = w
        .scalar("SELECT description_embedding::text FROM skills WHERE id = 'qa-exponents'")
        .await
        .unwrap();
    assert!(
        raw.contains('e'),
        "fixture must exercise exponent notation: {raw}"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let out = Command::new("node")
        .current_dir(root)
        .args(["--import", "tsx", "--input-type=module", "-e",
            "import {vector} from './src/db/schema/embeddings.ts'; const column = vector('qa').build({}); process.stdout.write(JSON.stringify(column.mapFromDriverValue(process.argv[1])));"])
        .arg(&raw)
        .output()
        .expect("Node reference needs node and root tsx dependencies");
    assert!(
        out.status.success(),
        "Node vector reference exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let expected: Value = serde_json::from_slice(&out.stdout).unwrap();
    let (status, got, kind) = w
        .call_json(
            "PATCH",
            "/api/skills/qa-exponents",
            &[("authorization", "Bearer skills-exponents")],
            &json!({"content": "keep embedding"}),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(expected.as_array().unwrap().len(), 768);
    assert_eq!(got["descriptionEmbedding"], expected);
    assert_eq!(got["descriptionHash"], "exponent-hash");
}

#[tokio::test]
async fn qa_memory_chain_cap_cycle_and_tenant_boundary() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    w.session("history-qa", ALICE, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer history-qa")];
    // Unique deterministic ids, strictly ordered timestamps, isolated database.
    w.exec(&format!(
        "INSERT INTO memories (id, user_id, fact_type, content, embedding, embedding_version, updated_at)
         SELECT md5('history-qa-' || i)::uuid, '{ALICE}', 'profile', i::text, '[1,0,0]', 'qa',
                timestamptz '2000-01-01' + i * interval '1 second'
         FROM generate_series(1, 502) i;
         UPDATE memories SET superseded_by = md5('history-qa-' || (content::int + 1))::uuid
         WHERE content::int < 66;"
    )).await;
    let id = w
        .scalar("SELECT id::text FROM memories WHERE content = '66'")
        .await
        .unwrap();
    let path = format!("/api/memory/{id}/chain");
    let (status, body, kind, _) = w.call("GET", &path, &auth).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    let chain = body["chain"].as_array().unwrap();
    assert_eq!(chain.len(), 64);
    assert_eq!(chain.first().unwrap()["content"], "66");
    assert_eq!(chain.last().unwrap()["content"], "3");

    // Corrupt cycle must remain bounded, even when no end can be reached.
    w.exec("UPDATE memories SET superseded_by = (SELECT id FROM memories WHERE content = '1') WHERE content = '66'").await;
    let (status, body, ..) = w.call("GET", &path, &auth).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["chain"].as_array().unwrap().len(), 64);

    // Foreign-owner predecessor must not be followed or exposed.
    w.exec(&format!(
        "UPDATE memories SET user_id = '{BOB}' WHERE content = '65'"
    ))
    .await;
    let (status, body, ..) = w.call("GET", &path, &auth).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["chain"].as_array().unwrap().len(), 1);

    // Actual row count proves cap and lower bound, rather than tiny fixtures.
    w.exec("UPDATE memories SET superseded_by = NULL").await;
    let (status, body, ..) = w.call("GET", "/api/memory?limit=501", &auth).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 500);
    let (status, body, ..) = w.call("GET", "/api/memory?limit=0", &auth).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["memories"][0]["content"], "502");

    // A NaN limit: Drizzle drops the `LIMIT`, every row (native).
    let (status, body, kind, _) = w.call("GET", "/api/memory?limit=abc", &auth).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(body["total"], 501);
    pool.close().await;
}

async fn swarm_spawn_attempt(
    native: &Native,
) -> (ChildStatus, Option<octipus_agent::swarm::NodeBudget>) {
    use octipus_agent::swarm::{SpawnRequest, SwarmNode, spawn_child};
    let d = native
        .swarm_config()
        .await
        .expect("snapshot")
        .level_defaults;
    let root = SwarmNode::root("r", "general", &d);
    let req = SpawnRequest {
        id: "c".into(),
        role: "research".into(),
        task_brief: "work".into(),
    };
    let seen = Arc::new(std::sync::Mutex::new(None));
    let s = Arc::clone(&seen);
    let r = spawn_child(&root, req, &d, move |n| {
        let s = Arc::clone(&s);
        async move {
            *s.lock().unwrap() = Some(n.budget());
            Ok("done".to_owned())
        }
    })
    .await;
    (r.status, seen.lock().unwrap().clone())
}

async fn swarm_spawn_budget(native: &Native) -> octipus_agent::swarm::NodeBudget {
    let (status, budget) = swarm_spawn_attempt(native).await;
    assert_eq!(status, ChildStatus::Ok);
    budget.expect("child ran")
}

/// Item 74afb27c: a `swarm.levelDefaults` change written the way Node's
/// `SettingsService.set` writes it (row, then `settings:changed`) reaches the
/// next native spawn through the front's live listener, without a restart.
#[tokio::test]
async fn settings_changed_level_defaults_reach_the_next_native_spawn() {
    let (_pg, pool) = start().await;
    let native = Native::new(pool.clone(), Env::new());
    let w = World::new(pool.clone(), &[]);

    // First spawn: the listener is up and serves the registry defaults.
    let before = swarm_spawn_budget(&native).await;
    assert_ne!(before.tokens_cap, 54_321);
    assert_ne!(before.fan_out_cap, 2);

    w.set_setting(
        "swarm.levelDefaults.agent.tokens",
        "54321",
        "number",
        json!(54_321),
    )
    .await;
    w.set_setting("swarm.levelDefaults.agent.fanOut", "2", "number", json!(2))
        .await;

    // Delivery is asynchronous; the next spawn after it carries the change.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let d = native.swarm_config().await.unwrap().level_defaults.agent;
        if d.tokens == 54_321 && d.fan_out == 2 {
            break;
        }
        assert!(Instant::now() < deadline, "settings:changed not applied");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after = swarm_spawn_budget(&native).await;
    assert_eq!(after.tokens_cap, 54_321);
    assert_eq!(after.fan_out_cap, 2);
    assert_eq!(after.wall_cap, before.wall_cap);

    // Schema boundaries, invalid stored rows, then recovery on the same
    // listener. Invalid rows use the documented Rust fallback; these writes
    // deliberately bypass the API's validation.
    for (tokens, fan_out, expected_tokens, expected_fan_out) in [
        (1_000, 20, 1_000, 20),
        (3_999, 20, 3_999, 20),
        (4_000, 20, 4_000, 20),
        (999, 21, before.tokens_cap, before.fan_out_cap),
        (12_345, 0, 12_345, 0),
    ] {
        w.set_setting(
            "swarm.levelDefaults.agent.tokens",
            &tokens.to_string(),
            "number",
            json!(tokens),
        )
        .await;
        w.set_setting(
            "swarm.levelDefaults.agent.fanOut",
            &fan_out.to_string(),
            "number",
            json!(fan_out),
        )
        .await;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let d = native.swarm_config().await.unwrap().level_defaults.agent;
            if d.tokens == expected_tokens && d.fan_out == expected_fan_out {
                break;
            }
            assert!(Instant::now() < deadline, "settings update not applied");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if expected_tokens < 4_000 {
            // Valid configuration can still be below the runtime's minimum
            // useful child budget. Refusal must not execute the worker.
            assert_eq!(
                swarm_spawn_attempt(&native).await,
                (ChildStatus::Budget, None)
            );
        } else {
            let budget = swarm_spawn_budget(&native).await;
            assert_eq!(budget.tokens_cap, expected_tokens);
            assert_eq!(budget.fan_out_cap, expected_fan_out);
            assert_eq!(budget.wall_cap, before.wall_cap);
        }
        assert_eq!(after.tokens_cap, 54_321, "prior spawn keeps its budget");
        assert_eq!(after.fan_out_cap, 2);
    }

    // Observe the hot per-spawn path without a timing threshold that would
    // depend on concurrent lane load. Each spawn has an isolated root.
    let started = Instant::now();
    for _ in 0..100 {
        let budget = swarm_spawn_budget(&native).await;
        assert_eq!(budget.tokens_cap, 12_345);
        assert_eq!(budget.fan_out_cap, 0);
    }
    eprintln!("100 live-settings spawns: {:?}", started.elapsed());
    pool.close().await;
}

// Verification must aggregate all checks, even when the response caps evidence.
#[tokio::test]
async fn verification_cap_keeps_hidden_failures_and_workspace_isolation() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("verification-alice", ALICE, 3_600_000, 0).await;
    w.session("verification-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer verification-alice")];
    let bob = [("authorization", "Bearer verification-bob")];
    let id = "90909090-9090-4090-8090-909090909090";
    w.exec(&format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
         VALUES ('{id}', '{ALICE}', '{WS_A}', 'web', 'qa-verification');"
    ))
    .await;
    let path = format!("/api/verification/{id}");
    let empty = w.call("GET", &path, &alice).await;
    assert_eq!(empty.0, StatusCode::OK, "{}", empty.1);
    assert_eq!(
        empty.1,
        json!({"sessionId":id,"verified":false,"evidence":[]})
    );
    w.exec(&format!(
        "INSERT INTO verification_evidence (session_id, kind, passed, created_at)
         SELECT '{id}', 'pre_verify', true,
             '2026-01-01T00:00:00Z'::timestamptz + n * interval '1 second'
         FROM generate_series(1,100) n;"
    ))
    .await;
    let full = w.call("GET", &path, &alice).await;
    assert_eq!(full.0, StatusCode::OK, "{}", full.1);
    assert_eq!(full.1["verified"], true);
    assert_eq!(full.1["evidence"].as_array().unwrap().len(), 100);
    w.exec(&format!(
        "INSERT INTO verification_evidence (session_id, kind, passed, created_at)
         VALUES ('{id}', 'pre_verify', false, '2025-01-01T00:00:00Z');"
    ))
    .await;
    let capped = w.call("GET", &path, &alice).await;
    assert_eq!(capped.0, StatusCode::OK, "{}", capped.1);
    assert_eq!(capped.1["verified"], false);
    let evidence = capped.1["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 100);
    assert!(evidence.iter().all(|row| row["passed"] == true));
    assert!(evidence.windows(2).all(|pair| {
        pair[0]["createdAt"].as_str().unwrap() > pair[1]["createdAt"].as_str().unwrap()
    }));
    assert_eq!(w.call("GET", &path, &[]).await.0, StatusCode::UNAUTHORIZED);
    let foreign = w.call("GET", &path, &bob).await;
    let missing = w
        .call("GET", &format!("/api/verification/{N_A1}"), &bob)
        .await;
    assert_eq!(foreign.0, StatusCode::NOT_FOUND);
    assert_eq!((foreign.0, foreign.1), (missing.0, missing.1));
    let side = [
        ("authorization", "Bearer verification-alice"),
        ("x-octipus-workspace", WS_A2),
    ];
    assert_eq!(w.call("GET", &path, &side).await.0, StatusCode::NOT_FOUND);
    let started = Instant::now();
    for _ in 0..20 {
        let result = w.call("GET", &path, &alice).await;
        assert_eq!(result.0, StatusCode::OK);
        assert_eq!(result.1, capped.1);
    }
    eprintln!(
        "20 isolated capped verification reads: {:?} (observational)",
        started.elapsed()
    );
    w.pool.close().await;
}

// Node's upsert drops an omitted `deviceName` from `SET`: the stored name stays.
#[tokio::test]
async fn push_token_refresh_without_name_keeps_stored_name() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("push-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer push-alice")];
    let token = "push-token-0123456789abcdef";
    let row =
        format!("SELECT coalesce(device_name, '<null>') FROM push_tokens WHERE token = '{token}'");
    let put = |body: Value| {
        let w = &w;
        async move {
            w.call_json("PUT", "/api/devices/push-token", &alice, &body)
                .await
        }
    };
    let named = put(json!({"token": token, "platform": "android", "deviceName": "Pixel"})).await;
    assert_eq!(named.0, StatusCode::OK, "{}", named.1);
    assert_eq!(w.scalar(&row).await.as_deref(), Some("Pixel"));
    let refresh = put(json!({"token": token, "platform": "ios"})).await;
    assert_eq!(refresh.0, StatusCode::OK, "{}", refresh.1);
    assert_eq!(w.scalar(&row).await.as_deref(), Some("Pixel"));
    let renamed = put(json!({"token": token, "platform": "ios", "deviceName": ""})).await;
    assert_eq!(renamed.0, StatusCode::OK, "{}", renamed.1);
    assert_eq!(w.scalar(&row).await.as_deref(), Some(""));
    let gone = w
        .call(
            "DELETE",
            &format!("/api/devices/push-token/{token}"),
            &alice,
        )
        .await;
    assert_eq!((gone.0, gone.1), (StatusCode::OK, json!({"removed": true})));
    assert_eq!(w.scalar(&row).await, None);
    w.pool.close().await;
}

// Cross-user edges of the native devices group (src/core/push/fcm.ts,
// src/api/routes/devices.ts): another user's push token is "not removed",
// re-registering it moves ownership (Node's upsert sets `userId`), and another
// user's device session is a 404 that leaves the session in place.
#[tokio::test]
async fn devices_cross_user_push_token_and_revoke_isolation() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("iso-alice", ALICE, 3_600_000, 0).await;
    w.session("iso-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer iso-alice")];
    let bob = [("authorization", "Bearer iso-bob")];
    let token = "push-token-shared-0123456789";
    let owner = format!("SELECT user_id::text FROM push_tokens WHERE token = '{token}'");
    let body = json!({"token": token, "platform": "android", "deviceName": "Pixel"});
    let put = w
        .call_json("PUT", "/api/devices/push-token", &alice, &body)
        .await;
    assert_eq!(put.0, StatusCode::OK, "{}", put.1);
    let del = format!("/api/devices/push-token/{token}");
    let foreign = w.call("DELETE", &del, &bob).await;
    assert_eq!(
        (foreign.0, foreign.1),
        (StatusCode::OK, json!({"removed": false}))
    );
    assert_eq!(w.scalar(&owner).await.as_deref(), Some(ALICE));
    let moved = w
        .call_json(
            "PUT",
            "/api/devices/push-token",
            &bob,
            &json!({"token": token, "platform": "ios"}),
        )
        .await;
    assert_eq!(moved.0, StatusCode::OK, "{}", moved.1);
    assert_eq!(w.scalar(&owner).await.as_deref(), Some(BOB));
    let stale = w.call("DELETE", &del, &alice).await;
    assert_eq!(stale.1, json!({"removed": false}));
    let kept = format!(
        "SELECT platform || '/' || coalesce(device_name, '<null>') FROM push_tokens WHERE token = '{token}'"
    );
    assert_eq!(w.scalar(&kept).await.as_deref(), Some("ios/Pixel"));
    let mine = w.call("DELETE", &del, &bob).await;
    assert_eq!(mine.1, json!({"removed": true}));
    assert_eq!(w.scalar(&owner).await, None);

    // Device session revoke: only the owner, once, audited as a logout.
    let value = json!({
        "userId": ALICE, "username": "alice", "isAdmin": false, "userAgent": "Mobile: Phone",
        "createdAt": sqlx_iso(chrono_ms()), "expiresAt": sqlx_iso(chrono_ms() + 3_600_000),
    });
    w.exec(&format!(
        "INSERT INTO kv_store (key, value, expires_at) VALUES
           ('session:victim', '{value}', now() + interval '1 day'),
           ('{}', '[\"victim\"]', now() + interval '1 day');",
        user_sessions_key(ALICE)
    ))
    .await;
    let victim = "SELECT key FROM kv_store WHERE key = 'session:victim'";
    let logouts = format!(
        "SELECT count(*)::text FROM audit_log WHERE user_id = '{ALICE}' AND action = 'logout'"
    );
    let not_found = (
        StatusCode::NOT_FOUND,
        json!({"error": "Device session not found or access denied"}),
    );
    let by_bob = w.call("DELETE", "/api/devices/victim", &bob).await;
    assert_eq!((by_bob.0, by_bob.1), not_found.clone());
    assert!(w.scalar(victim).await.is_some());
    assert_eq!(w.scalar(&logouts).await.as_deref(), Some("0"));
    let listed = w.call("GET", "/api/devices", &alice).await;
    assert_eq!(
        listed.1["devices"][0]["deviceName"], "Phone",
        "{}",
        listed.1
    );
    let by_alice = w.call("DELETE", "/api/devices/victim", &alice).await;
    assert_eq!(
        (by_alice.0, by_alice.1),
        (StatusCode::OK, json!({"success": true}))
    );
    assert_eq!(w.scalar(victim).await, None);
    assert_eq!(w.scalar(&logouts).await.as_deref(), Some("1"));
    let twice = w.call("DELETE", "/api/devices/victim", &alice).await;
    assert_eq!((twice.0, twice.1), not_found);
    assert_eq!(
        w.call("DELETE", "/api/devices/victim", &[]).await.0,
        StatusCode::UNAUTHORIZED
    );
    w.pool.close().await;
}

// Zod string limits count UTF-16 code units. Invalid refreshes must neither
// change an existing token nor insert a second row.
#[tokio::test]
async fn push_token_validation_boundaries_preserve_stored_registration() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("push-bounds-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer push-bounds-alice")];
    let uri = "/api/devices/push-token";
    let token = "x".repeat(16);
    let name = "😀".repeat(60); // 120 UTF-16 code units, 60 Unicode scalars.
    let valid = json!({"token": token, "platform": "android", "deviceName": name});
    let put = w.call_json("PUT", uri, &alice, &valid).await;
    assert_eq!(put.0, StatusCode::OK, "{}", put.1);
    assert_eq!(put.1["registered"], true);
    let stored = "SELECT json_build_object('token', token, 'platform', platform,
        'name', device_name, 'owner', user_id, 'seen', last_seen_at)::text FROM push_tokens";
    let before = w.scalar(stored).await;
    assert!(before.is_some());

    for body in [
        json!({"token": "x".repeat(15), "platform": "android"}),
        json!({"token": "x".repeat(4097), "platform": "android"}),
        json!({"token": null, "platform": "android"}),
        json!({"token": 16, "platform": "android"}),
        json!({"platform": "android"}),
        json!({"token": token, "platform": "web"}),
        json!({"token": token, "platform": null}),
        json!({"token": token}),
        json!({"token": token, "platform": "ios", "deviceName": format!("{name}a")}),
        json!({"token": token, "platform": "ios", "deviceName": null}),
        json!({"token": token, "platform": "ios", "deviceName": 1}),
    ] {
        let rejected = w.call_json("PUT", uri, &alice, &body).await;
        assert_eq!(rejected.0, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(w.scalar(stored).await, before, "rejected write changed row");
        assert_eq!(
            w.scalar("SELECT count(*)::text FROM push_tokens")
                .await
                .as_deref(),
            Some("1")
        );
    }

    // Both inclusive token bounds and an empty optional name are accepted.
    let max = json!({"token": "y".repeat(4096), "platform": "ios", "deviceName": ""});
    let put = w.call_json("PUT", uri, &alice, &max).await;
    assert_eq!(put.0, StatusCode::OK, "{}", put.1);
    assert_eq!(put.1["registered"], true);
    assert_eq!(
        w.scalar("SELECT length(token)::text || '/' || device_name FROM push_tokens WHERE platform = 'ios'")
            .await.as_deref(),
        Some("4096/")
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM push_tokens")
            .await
            .as_deref(),
        Some("2")
    );
    w.pool.close().await;
}

// `enforceCap` on redeem: at 20 regular sessions the oldest goes (audited as a
// logout), an ephemeral one does not count, a dead one is swept from the
// index, the code is one-time and a disabled account gets no session.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn pair_redeem_evicts_oldest_regular_session_at_cap() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[]);
    seed(&w).await;
    w.session("pair-alice", ALICE, 3_600_000, 0).await;
    w.session("pair-bob", BOB, 3_600_000, 0).await;
    let now = chrono_ms();
    let day = 86_400_000;
    let mut stored: Vec<(String, i64, i64, &str)> = (0..20)
        .map(|i| {
            (
                format!("h{i:02}"),
                now - 60_000 + i * 1000,
                now + day,
                "Mobile: old",
            )
        })
        .collect();
    stored.push(("eph".into(), now - 1000, now + 59_000, "Web"));
    stored.push(("dead".into(), now - 2 * day, now - day, "Mobile: dead"));
    for (hash, created, expires, agent) in &stored {
        let value = json!({
            "userId": ALICE, "username": "alice", "isAdmin": false, "userAgent": agent,
            "createdAt": sqlx_iso(*created), "expiresAt": sqlx_iso(*expires),
        });
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(format!("session:{hash}"))
            .bind(value.to_string())
            .execute(&w.pool)
            .await
            .unwrap();
    }
    let index: Vec<&str> = stored.iter().map(|s| s.0.as_str()).collect();
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(user_sessions_key(ALICE))
    .bind(json!(index).to_string())
    .execute(&w.pool)
    .await
    .unwrap();
    let pair = |token: &'static str| {
        let w = &w;
        async move {
            let auth = format!("Bearer {token}");
            let made = w
                .call_json(
                    "POST",
                    "/api/devices/pair/generate",
                    &[("authorization", auth.as_str())],
                    &json!({}),
                )
                .await;
            assert_eq!(made.0, StatusCode::OK, "{}", made.1);
            assert_eq!(made.1["expiresIn"], 300);
            made.1["code"].as_str().unwrap().to_owned()
        }
    };
    let code = pair("pair-alice").await;
    let body = json!({"code": code, "deviceName": "Pixel"});
    let redeemed = w
        .call_json("POST", "/api/devices/pair/redeem", &[], &body)
        .await;
    assert_eq!(redeemed.0, StatusCode::OK, "{}", redeemed.1);
    assert_eq!(redeemed.1["user"]["id"], ALICE);
    let token = redeemed.1["token"].as_str().unwrap();
    let index: Vec<String> = serde_json::from_str(
        &w.scalar(&format!(
            "SELECT value FROM kv_store WHERE key = '{}'",
            user_sessions_key(ALICE)
        ))
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(index.len(), 21, "{index:?}");
    assert_eq!(index[0], "h01");
    assert!(index.contains(&"eph".to_owned()));
    assert!(!index.iter().any(|h| h == "h00" || h == "dead"));
    assert_eq!(index[20], sha256_hex(token.as_bytes()));
    let kv = |key: &str| format!("SELECT key FROM kv_store WHERE key = 'session:{key}'");
    assert_eq!(w.scalar(&kv("h00")).await, None);
    assert_eq!(w.scalar(&kv("dead")).await, None);
    assert!(w.scalar(&kv("h01")).await.is_some());
    let logouts = format!(
        "SELECT count(*)::text FROM audit_log WHERE user_id = '{ALICE}' AND action = 'logout'"
    );
    assert_eq!(w.scalar(&logouts).await.as_deref(), Some("1"));
    let listed = w
        .call(
            "GET",
            "/api/devices",
            &[("authorization", &format!("Bearer {token}"))],
        )
        .await;
    assert_eq!(listed.0, StatusCode::OK, "{}", listed.1);
    let devices = listed.1["devices"].as_array().unwrap();
    assert_eq!(
        devices.len(),
        20,
        "19 old + the new one; Web and dead are not listed"
    );
    assert_eq!(devices[0]["sessionId"], "h01");
    assert_eq!(devices[19]["deviceName"], "Pixel");
    let again = w
        .call_json("POST", "/api/devices/pair/redeem", &[], &body)
        .await;
    assert_eq!(
        (again.0, again.1),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Invalid or expired pairing code"})
        )
    );
    let code = pair("pair-bob").await;
    w.exec(&format!(
        "UPDATE users SET is_active = false WHERE id = '{BOB}'"
    ))
    .await;
    let refused = w
        .call_json(
            "POST",
            "/api/devices/pair/redeem",
            &[],
            &json!({"code": code}),
        )
        .await;
    assert_eq!(
        (refused.0, refused.1),
        (
            StatusCode::UNAUTHORIZED,
            json!({"error": "Account is disabled"})
        )
    );
    w.pool.close().await;
}

#[tokio::test]
async fn pair_generate_loopback_without_upstream_and_benchmark() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    w.session("pair-loopback", ALICE, 3_600_000, 0).await;
    let denied = w.call("POST", "/api/devices/pair/generate", &[]).await;
    assert_eq!(denied.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM kv_store WHERE key LIKE 'device:pair:%'")
            .await
            .as_deref(),
        Some("0")
    );
    let began = Instant::now();
    let mut codes = Vec::new();
    for host in ["127.0.0.1", "localhost", "::1"] {
        let w = World::new(pool.clone(), &[("API_HOST", host), ("API_PORT", "4321")]);
        for _ in 0..4 {
            let made = w
                .call(
                    "POST",
                    "/api/devices/pair/generate",
                    &[("authorization", "Bearer pair-loopback")],
                )
                .await;
            assert_eq!(made.0, StatusCode::OK, "{}", made.1);
            assert_eq!(made.1["expiresIn"], 300);
            assert!(made.1["serverUrl"].is_null());
            assert!(made.1["publicUrl"].is_null());
            assert_eq!(
                made.1["warning"],
                format!(
                    "The API listens on {host} only, so phones on the LAN cannot reach it. Set API_HOST=0.0.0.0 (or a LAN address) and restart, or configure a public URL."
                )
            );
            let code = made.1["code"].as_str().unwrap().to_owned();
            assert_eq!(code.len(), 32);
            assert!(!codes.contains(&code));
            codes.push(code);
        }
    }
    // Observational only: host speed must not decide whether CI passes.
    eprintln!(
        "pair generation benchmark: 12 authenticated requests in {:?}",
        began.elapsed()
    );
    pool.close().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn pair_redeem_validation_preserves_code_and_expiry_refuses_session() {
    let (_pg, pool) = start().await;
    let w = World::new(pool, &[("API_HOST", "localhost")]);
    seed(&w).await;
    w.session("pair-validation", ALICE, 3_600_000, 0).await;
    let made = w
        .call(
            "POST",
            "/api/devices/pair/generate",
            &[("authorization", "Bearer pair-validation")],
        )
        .await;
    assert_eq!(made.0, StatusCode::OK, "{}", made.1);
    let code = made.1["code"].as_str().unwrap();
    for body in [json!({"code": 42}), json!({"code": code, "deviceName": 42})] {
        let refused = w
            .call_json("POST", "/api/devices/pair/redeem", &[], &body)
            .await;
        assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
    }
    let redeemed = w
        .call_json(
            "POST",
            "/api/devices/pair/redeem",
            &[("user-agent", "QA phone")],
            &json!({"code": code, "deviceName": ""}),
        )
        .await;
    assert_eq!(redeemed.0, StatusCode::OK, "{}", redeemed.1);
    let token = redeemed.1["token"].as_str().unwrap();
    let stored: String = sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1")
        .bind(session_cache_key(token))
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let session: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(session["userAgent"], "Mobile: QA phone");
    assert_eq!(session["userId"], ALICE);
    let before: String = sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1")
        .bind(user_sessions_key(ALICE))
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let made = w
        .call(
            "POST",
            "/api/devices/pair/generate",
            &[("authorization", "Bearer pair-validation")],
        )
        .await;
    assert_eq!(made.0, StatusCode::OK, "{}", made.1);
    let code = made.1["code"].as_str().unwrap();
    let changed =
        sqlx::query("UPDATE kv_store SET expires_at = now() - interval '1 day' WHERE key = $1")
            .bind(format!("device:pair:{}", sha256_hex(code.as_bytes())))
            .execute(&w.pool)
            .await
            .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    let refused = w
        .call_json(
            "POST",
            "/api/devices/pair/redeem",
            &[],
            &json!({"code": code}),
        )
        .await;
    assert_eq!(
        (refused.0, refused.1),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Invalid or expired pairing code"})
        )
    );
    let after: String = sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1")
        .bind(user_sessions_key(ALICE))
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        before, after,
        "expired code must not create or evict a session"
    );
    w.pool.close().await;
}

// ── 3j-3b-8: dark task writes ────────────────────────────────────────────

/// A front with `OCTIPUS_RUST_DARK_GROUPS=<groups>`, and its state (the
/// gateway's hub is built by `router` when `gateway` is dark).
fn dark_world(pool: PgPool, groups: &[&str]) -> (World, Arc<AppState>) {
    dark_world_env(pool, groups, Env::default())
}

fn dark_world_env(pool: PgPool, groups: &[&str], env: Env) -> (World, Arc<AppState>) {
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env))
            .with_dark_groups(groups.iter().map(|g| (*g).to_owned()).collect()),
    );
    let app = router(Arc::clone(&state));
    (World { pool, app }, state)
}

fn personal_task_node_event() -> Value {
    // Execute the actual Node publisher and hub, with test-only config and no database operations.
    node_reference(
        r"
        import { getGatewayHub } from './src/core/gateway/hub.ts';
        import { publishPersonalTaskChanged } from './src/core/tasks/live.ts';
        const hub = getGatewayHub();
        const timeout = setTimeout(() => { console.error('tasks.changed not published'); process.exit(1); }, 30000);
        hub.eventBus.subscribe('tasks.changed', event => {
            clearTimeout(timeout);
            hub.eventBus.destroy();
            const normalized = { ...event, id: '<id>', timestamp: 0 };
            process.stdout.write('TASK_EVENT=' + JSON.stringify(normalized) + '\n');
            process.exit(0);
        });
        publishPersonalTaskChanged('owner', 'task');
    ",
        "TASK_EVENT=",
    )
}

/// The frame Node's `taskChanged` (src/core/tasks/team.ts) broadcasts to a
/// space's subscribers, built by Node's own `eventMessage`; id and time
/// normalized.
fn space_task_node_frame() -> Value {
    node_reference(
        r"
        import { eventMessage } from './src/core/rooms/events.ts';
        const m = eventMessage('task.changed', { taskId: 'task', workspaceId: 'space' });
        const normalized = { ...m, event: { ...m.event, id: '<id>', timestamp: 0 } };
        process.stdout.write('TASK_FRAME=' + JSON.stringify(normalized) + '\n');
        process.exit(0);
    ",
        "TASK_FRAME=",
    )
}

/// Runs `script` under the repository's Node with test-only config and no
/// database; the JSON it prints after `marker`.
fn node_reference(script: &str, marker: &str) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let out = Command::new("node")
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "silent")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", "postgresql://test:test@127.0.0.1:1/test")
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .args(["--import", "tsx", "--input-type=module", "-e", script])
        .output()
        .expect("Node reference needs node and root tsx dependencies");
    assert!(
        out.status.success(),
        "Node reference exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let frame = stdout
        .lines()
        .find_map(|line| line.strip_prefix(marker))
        .expect("Node reference printed its frame");
    serde_json::from_str(frame).unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: the switch, every dark write, its push and audit.
async fn dark_task_writes_publish_tasks_changed_and_stay_with_node_without_the_switch() {
    use std::sync::Mutex;
    const T1: &str = "a1a1a1a1-a1a1-4a1a-8a1a-a1a1a1a1a1a1";
    const T2: &str = "a2a2a2a2-a2a2-4a2a-8a2a-a2a2a2a2a2a2";
    const SERIES: &str = "a3a3a3a3-a3a3-4a3a-8a3a-a3a3a3a3a3a3";
    let (_pg, pool) = start().await;
    let (w, state) = dark_world(pool.clone(), &["tasks", "gateway"]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO tasks (id, user_id, title, category) VALUES
           ('{T1}', '{ALICE}', 'One', 'Errands'), ('{T2}', '{ALICE}', 'Two', 'Errands');
         INSERT INTO tasks (id, user_id, title, repeat) VALUES ('{SERIES}', '{ALICE}', 'Daily', '{{\"freq\": \"daily\"}}');"
    ))
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let bob = [("authorization", "Bearer tok-bob")];
    let admin = [("authorization", "Bearer tok-admin")];
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = Arc::clone(&events);
    state
        .gateway()
        .expect("a dark gateway")
        .hub()
        .bus()
        .subscribe(
            "*",
            Arc::new(move |e| sink.lock().unwrap().push(e.to_json())),
        );
    let take = || std::mem::take(&mut *events.lock().unwrap());
    let changed = |user: &str, task: &str| (user.to_owned(), task.to_owned());
    let node_frame = personal_task_node_event();
    let told = |evs: Vec<Value>| -> Vec<(String, String)> {
        evs.into_iter()
            .map(|e| {
                // Node's frame: `publishEvent({ type, source, userId, payload })` stamped with id and timestamp.
                let mut keys: Vec<&str> =
                    e.as_object().unwrap().keys().map(String::as_str).collect();
                keys.sort_unstable();
                assert_eq!(
                    keys,
                    ["id", "payload", "source", "timestamp", "type", "userId"],
                    "{e}"
                );
                assert_eq!(
                    (e["type"].as_str(), e["source"].as_str()),
                    (Some("tasks.changed"), Some("tasks"))
                );
                assert!(e["timestamp"].is_i64() && e["id"].is_string(), "{e}");
                assert_eq!(e["payload"].as_object().unwrap().len(), 1, "ids only: {e}");
                let mut normalized = e.clone();
                normalized["id"] = json!("<id>");
                normalized["timestamp"] = json!(0);
                normalized["userId"] = json!("owner");
                normalized["payload"]["taskId"] = json!("task");
                assert_eq!(normalized, node_frame, "actual Node publisher frame");
                (
                    e["userId"].as_str().unwrap().to_owned(),
                    e["payload"]["taskId"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };

    // Comments: filed under the owner, told to the owner; bob does not reach it.
    let (s, body, kind) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{T1}/comments"),
            &alice,
            &json!({ "body": "hi 😀" }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(
        (
            body["taskId"].as_str(),
            body["userId"].as_str(),
            body["authorRef"].as_str()
        ),
        (Some(T1), Some(ALICE), Some(ALICE))
    );
    assert_eq!(told(take()), [changed(ALICE, T1)]);
    let (s, _, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{T1}/comments"),
            &bob,
            &json!({ "body": "x" }),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{T1}/comments"),
            &alice,
            &json!({ "body": "" }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(take().is_empty());

    // Checkout, a second claimer's 409, a forced release, a no-op release (nothing told).
    let (s, body, _) = w
        .call(
            "POST",
            &format!("/api/tasks/{T1}/checkout"),
            &[alice[0], ("content-length", "0")],
        )
        .await
        .into_parts3();
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        (body["checkedOutBy"].as_str(), body["status"].as_str()),
        (Some(format!("user:{ALICE}").as_str()), Some("in_progress"))
    );
    let (s, body, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{T1}/checkout"),
            &alice,
            &json!({ "actor": "agent-7" }),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(
        body,
        json!({ "error": format!("Task is checked out by user:{ALICE}"), "reason": "conflict", "holder": format!("user:{ALICE}"), "status": "in_progress" })
    );
    let (s, body, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{T1}/release"),
            &alice,
            &json!({ "actor": "agent-7" }),
        )
        .await;
    assert_eq!(
        (s, body["reason"].as_str()),
        (StatusCode::CONFLICT, Some("conflict"))
    );
    let (s, body, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{T1}/release"),
            &alice,
            &json!({ "actor": "agent-7", "force": true }),
        )
        .await;
    assert_eq!(
        (s, body["status"].as_str(), &body["checkedOutBy"]),
        (StatusCode::OK, Some("open"), &Value::Null)
    );
    assert_eq!(told(take()), [changed(ALICE, T1), changed(ALICE, T1)]);
    let (s, _, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{T1}/release"),
            &alice,
            &json!({}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        take().is_empty(),
        "releasing a task nobody holds tells nobody"
    );

    // Lists: made, refused in any case, renamed (moves the to-dos), moved, deleted.
    let (s, body, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &alice,
            &json!({ "name": "  Later " }),
        )
        .await;
    assert_eq!((s, body), (StatusCode::OK, json!({ "name": "Later" })));
    let (s, body, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &alice,
            &json!({ "name": "errands" }),
        )
        .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::CONFLICT,
            json!({ "error": "A list called \"errands\" already exists" })
        )
    );
    let (s, body, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &alice,
            &json!({ "name": "   " }),
        )
        .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "A list needs a name" })
        )
    );
    let (s, body, _) = w
        .call_json(
            "PATCH",
            "/api/tasks/lists",
            &alice,
            &json!({ "name": "Errands", "newName": " Chores " }),
        )
        .await;
    assert_eq!((s, body["name"].as_str()), (StatusCode::OK, Some("Chores")));
    let mut moved: Vec<&str> = body["taskIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    moved.sort_unstable();
    assert_eq!(moved, [T1, T2]);
    let mut heard = told(take());
    heard.sort();
    assert_eq!(heard, [changed(ALICE, T1), changed(ALICE, T2)]);
    // A by-id list move never reaches another user's task, even for an admin.
    let (s, body, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists/move",
            &admin,
            &json!({ "taskIds": [T1, "x", T1], "name": null }),
        )
        .await;
    assert_eq!((s, body), (StatusCode::OK, json!({ "taskIds": [] })));
    let (s, body, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists/move",
            &alice,
            &json!({ "taskIds": [T1, "x", T1], "name": "Later" }),
        )
        .await;
    assert_eq!((s, body), (StatusCode::OK, json!({ "taskIds": [T1] })));
    let (s, _, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists/move",
            &alice,
            &json!({ "taskIds": [T1] }),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "name is required (null for none)"
    );
    let (s, body, _) = w
        .call("DELETE", "/api/tasks/lists?name=Later", &alice)
        .await
        .into_parts3();
    assert_eq!((s, body), (StatusCode::OK, json!({ "taskIds": [T1] })));
    let (s, _, _) = w
        .call("DELETE", "/api/tasks/lists", &alice)
        .await
        .into_parts3();
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(told(take()), [changed(ALICE, T1), changed(ALICE, T1)]);
    assert_eq!(w.scalar("SELECT name FROM task_lists LIMIT 1").await, None);
    assert_eq!(
        w.scalar(&format!("SELECT count(*)::text FROM audit_log WHERE action = 'task_mutated' AND details->>'op' = 'update' AND details->'change' = '[\"category\"]' AND user_id = '{ALICE}'")).await.as_deref(),
        Some("4")
    );

    // Delete: an admin reaches alice's task by id; the row's owner hears it and the audit names both.
    let (s, body, kind) = w
        .call("DELETE", &format!("/api/tasks/{T2}"), &admin)
        .await
        .into_parts3();
    assert_eq!(
        (s, body, kind),
        (StatusCode::OK, json!({ "deleted": true }), None)
    );
    assert_eq!(told(take()), [changed(ALICE, T2)]);
    let actor = w.scalar(&format!("SELECT (details->'actor')::text FROM audit_log WHERE details->>'op' = 'delete' AND resource_id = '{T2}' AND user_id = '{ALICE}'")).await;
    assert_eq!(
        serde_json::from_str::<Value>(&actor.unwrap()).unwrap(),
        json!({ "kind": "user", "id": ADMIN, "onBehalfOf": ALICE })
    );
    let (s, _, _) = w
        .call("DELETE", &format!("/api/tasks/{T2}"), &admin)
        .await
        .into_parts3();
    assert_eq!(s, StatusCode::NOT_FOUND);
    // An active repeating occurrence is deleted here too (3j-3b-8b); its rule is
    // not one `normalizeRepeat` reads, so the series makes no next one (logged).
    let (s, body, kind) = w
        .call("DELETE", &format!("/api/tasks/{SERIES}"), &alice)
        .await
        .into_parts3();
    assert_eq!(
        (s, body, kind),
        (StatusCode::OK, json!({ "deleted": true }), None)
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM tasks WHERE title = 'Daily'")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(told(take()), [changed(ALICE, SERIES)]);

    // Without the switch every one of these writes is Node's.
    let (plain, _) = dark_world(pool, &[]);
    for (method, uri) in [
        ("POST", format!("/api/tasks/{T1}/comments")),
        ("POST", format!("/api/tasks/{T1}/checkout")),
        ("POST", format!("/api/tasks/{T1}/release")),
        ("DELETE", format!("/api/tasks/{T1}")),
        ("POST", "/api/tasks/lists".to_owned()),
        ("PATCH", "/api/tasks/lists".to_owned()),
        ("DELETE", "/api/tasks/lists?name=x".to_owned()),
        ("POST", "/api/tasks/lists/move".to_owned()),
    ] {
        let (s, _, kind) = plain
            .call_json(
                method,
                &uri,
                &alice,
                &json!({ "body": "x", "name": "x", "newName": "y", "taskIds": [] }),
            )
            .await;
        assert_eq!(
            (s, kind),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied)),
            "{method} {uri}"
        );
    }
}

async fn line_status(
    w: &World,
    uri: &str,
    headers: &[(&str, &str)],
    status: &str,
) -> (StatusCode, Value, Option<RouteKind>) {
    w.call_json("PATCH", uri, headers, &json!({ "status": status }))
        .await
}

async fn role_put(w: &World, bearer: &str, body: Value) -> (StatusCode, Value, Option<RouteKind>) {
    w.call_json(
        "PUT",
        "/api/tasks/role-agents",
        &[("authorization", bearer)],
        &body,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One database: the note-line tick and the role turn-on, then their hand-overs.
async fn dark_task_writes_8b_note_line_tick_and_role_turn_on() {
    const NOTE: &str = "c5c5c5c5-c5c5-4c5c-8c5c-c5c5c5c5c5c5";
    const LINE: &str = "c6c6c6c6-c6c6-4c6c-8c6c-c6c6c6c6c6c6";
    const BODY: &str =
        "# Plan\n- [ ] call ^todo-abc123\n- [ ] copy ^todo-abc123\n- [ ] stray ^todo-zzz999";
    let (_pg, pool) = start().await;
    let (w, _) = dark_world(pool.clone(), &["tasks"]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, tags) VALUES
           ('{NOTE}', '{ALICE}', NULL, 'plan', 'Plan', '{BODY}', encode(sha256('{BODY}'), 'hex'), '{{keep}}');
         INSERT INTO tasks (id, user_id, title) VALUES ('{LINE}', '{ALICE}', 'call');
         INSERT INTO task_note_links (task_id, note_id, anchor, pending_checked) VALUES ('{LINE}', '{NOTE}', 'abc123', false);
         INSERT INTO pipeline_templates (id, user_id, name, parameters) VALUES
           ('c7c7c7c7-c7c7-4c7c-8c7c-c7c7c7c7c7c7', '{ALICE}', 'Review Flow', '[{{\"key\": \"repo\", \"requirement\": \"optional\"}}, {{\"key\": \"depth\", \"default\": 2}}]'),
           (gen_random_uuid(), '{ALICE}', 'Needs Input', '[{{\"key\": \"target\"}}, {{\"key\": \"scope\", \"requirement\": \"required\"}}]'),
           (gen_random_uuid(), '{BOB}', 'Bobs', '[]');"
    ))
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-root", ADMIN, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let note_sql = format!(
        "SELECT concat_ws('|', body, body_sha256 = encode(sha256(body::bytea), 'hex'), tags::text,
           (SELECT pending_checked::text FROM task_note_links WHERE task_id = '{LINE}')) FROM notes WHERE id = '{NOTE}'"
    );
    let note = || w.scalar(&note_sql);

    // Done ticks the line (stray and copied markers come off, as a save does); the owed tick is cleared.
    let line_uri = format!("/api/tasks/{LINE}");
    let patch = |status: &'static str| line_status(&w, &line_uri, &alice, status);
    let (s, got, kind) = patch("done").await;
    assert_eq!(
        (s, kind, &got["status"]),
        (StatusCode::OK, None, &json!("done"))
    );
    assert_eq!(
        note().await.as_deref(),
        Some("# Plan\n- [x] call ^todo-abc123\n- [ ] copy\n- [ ] stray|t|{keep}")
    );
    // Reopening unticks it; a second reopen writes nothing.
    let (s, _, _) = patch("open").await;
    assert_eq!(s, StatusCode::OK);
    let unticked = Some("# Plan\n- [ ] call ^todo-abc123\n- [ ] copy\n- [ ] stray|t|{keep}");
    assert_eq!(note().await.as_deref(), unticked);
    let (s, _, _) = patch("in_progress").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(note().await.as_deref(), unticked);
    // A note that is gone owes nothing and fails nothing.
    w.exec(&format!(
        "UPDATE notes SET user_id = '{BOB}' WHERE id = '{NOTE}'"
    ))
    .await;
    let (s, _, _) = patch("done").await;
    assert_eq!(s, StatusCode::OK);
    w.exec(&format!("UPDATE notes SET user_id = '{ALICE}' WHERE id = '{NOTE}'; UPDATE tasks SET status = 'open', completed_at = NULL WHERE id = '{LINE}'")).await;
    // With an embedding model the save re-indexes natively too.
    w.exec("INSERT INTO model_config (name, provider, model_id, topic_roles) VALUES ('kb-embed', 'openai', 'qa', '{\"embedding\":\"primary\"}')").await;
    let (s, b, kind) = patch("done").await;
    assert_eq!(
        (s, kind, &b["status"]),
        (StatusCode::OK, None, &json!("done"))
    );
    assert_eq!(
        note().await.as_deref(),
        Some("# Plan\n- [x] call ^todo-abc123\n- [ ] copy\n- [ ] stray|t|{keep}")
    );
    let (s, _, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{LINE}"),
            &alice,
            &json!({ "title": "call" }),
        )
        .await;
    assert_eq!(
        (s, kind),
        (StatusCode::OK, None),
        "a field edit stays native"
    );

    // Role turn-on: a new enabled hook, due now; idempotent.
    let on = |who: &'static str, body: Value| role_put(&w, who, body);
    let (s, first, kind) = on(
        "Bearer tok-alice",
        json!({ "role": "coding", "enabled": true }),
    )
    .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{first}");
    let hook = first["hookId"].as_str().unwrap().to_owned();
    assert_eq!(
        first,
        json!({ "role": "coding", "enabled": true, "hookId": hook })
    );
    let row_sql = format!(
        "SELECT concat_ws('|', name, description, is_enabled, next_run_at IS NOT NULL, action, action_config::text, trigger_config::text)
           FROM hooks WHERE id = '{hook}'"
    );
    let row = || w.scalar(&row_sql);
    assert_eq!(
        row().await.as_deref(),
        Some(
            "Heartbeat (coding)|The coding agent: wakes on the heartbeat, checks out ready tasks assigned to the coding role and works them.|t|t|spawn_agent|{\"agentPrompt\": \"\", \"orchestrated\": false}|{\"role\": \"coding\"}"
        )
    );
    let (_, again, _) = on(
        "Bearer tok-alice",
        json!({ "role": "coding", "enabled": true }),
    )
    .await;
    assert_eq!(again["hookId"], first["hookId"]);
    // Off then on re-enables the same row.
    let (s, _, _) = on(
        "Bearer tok-alice",
        json!({ "role": "coding", "enabled": false }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, again, _) = on(
        "Bearer tok-alice",
        json!({ "role": "coding", "enabled": true }),
    )
    .await;
    assert_eq!(again["hookId"], first["hookId"]);
    assert_eq!(
        w.scalar(&format!("SELECT count(*)::text FROM hooks WHERE user_id = '{ALICE}' AND trigger_config->>'role' = 'coding' AND is_enabled")).await.as_deref(),
        Some("1")
    );

    // Pipeline templates: by name (case and spaces aside), unknown, needing input, someone else's.
    let (s, got, _) = on(
        "Bearer tok-alice",
        json!({ "role": "coding", "enabled": true, "pipelineTemplate": "  review flow " }),
    )
    .await;
    assert_eq!(
        (s, got),
        (
            StatusCode::OK,
            json!({ "role": "coding", "enabled": true, "hookId": hook, "pipelineTemplate": "c7c7c7c7-c7c7-4c7c-8c7c-c7c7c7c7c7c7" })
        )
    );
    assert!(row().await.unwrap().ends_with(
        "{\"role\": \"coding\", \"pipelineTemplate\": \"c7c7c7c7-c7c7-4c7c-8c7c-c7c7c7c7c7c7\"}"
    ));
    for (wanted, error) in [
        ("nope", "Unknown pipeline template \"nope\""),
        ("Bobs", "Unknown pipeline template \"Bobs\""),
        (
            "needs input",
            "Pipeline template \"Needs Input\" needs \"target\", \"scope\" filled in, which no one can do for a role agent",
        ),
    ] {
        let (s, got, kind) = on(
            "Bearer tok-alice",
            json!({ "role": "coding", "enabled": true, "pipelineTemplate": wanted }),
        )
        .await;
        assert_eq!(
            (s, got, kind),
            (StatusCode::BAD_REQUEST, json!({ "error": error }), None)
        );
    }
    for cleared in [Value::Null, json!("")] {
        let (s, got, _) = on(
            "Bearer tok-alice",
            json!({ "role": "coding", "enabled": true, "pipelineTemplate": cleared }),
        )
        .await;
        assert_eq!(
            (s, got),
            (
                StatusCode::OK,
                json!({ "role": "coding", "enabled": true, "hookId": hook, "pipelineTemplate": null })
            )
        );
    }
    assert!(row().await.unwrap().ends_with("{\"role\": \"coding\"}"));
    // A non-admin leaves the server's heartbeat switch alone; an admin turns it on.
    let switch = || w.scalar("SELECT value FROM settings WHERE key = 'heartbeat.enabled'");
    assert_eq!(switch().await, None);
    let (s, _, _) = on(
        "Bearer tok-root",
        json!({ "role": "review", "enabled": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(switch().await.as_deref(), Some("true"));

    // Without the switch both are Node's.
    let (plain, _) = dark_world(pool, &[]);
    for (uri, body) in [
        (format!("/api/tasks/{LINE}"), json!({ "status": "open" })),
        (
            "/api/tasks/role-agents".to_owned(),
            json!({ "role": "coding", "enabled": true }),
        ),
    ] {
        let method = if body.get("role").is_some() {
            "PUT"
        } else {
            "PATCH"
        };
        let (s, _, kind) = plain.call_json(method, &uri, &alice, &body).await;
        assert_eq!(
            (s, kind),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied)),
            "{uri}"
        );
    }
}

/// Existing enabled hooks win over older disabled rows. Re-enabling after
/// disabling all chooses the oldest row without overwriting its payload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dark_task_writes_8b_role_enable_selects_existing_hooks_without_crossing_owners() {
    let (_pg, pool) = start().await;
    let (w, _) = dark_world(pool, &["tasks"]);
    seed(&w).await;
    w.session("role-selection", ALICE, 3_600_000, 0).await;
    let ids = [
        "d1d1d1d1-d1d1-4d1d-8d1d-d1d1d1d1d1d1",
        "d2d2d2d2-d2d2-4d2d-8d2d-d2d2d2d2d2d2",
        "d3d3d3d3-d3d3-4d3d-8d3d-d3d3d3d3d3d3",
    ];
    for (i, id) in ids.iter().enumerate() {
        w.exec(&format!(
            "INSERT INTO hooks (id, user_id, name, trigger, trigger_config, action, action_config, is_enabled, created_at, next_run_at)
             VALUES ('{id}', '{ALICE}', 'Existing {i}', 'heartbeat', '{{\"role\":\"coding\",\"keep\":{i}}}',
                     'spawn_agent', '{{\"agentPrompt\":\"preserve {i}\"}}', {}, '2020-01-0{}', '2030-01-01')",
            i != 0, i + 1
        )).await;
    }
    w.exec(&format!(
        "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled)
         VALUES ('{BOB}', 'Foreign', 'heartbeat', '{{\"role\":\"coding\"}}', 'spawn_agent', '{{}}', false)"
    )).await;
    let snapshot = format!(
        "SELECT jsonb_agg(to_jsonb(h) ORDER BY h.id)::text FROM hooks h WHERE user_id IN ('{ALICE}', '{BOB}')"
    );
    let before = w.scalar(&snapshot).await;
    for (body, expected) in [
        (
            json!({ "role": "coding", "enabled": "true" }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "role": "coding", "enabled": true, "pipelineTemplate": "x".repeat(201) }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "role": "coding", "enabled": true, "pipelineTemplate": "does-not-exist" }),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, _, kind) = role_put(&w, "Bearer role-selection", body).await;
        assert_eq!((status, kind), (expected, None));
        assert_eq!(w.scalar(&snapshot).await, before, "refusal mutated hooks");
    }
    for _ in 0..2 {
        let (status, body, kind) = role_put(
            &w,
            "Bearer role-selection",
            json!({ "role": "coding", "enabled": true }),
        )
        .await;
        assert_eq!((status, kind), (StatusCode::OK, None));
        assert_eq!(body["hookId"], ids[1]);
        assert_eq!(
            w.scalar(&snapshot).await,
            before,
            "enabled hook was rewritten"
        );
    }
    let (status, _, _) = role_put(
        &w,
        "Bearer role-selection",
        json!({ "role": "coding", "enabled": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _) = role_put(
        &w,
        "Bearer role-selection",
        json!({ "role": "coding", "enabled": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["hookId"], ids[0]);
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM hooks WHERE user_id = '{ALICE}' AND is_enabled"
        ))
        .await
        .as_deref(),
        Some("1")
    );
    assert_eq!(w.scalar(&format!(
        "SELECT concat_ws('|', name, action_config->>'agentPrompt', trigger_config->>'keep', next_run_at < '2030-01-01') FROM hooks WHERE id = '{}'", ids[0]
    )).await.as_deref(), Some("Existing 0|preserve 0|0|t"));
    assert_eq!(
        w.scalar(&format!(
            "SELECT is_enabled::text FROM hooks WHERE user_id = '{BOB}' AND name = 'Foreign'"
        ))
        .await
        .as_deref(),
        Some("false")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One database: every 3j-3b-8b write, its push, audit and hand-over.
async fn dark_task_writes_8b_create_update_links_role_agents_and_series() {
    use std::sync::Mutex;
    const NOTE: &str = "c1c1c1c1-c1c1-4c1c-8c1c-c1c1c1c1c1c1";
    const BOB_NOTE: &str = "c2c2c2c2-c2c2-4c2c-8c2c-c2c2c2c2c2c2";
    const LINE: &str = "c3c3c3c3-c3c3-4c3c-8c3c-c3c3c3c3c3c3";
    const SERIES: &str = "c4c4c4c4-c4c4-4c4c-8c4c-c4c4c4c4c4c4";
    let (_pg, pool) = start().await;
    let (w, state) = dark_world(pool.clone(), &["tasks", "gateway"]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
           ('{NOTE}', '{ALICE}', NULL, 'plan', 'Plan', 'x', encode(sha256('x'), 'hex')),
           ('{BOB_NOTE}', '{BOB}', NULL, 'bob', 'Bob', 'x', encode(sha256('x'), 'hex'));
         INSERT INTO tasks (id, user_id, title) VALUES ('{LINE}', '{ALICE}', 'From a line');
         INSERT INTO task_note_links (task_id, note_id, anchor) VALUES ('{LINE}', '{NOTE}', 'abc123');
         INSERT INTO tasks (id, user_id, title, repeat, due_at) VALUES
           ('{SERIES}', '{ALICE}', 'Water plants', '{{\"unit\": \"day\", \"interval\": 1}}', now());
         INSERT INTO task_note_links (task_id, note_id) VALUES ('{SERIES}', '{NOTE}');"
    ))
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let bob = [("authorization", "Bearer tok-bob")];
    let hub = Arc::clone(state.gateway().expect("a dark gateway").hub());
    let events: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let sink = Arc::clone(&events);
    hub.bus().subscribe(
        "tasks.changed",
        Arc::new(move |e| {
            let e = e.to_json();
            sink.lock().unwrap().push((
                e["userId"].as_str().unwrap_or_default().to_owned(),
                e["payload"]["taskId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ));
        }),
    );
    let take = || std::mem::take(&mut *events.lock().unwrap());
    let ch = |task: &str| (ALICE.to_owned(), task.to_owned());
    let audits = |op: &str| {
        format!(
            "SELECT count(*)::text FROM audit_log WHERE action = 'task_mutated' AND details->>'op' = '{op}' AND user_id = '{ALICE}'"
        )
    };

    // POST: created, starred and placed (the create, then the caller's layer, are told).
    let (s, made, kind) = w
        .call_json(
            "POST",
            "/api/tasks",
            &alice,
            &json!({ "title": " Alpha ", "important": true, "sortOrder": 5, "priority": 2, "blockedBy": [] }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{made}");
    let alpha = made["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (
            &made["title"],
            &made["important"],
            &made["sortOrder"],
            &made["source"],
            &made["linkedNotes"]
        ),
        (
            &json!("Alpha"),
            &json!(true),
            &json!(5),
            &json!("user"),
            &json!([])
        )
    );
    assert_eq!(take(), [ch(&alpha), ch(&alpha)]);
    assert_eq!(w.scalar(&audits("create")).await.as_deref(), Some("1"));
    let change = w
        .scalar(&format!(
            "SELECT details->>'change' FROM audit_log WHERE resource_id = '{alpha}'"
        ))
        .await;
    assert_eq!(
        change.as_deref(),
        Some(r#"["title", "priority", "source"]"#)
    );
    // A capture line, and a note linked on create.
    let (s, quick, _) = w
        .call_json(
            "POST",
            "/api/tasks",
            &alice,
            &json!({ "quick": "buy milk !high", "noteId": NOTE }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{quick}");
    assert_eq!(
        (&quick["title"], &quick["priority"]),
        (&json!("buy milk"), &json!(3))
    );
    assert_eq!(quick["linkedNotes"][0]["id"], NOTE);
    assert_eq!(take(), [ch(quick["id"].as_str().unwrap())]);
    // Refusals: someone else's note, an anchor without a note, no title, a schema miss.
    for (body, want) in [
        (
            json!({ "title": "x", "noteId": BOB_NOTE }),
            (
                StatusCode::NOT_FOUND,
                json!({ "error": "Note not found", "code": "not_found" }),
            ),
        ),
        (
            json!({ "title": "x", "noteId": NOTE, "noteAnchor": "abc123" }),
            (
                StatusCode::CONFLICT,
                json!({ "error": "That line of the note is already another to-do", "code": "anchor_taken" }),
            ),
        ),
        (
            json!({ "title": "x", "noteAnchor": "abc123" }),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "noteAnchor needs noteId" }),
            ),
        ),
        (
            json!({ "title": "   " }),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "title or quick is required" }),
            ),
        ),
        (
            json!({ "title": "x", "repeat": "fortnightly" }),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid repeat \"fortnightly\" — expected one of daily, weekdays, weekly, monthly, yearly or { unit, interval, weekdays? }" }),
            ),
        ),
        (
            json!({ "title": "x", "dueAt": "soon" }),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid dueAt \"soon\" — expected an ISO 8601 date" }),
            ),
        ),
        (
            json!({ "title": "x", "priority": 1.5 }),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "error": "Invalid request data" }),
            ),
        ),
    ] {
        let (s, body2, _) = w.call_json("POST", "/api/tasks", &alice, &body).await;
        assert_eq!((s, body2), want, "{body}");
    }
    assert!(take().is_empty(), "a refused create tells nobody");
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM tasks WHERE title = 'x'")
            .await
            .as_deref(),
        Some("0")
    );

    // PATCH: done (completedAt, audit `complete`), then the caller's star alone (no audit).
    let (s, done, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{alpha}"),
            &alice,
            &json!({ "status": "done" }),
        )
        .await;
    assert_eq!(
        (s, &done["status"]),
        (StatusCode::OK, &json!("done")),
        "{done}"
    );
    assert!(done["completedAt"].is_string());
    assert_eq!(take(), [ch(&alpha)]);
    assert_eq!(w.scalar(&audits("complete")).await.as_deref(), Some("1"));
    let (s, starred, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{alpha}"),
            &alice,
            &json!({ "important": false, "myDay": true }),
        )
        .await;
    assert_eq!((s, &starred["important"]), (StatusCode::OK, &json!(false)));
    assert!(starred["myDayOn"].is_string());
    assert_eq!(take(), [ch(&alpha)]);
    assert_eq!(w.scalar(&audits("update")).await.as_deref(), Some("0"));
    for (body, want) in [
        (json!({ "status": "paused" }), StatusCode::BAD_REQUEST),
        (json!({ "parentId": alpha }), StatusCode::BAD_REQUEST),
        (
            json!({ "title": "x".repeat(501) }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (s, _, _) = w
            .call_json("PATCH", &format!("/api/tasks/{alpha}"), &alice, &body)
            .await;
        assert_eq!(s, want, "{body}");
    }
    let (s, _, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{alpha}"),
            &bob,
            &json!({ "title": "y" }),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(take().is_empty());
    // A status change of a to-do made from a note line is native without an
    // embedding model (its line: dark_task_writes_8b_note_line_tick_and_role_turn_on).
    let (s, _, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{LINE}"),
            &alice,
            &json!({ "status": "done" }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None));
    assert_eq!(take(), [ch(LINE)]);
    let (s, _, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{LINE}"),
            &alice,
            &json!({ "title": "Renamed line" }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None));
    assert_eq!(take(), [ch(LINE)]);
    // Completing a series: the next occurrence, then the row, are told.
    let (s, finished, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{SERIES}"),
            &alice,
            &json!({ "status": "done" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{finished}");
    let next = finished["repeatNextId"]
        .as_str()
        .expect("next occurrence")
        .to_owned();
    assert_eq!(take(), [ch(&next), ch(SERIES)]);

    // Note links: an existing note, a new one, unlink, refusals.
    let (s, linked, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{alpha}/notes"),
            &alice,
            &json!({ "noteId": NOTE }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        linked,
        json!({ "note": { "id": NOTE, "title": "Plan", "slug": "plan", "noteKind": "note", "noteDate": null, "archived": false, "anchor": null } })
    );
    let (s, fresh, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{alpha}/notes"),
            &alice,
            &json!({ "title": " Alpha notes " }),
        )
        .await;
    assert_eq!(
        (s, &fresh["note"]["title"]),
        (StatusCode::OK, &json!("Alpha notes")),
        "{fresh}"
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT body FROM notes WHERE id = '{}'",
            fresh["note"]["id"].as_str().unwrap()
        ))
        .await
        .as_deref(),
        Some("Alpha notes\n\n")
    );
    for (body, want) in [
        (
            json!({}),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "Give noteId or title" }),
            ),
        ),
        (
            json!({ "noteId": BOB_NOTE }),
            (
                StatusCode::NOT_FOUND,
                json!({ "error": "Note not found", "code": "not_found" }),
            ),
        ),
    ] {
        let (s, got, _) = w
            .call_json("POST", &format!("/api/tasks/{alpha}/notes"), &alice, &body)
            .await;
        assert_eq!((s, got), want);
    }
    let (s, got, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{alpha}/notes"),
            &bob,
            &json!({ "noteId": BOB_NOTE }),
        )
        .await;
    assert_eq!(
        (s, got),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Task not found", "code": "not_found" })
        )
    );
    let (s, got, _) = w
        .call(
            "DELETE",
            &format!("/api/tasks/{alpha}/notes/{NOTE}"),
            &alice,
        )
        .await
        .into_parts3();
    assert_eq!((s, got), (StatusCode::OK, json!({ "unlinked": true })));
    let (s, got, _) = w
        .call(
            "DELETE",
            &format!("/api/tasks/{alpha}/notes/{NOTE}"),
            &alice,
        )
        .await
        .into_parts3();
    assert_eq!(
        (s, got),
        (StatusCode::NOT_FOUND, json!({ "error": "Link not found" }))
    );
    let (s, _, _) = w
        .call("DELETE", &format!("/api/tasks/{alpha}/notes/x"), &alice)
        .await
        .into_parts3();
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(take().is_empty(), "links tell nobody, as in Node");

    // Role agents: off natively (a disabled hook is written).
    let (s, got, kind) = w
        .call_json(
            "PUT",
            "/api/tasks/role-agents",
            &alice,
            &json!({ "role": "coding", "enabled": false }),
        )
        .await;
    assert_eq!(
        (s, got, kind),
        (
            StatusCode::OK,
            json!({ "role": "coding", "enabled": false }),
            None
        )
    );
    assert_eq!(
        w.scalar(&format!("SELECT concat_ws(' ', name, is_enabled, action, action_config::text) FROM hooks WHERE user_id = '{ALICE}' AND trigger_config->>'role' = 'coding'")).await.as_deref(),
        Some(r#"Heartbeat (coding) f spawn_agent {"agentPrompt": ""}"#)
    );
    let (s, got, _) = w
        .call_json(
            "PUT",
            "/api/tasks/role-agents",
            &alice,
            &json!({ "role": "Bad Role", "enabled": false }),
        )
        .await;
    assert_eq!(
        (s, got),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid role \"Bad Role\"" })
        )
    );
    let (s, _, _) = w
        .call_json(
            "PUT",
            "/api/tasks/role-agents",
            &alice,
            &json!({ "role": "coding" }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    // A role the registry does not hold: the toggle's 500, natively.
    let (s, _, kind) = w
        .call_json(
            "PUT",
            "/api/tasks/role-agents",
            &alice,
            &json!({ "role": "plugin-role", "enabled": true }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::INTERNAL_SERVER_ERROR, None));

    // Deleting the active next occurrence: the series goes on with its note links.
    let (s, _, kind) = w
        .call("DELETE", &format!("/api/tasks/{next}"), &alice)
        .await
        .into_parts3();
    assert_eq!((s, kind), (StatusCode::OK, None));
    let heard = take();
    assert_eq!(heard.len(), 2, "{heard:?}");
    assert_eq!(heard[1], ch(&next));
    let after = &heard[0].1;
    assert_eq!(
        w.scalar(&format!("SELECT concat_ws(' ', title, status, (SELECT count(*) FROM task_note_links WHERE task_id = t.id)) FROM tasks t WHERE id = '{after}'")).await.as_deref(),
        Some("Water plants open 1")
    );

    // The tasks tool publishes its writes on the hub it is given.
    let group: Arc<dyn octipus_tools::ToolGroup> =
        Arc::new(octipus_api::Tasks::new(pool.clone()).with_hub(Arc::clone(&hub)));
    let ctx = octipus_tools::ToolContext {
        agent_id: "agent-1".into(),
        user_id: ALICE.into(),
        role: "general".into(),
        ..octipus_tools::ToolContext::default()
    };
    let args = json!({ "title": "From the tool" })
        .as_object()
        .cloned()
        .unwrap();
    let made = tokio::task::spawn_blocking(move || {
        octipus_tools::call(group.as_ref(), "create_task", &args, &ctx)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(take(), [ch(made["task"]["id"].as_str().unwrap())]);

    // Without the switch every one of these writes is Node's.
    let (plain, _) = dark_world(pool, &[]);
    for (method, uri) in [
        ("POST", "/api/tasks".to_owned()),
        ("PATCH", format!("/api/tasks/{alpha}")),
        ("POST", format!("/api/tasks/{alpha}/notes")),
        ("DELETE", format!("/api/tasks/{alpha}/notes/{NOTE}")),
        ("PUT", "/api/tasks/role-agents".to_owned()),
    ] {
        let (s, _, kind) = plain
            .call_json(
                method,
                &uri,
                &alice,
                &json!({ "title": "x", "role": "coding", "enabled": false, "noteId": NOTE }),
            )
            .await;
        assert_eq!(
            (s, kind),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied)),
            "{method} {uri}"
        );
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One isolated series exercises retries, audit, access and reopening.
async fn dark_task_writes_8b_completion_retries_preserve_edited_successors() {
    let (_pg, pool) = start().await;
    let (w, _) = dark_world(pool, &["tasks"]);
    seed(&w).await;
    w.session("retry-alice", ALICE, 3_600_000, 0).await;
    w.session("retry-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer retry-alice")];
    let bob = [("authorization", "Bearer retry-bob")];
    let (status, task, kind) = w
        .call_json(
            "POST",
            "/api/tasks",
            &alice,
            &json!({ "title": "Repeat", "repeat": "daily", "dueAt": "2030-01-01T10:00:00Z" }),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{task}");
    let id = task["id"].as_str().unwrap();
    let uri = format!("/api/tasks/{id}");
    let (status, done, kind) = w
        .call_json("PATCH", &uri, &alice, &json!({ "status": "done" }))
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{done}");
    let next = done["repeatNextId"].as_str().unwrap();
    let began = Instant::now();
    for _ in 0..10 {
        let (status, retried, kind) = w
            .call_json("PATCH", &uri, &alice, &json!({ "status": "done" }))
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{retried}");
        assert_eq!(retried["repeatNextId"], next);
        assert_eq!(retried["completedAt"], done["completedAt"]);
    }
    eprintln!("10 isolated completion retries: {:?}", began.elapsed());
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM tasks")
            .await
            .as_deref(),
        Some("2")
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM audit_log WHERE resource_id = '{id}' AND details->>'op' = 'complete'"
        ))
        .await
        .as_deref(),
        Some("1")
    );
    // Neither another owner nor invalid input may reopen the completed occurrence.
    for (auth, body, expected) in [
        (&bob, json!({ "status": "open" }), StatusCode::NOT_FOUND),
        (
            &alice,
            json!({ "status": "paused" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            &alice,
            json!({ "priority": 4 }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, response, kind) = w.call_json("PATCH", &uri, auth, &body).await;
        assert_eq!((status, kind), (expected, None), "{response}");
    }
    assert_eq!(
        w.scalar(&format!("SELECT status FROM tasks WHERE id = '{id}'"))
            .await
            .as_deref(),
        Some("done")
    );
    // An edited successor belongs to its user: reopening must not retract it.
    let (status, edited, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{next}"),
            &alice,
            &json!({ "title": "Keep my edit" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    // Make the edit marker distinct even when both requests share one millisecond.
    w.exec(&format!(
        "UPDATE tasks SET updated_at = created_at + interval '1 second' WHERE id = '{next}'"
    ))
    .await;
    let (status, reopened, kind) = w
        .call_json("PATCH", &uri, &alice, &json!({ "status": "open" }))
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{reopened}");
    assert_eq!(reopened["completedAt"], Value::Null);
    assert_eq!(reopened["repeatNextId"], next);
    assert_eq!(
        w.scalar(&format!("SELECT title FROM tasks WHERE id = '{next}'"))
            .await
            .as_deref(),
        Some("Keep my edit")
    );
    // Completing again must reuse the preserved occurrence.
    let (status, completed, _) = w
        .call_json("PATCH", &uri, &alice, &json!({ "status": "done" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["repeatNextId"], next);
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM tasks")
            .await
            .as_deref(),
        Some("2")
    );
}

#[tokio::test]
async fn dark_task_writes_8b_role_disable_is_idempotent_and_owner_scoped() {
    let (_pg, pool) = start().await;
    let (w, _) = dark_world(pool, &["tasks"]);
    seed(&w).await;
    w.session("roles-alice", ALICE, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer roles-alice")];
    w.exec(&format!(
        "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled) VALUES
         ('{ALICE}', 'First', 'heartbeat', '{{\"role\":\"coding\"}}', 'spawn_agent', '{{\"agentPrompt\":\"keep\"}}', true),
         ('{ALICE}', 'Second', 'heartbeat', '{{\"role\":\"coding\"}}', 'spawn_agent', '{{\"agentPrompt\":\"keep\"}}', true),
         ('{ALICE}', 'Other role', 'heartbeat', '{{\"role\":\"review\"}}', 'spawn_agent', '{{}}', true),
         ('{BOB}', 'Other owner', 'heartbeat', '{{\"role\":\"coding\"}}', 'spawn_agent', '{{}}', true)"
    ))
    .await;
    for _ in 0..2 {
        let (status, body, kind) = w
            .call_json(
                "PUT",
                "/api/tasks/role-agents",
                &auth,
                &json!({ "role": "coding", "enabled": false, "pipelineTemplate": "ignored-while-off" }),
            )
            .await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
        assert_eq!(body, json!({ "role": "coding", "enabled": false }));
    }
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM hooks WHERE user_id = '{ALICE}' AND trigger_config->>'role' = 'coding' AND NOT is_enabled AND action_config->>'agentPrompt' = 'keep'"
        ))
        .await
        .as_deref(),
        Some("2")
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM hooks WHERE is_enabled")
            .await
            .as_deref(),
        Some("2")
    );
    // Inclusive role length, then overflow and invalid grammar, without creating hooks.
    let longest = "a".repeat(64);
    let (status, body, kind) = w
        .call_json(
            "PUT",
            "/api/tasks/role-agents",
            &auth,
            &json!({ "role": longest, "enabled": false }),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
    for (role, expected) in [
        ("a".repeat(65), StatusCode::UNPROCESSABLE_ENTITY),
        (String::new(), StatusCode::UNPROCESSABLE_ENTITY),
        ("a.b".into(), StatusCode::BAD_REQUEST),
        ("1coding".into(), StatusCode::BAD_REQUEST),
    ] {
        let (status, body, kind) = w
            .call_json(
                "PUT",
                "/api/tasks/role-agents",
                &auth,
                &json!({ "role": role, "enabled": false }),
            )
            .await;
        assert_eq!((status, kind), (expected, None), "{body}");
    }
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM hooks")
            .await
            .as_deref(),
        Some("5")
    );
}

/// 3j-3b-8c: the personal-scope notes merge, revision restore and proposal
/// decisions, and the mounted-skill reload, answered by Rust behind the dark
/// switch. Node publishes no gateway event for any of them (the notes routes
/// refuse with 404 before any write in the personal scope; `reloadExternal`
/// only rescans), so neither does Rust. A request in a space is this front's
/// while `gateway` is dark too, and without the switch every one of them is
/// Node's.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One isolated world walks every dark op and both switch states.
async fn dark_notes_space_only_ops_and_skill_reload_stay_with_node_without_the_switch() {
    use std::sync::Mutex;
    const NOTE: &str = "c1c1c1c1-c1c1-4c1c-8c1c-c1c1c1c1c1c1";
    const MISSING: &str = "c2c2c2c2-c2c2-4c2c-8c2c-c2c2c2c2c2c2";
    let home = tempfile::tempdir().unwrap();
    let (_pg, pool) = start().await;
    let env: Env = [("HOME".to_owned(), home.path().to_str().unwrap().to_owned())]
        .into_iter()
        .collect();
    let (w, state) = dark_world_env(pool.clone(), &["notes", "skills", "gateway"], env);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO notes (id, user_id, workspace_id, title, slug, body, body_sha256)
         VALUES ('{NOTE}', '{ALICE}', '{WS_A}', 'Alpha', 'alpha', 'one', encode(sha256('one'::bytea), 'hex'));"
    ))
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let admin = [("authorization", "Bearer tok-admin")];
    let space = [alice[0], ("x-octipus-workspace", SPACE)];
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = Arc::clone(&events);
    state
        .gateway()
        .expect("a dark gateway")
        .hub()
        .bus()
        .subscribe(
            "*",
            Arc::new(move |e| sink.lock().unwrap().push(e.to_json())),
        );
    let body_before = w
        .scalar(&format!("SELECT body FROM notes WHERE id = '{NOTE}'"))
        .await;
    let merge = format!("/api/notes/{NOTE}/merge");
    let ops = [
        merge.clone(),
        format!("/api/notes/{NOTE}/revisions/{MISSING}/restore"),
        format!("/api/notes/proposals/{MISSING}/accept"),
        format!("/api/notes/proposals/{MISSING}/reject"),
    ];
    let edit = json!({ "base": "one\ntwo\n", "text": "one\ntwo\nthree\n" });

    // Personal scope: the space-only 404, natively; anonymous: 401.
    for uri in &ops {
        let (s, body, kind) = w.call_json("POST", uri, &alice, &edit).await;
        assert_eq!(
            (s, kind, body),
            (StatusCode::NOT_FOUND, None, json!({ "error": "Not found" })),
            "{uri}"
        );
        let (s, _, kind) = w.call_json("POST", uri, &[], &edit).await;
        assert_eq!((s, kind), (StatusCode::UNAUTHORIZED, None), "{uri}");
    }
    // Merge: the body schema answers first.
    for bad in [
        json!({ "base": "a" }),
        json!({ "base": 1, "text": "b" }),
        json!([]),
    ] {
        let (s, _, kind) = w.call_json("POST", &merge, &alice, &bad).await;
        assert_eq!((s, kind), (StatusCode::UNPROCESSABLE_ENTITY, None), "{bad}");
    }
    // Empty strings, Unicode and extra properties are valid merge inputs.
    // Personal notes never enter the collaborative merge or mutate a revision.
    for valid in [
        json!({ "base": "", "text": "" }),
        json!({ "base": "😀\n", "text": "e\u{301}", "extra": true }),
    ] {
        let (s, body, kind) = w.call_json("POST", &merge, &alice, &valid).await;
        assert_eq!(
            (s, body, kind),
            (StatusCode::NOT_FOUND, json!({ "error": "Not found" }), None),
            "{valid}"
        );
    }
    for bad in [
        Value::Null,
        json!(false),
        json!({ "base": null, "text": "" }),
        json!({ "base": "", "text": [] }),
        json!({ "base": "", "text": {} }),
    ] {
        let (s, _, kind) = w.call_json("POST", &merge, &alice, &bad).await;
        assert_eq!((s, kind), (StatusCode::UNPROCESSABLE_ENTITY, None), "{bad}");
    }
    // Restore and proposal decisions have no body schema in Node.
    for uri in &ops[1..] {
        for ignored in [Value::Null, json!([]), json!({ "text": false })] {
            let (s, body, kind) = w.call_json("POST", uri, &alice, &ignored).await;
            assert_eq!(
                (s, body, kind),
                (StatusCode::NOT_FOUND, json!({ "error": "Not found" }), None),
                "{uri}: {ignored}"
            );
        }
    }
    // A body that is not JSON is Node's.
    let (s, _, kind, _) = w
        .call(
            "POST",
            &merge,
            &[
                alice[0],
                ("content-type", "text/plain"),
                ("content-length", "0"),
            ],
        )
        .await;
    assert_eq!(
        (s, kind),
        (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
    );
    // `gateway` is dark too, so this front's live document hub serves
    // requests in a space: the personal note is not in it.
    for uri in &ops {
        let (s, _, kind) = w.call_json("POST", uri, &space, &edit).await;
        assert_eq!((s, kind), (StatusCode::NOT_FOUND, None), "{uri}");
    }
    assert_eq!(
        w.scalar(&format!("SELECT body FROM notes WHERE id = '{NOTE}'"))
            .await,
        body_before
    );

    // Mounted skills: admin only; a reload picks up a skill mounted since the first scan.
    let id = "external:agents-user:qa-dark:SKILL";
    let (s, _, _, _) = w.call("GET", &format!("/api/skills/{id}"), &admin).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let bundle = home.path().join(".agents/skills/qa-dark");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: QA dark\ndescription: Dark reload fixture\n---\nBody\n",
    )
    .unwrap();
    let (s, _, kind, _) = w.call("POST", "/api/skills/reload-mounted", &alice).await;
    assert_eq!((s, kind), (StatusCode::FORBIDDEN, None));
    let (s, _, kind, _) = w.call("POST", "/api/skills/reload-mounted", &[]).await;
    assert_eq!((s, kind), (StatusCode::UNAUTHORIZED, None));
    let (s, _, _, _) = w.call("GET", &format!("/api/skills/{id}"), &admin).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "no rescan before the reload");
    let (s, body, kind, _) = w.call("POST", "/api/skills/reload-mounted", &admin).await;
    assert_eq!(
        (s, kind, body),
        (StatusCode::OK, None, json!({ "reloaded": true }))
    );
    let (s, body, _, _) = w.call("GET", &format!("/api/skills/{id}"), &admin).await;
    assert_eq!(
        (s, body["name"].as_str()),
        (StatusCode::OK, Some("QA dark"))
    );
    // Reload replaces the snapshot, including edits and removed mounts.
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: QA changed\ndescription: Changed fixture\n---\nChanged body\n",
    )
    .unwrap();
    let (s, body, _, _) = w.call("GET", &format!("/api/skills/{id}"), &admin).await;
    assert_eq!(
        (s, body["name"].as_str()),
        (StatusCode::OK, Some("QA dark"))
    );
    let (s, _, kind, _) = w.call("POST", "/api/skills/reload-mounted", &admin).await;
    assert_eq!((s, kind), (StatusCode::OK, None));
    let (s, body, _, _) = w.call("GET", &format!("/api/skills/{id}"), &admin).await;
    assert_eq!(
        (s, body["name"].as_str()),
        (StatusCode::OK, Some("QA changed"))
    );
    // Move the fixture outside every scan root; TempDir still owns cleanup.
    std::fs::rename(&bundle, home.path().join("unmounted-skill")).unwrap();
    let (s, _, _, _) = w.call("GET", &format!("/api/skills/{id}"), &admin).await;
    assert_eq!(s, StatusCode::OK, "removal is invisible before reload");
    for _ in 0..2 {
        let (s, body, kind, _) = w.call("POST", "/api/skills/reload-mounted", &admin).await;
        assert_eq!(
            (s, body, kind),
            (StatusCode::OK, json!({ "reloaded": true }), None)
        );
        let (s, _, _, _) = w.call("GET", &format!("/api/skills/{id}"), &admin).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "reload must evict removed mounts");
    }
    // Observational benchmark, with no machine-dependent latency threshold.
    let began = std::time::Instant::now();
    for _ in 0..100 {
        let (s, _, kind) = w.call_json("POST", &merge, &alice, &edit).await;
        assert_eq!((s, kind), (StatusCode::NOT_FOUND, None));
    }
    eprintln!(
        "100 isolated personal merge refusals: {:?}",
        began.elapsed()
    );
    assert_eq!(
        w.scalar(&format!("SELECT body FROM notes WHERE id = '{NOTE}'"))
            .await,
        body_before
    );
    assert!(
        events.lock().unwrap().is_empty(),
        "Node publishes nothing here"
    );

    // Without the switch every one of these is Node's.
    let (plain, _) = dark_world(pool, &[]);
    for uri in ops
        .iter()
        .map(String::as_str)
        .chain(["/api/skills/reload-mounted"])
    {
        let who = if uri.starts_with("/api/skills") {
            &admin
        } else {
            &alice
        };
        let (s, _, kind) = plain.call_json("POST", uri, who, &edit).await;
        assert_eq!(
            (s, kind),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied)),
            "{uri}"
        );
    }
}

/// Concurrent `POST /api/tasks` for the same note line: one to-do wins the
/// line, every other caller gets `anchor_taken` and leaves no to-do, link or
/// `create` audit behind (`discardNew`). Relinking a note is idempotent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One isolated database: the race, its leftovers and the relink.
async fn dark_task_writes_8b_racing_line_creates_leave_one_todo() {
    use std::sync::Mutex;
    const NOTE: &str = "c5c5c5c5-c5c5-4c5c-8c5c-c5c5c5c5c5c5";
    const RACERS: usize = 8;
    let (_pg, pool) = start().await;
    let (w, state) = dark_world(pool.clone(), &["tasks", "gateway"]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
           ('{NOTE}', '{ALICE}', NULL, 'race', 'Race', 'x', encode(sha256('x'), 'hex'));"
    ))
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer tok-alice")];
    let hub = Arc::clone(state.gateway().expect("a dark gateway").hub());
    let told: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&told);
    hub.bus().subscribe(
        "tasks.changed",
        Arc::new(move |e| {
            let e = e.to_json();
            sink.lock().unwrap().push(
                e["payload"]["taskId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
        }),
    );

    let body = json!({ "title": "Racer", "noteId": NOTE, "noteAnchor": "line01" });
    let replies = futures_util::future::join_all(
        (0..RACERS).map(|_| w.call_json("POST", "/api/tasks", &alice, &body)),
    )
    .await;
    let taken = json!({ "error": "That line of the note is already another to-do", "code": "anchor_taken" });
    let mut winners = Vec::new();
    for (s, got, kind) in replies {
        assert_eq!(kind, None, "served natively: {got}");
        match s {
            StatusCode::OK => winners.push(got),
            StatusCode::CONFLICT => assert_eq!(got, taken),
            other => panic!("unexpected {other}: {got}"),
        }
    }
    assert_eq!(winners.len(), 1, "exactly one racer owns the line");
    let winner = winners[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        winners[0]["linkedNotes"],
        json!([{ "id": NOTE, "title": "Race", "slug": "race", "noteKind": "note", "noteDate": null, "archived": false, "anchor": "line01" }])
    );
    let rows = format!(
        "SELECT (SELECT count(*) FROM tasks WHERE user_id = '{ALICE}' AND title = 'Racer')::text || '/' ||
                (SELECT count(*) FROM task_note_links WHERE note_id = '{NOTE}')::text || '/' ||
                (SELECT count(*) FROM audit_log WHERE action = 'task_mutated' AND details->>'op' = 'create'
                   AND user_id = '{ALICE}')::text"
    );
    assert_eq!(w.scalar(&rows).await.as_deref(), Some("1/1/1"));
    // Every frame names the winner or a discarded to-do (told on make and on discard).
    let frames = std::mem::take(&mut *told.lock().unwrap());
    assert!(frames.contains(&winner), "{frames:?}");
    for id in frames.iter().filter(|id| **id != winner) {
        let left = w
            .scalar(&format!(
                "SELECT count(*)::text FROM tasks WHERE id = '{id}'"
            ))
            .await;
        assert_eq!(left.as_deref(), Some("0"), "discarded {id} is gone");
        assert_eq!(
            frames.iter().filter(|f| *f == id).count(),
            2,
            "a discarded to-do is told when made and when taken back: {frames:?}"
        );
    }

    // Relinking the same note keeps one link and its anchor; nobody is told.
    for _ in 0..2 {
        let (s, got, _) = w
            .call_json(
                "POST",
                &format!("/api/tasks/{winner}/notes"),
                &alice,
                &json!({ "noteId": NOTE }),
            )
            .await;
        assert_eq!(
            (s, &got["note"]["anchor"]),
            (StatusCode::OK, &json!("line01")),
            "{got}"
        );
    }
    assert_eq!(w.scalar(&rows).await.as_deref(), Some("1/1/1"));
    assert!(told.lock().unwrap().is_empty(), "links tell nobody");
    // Unlinking frees the line for a new to-do; the note stays.
    let (s, _, _) = w
        .call(
            "DELETE",
            &format!("/api/tasks/{winner}/notes/{NOTE}"),
            &alice,
        )
        .await
        .into_parts3();
    assert_eq!(s, StatusCode::OK);
    let (s, again, _) = w.call_json("POST", "/api/tasks", &alice, &body).await;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(again["linkedNotes"][0]["anchor"], "line01");
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM notes WHERE id = '{NOTE}'"
        ))
        .await
        .as_deref(),
        Some("1")
    );
}

/// Anchor uniqueness belongs to one note, while unanchored links may repeat.
#[tokio::test]
async fn dark_task_writes_8b_anchor_uniqueness_is_scoped_to_its_note() {
    const FIRST: &str = "d5d5d5d5-d5d5-4d5d-8d5d-d5d5d5d5d5d5";
    const SECOND: &str = "d6d6d6d6-d6d6-4d6d-8d6d-d6d6d6d6d6d6";
    let (_pg, pool) = start().await;
    let (w, _) = dark_world(pool, &["tasks"]);
    seed(&w).await;
    for (id, slug) in [(FIRST, "first"), (SECOND, "second")] {
        w.exec(&format!(
            "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256)
             VALUES ('{id}', '{ALICE}', NULL, '{slug}', 'Anchor scope', 'x', encode(sha256('x'), 'hex'))"
        ))
        .await;
    }
    w.session("anchor-scope", ALICE, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer anchor-scope")];
    let mut ids = std::collections::BTreeSet::new();
    for (note, anchor) in [
        (FIRST, json!("line01")),
        (SECOND, json!("line01")),
        (FIRST, json!("line02")),
        (FIRST, Value::Null),
        (FIRST, Value::Null),
    ] {
        let mut request = json!({ "title": "Anchor scope", "noteId": note });
        if !anchor.is_null() {
            request["noteAnchor"] = anchor.clone();
        }
        let (status, body, kind) = w.call_json("POST", "/api/tasks", &auth, &request).await;
        assert_eq!((status, kind), (StatusCode::OK, None), "{body}");
        assert_eq!(body["linkedNotes"][0]["id"], note);
        assert_eq!(body["linkedNotes"][0]["anchor"], anchor);
        assert!(ids.insert(body["id"].as_str().unwrap().to_owned()));
    }
    let snapshot = format!(
        "SELECT (SELECT count(*) FROM tasks WHERE user_id = '{ALICE}')::text || '/' ||
                (SELECT count(*) FROM task_note_links)::text || '/' ||
                (SELECT count(*) FROM audit_log WHERE action = 'task_mutated'
                 AND details->>'op' = 'create' AND user_id = '{ALICE}')::text"
    );
    assert_eq!(w.scalar(&snapshot).await.as_deref(), Some("5/5/5"));
    let (status, body, kind) = w
        .call_json(
            "POST",
            "/api/tasks",
            &auth,
            &json!({ "title": "Duplicate", "noteId": FIRST, "noteAnchor": "line01" }),
        )
        .await;
    assert_eq!((status, kind), (StatusCode::CONFLICT, None));
    assert_eq!(body["code"], "anchor_taken");
    assert_eq!(w.scalar(&snapshot).await.as_deref(), Some("5/5/5"));
    let (status, body, kind) = w
        .call_json(
            "POST",
            "/api/tasks",
            &auth,
            &json!({ "title": "Invalid anchor", "noteId": FIRST, "noteAnchor": null }),
        )
        .await;
    assert_eq!(
        (status, kind),
        (StatusCode::UNPROCESSABLE_ENTITY, None),
        "{body}"
    );
    assert_eq!(w.scalar(&snapshot).await.as_deref(), Some("5/5/5"));
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Isolated database exercises request boundaries and side effects together.
async fn dark_task_write_boundaries_reject_invalid_inputs_without_side_effects() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const TASK: &str = "b1b1b1b1-b1b1-4b1b-8b1b-b1b1b1b1b1b1";
    let (_pg, pool) = start().await;
    let (w, state) = dark_world(pool, &["tasks", "gateway"]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO tasks (id, user_id, title) VALUES ('{TASK}', '{ALICE}', 'Boundary task')"
    ))
    .await;
    w.session("tok-alice", ALICE, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer tok-alice")];
    let published = Arc::new(AtomicUsize::new(0));
    let sink = Arc::clone(&published);
    state.gateway().unwrap().hub().bus().subscribe(
        "*",
        Arc::new(move |_| {
            sink.fetch_add(1, Ordering::SeqCst);
        }),
    );

    // TypeBox limits count UTF-16 units: each emoji uses two.
    let max_name = "😀".repeat(50);
    let (s, body, kind) = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &auth,
            &json!({ "name": max_name }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body["name"], max_name);
    let comment_uri = format!("/api/tasks/{TASK}/comments");
    let max_comment = "😀".repeat(5000);
    let (s, body, kind) = w
        .call_json("POST", &comment_uri, &auth, &json!({ "body": max_comment }))
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body["body"], max_comment);
    assert_eq!(published.swap(0, Ordering::SeqCst), 1);

    for (uri, body) in [
        (
            "/api/tasks/lists".to_owned(),
            json!({ "name": "😀".repeat(51) }),
        ),
        ("/api/tasks/lists".to_owned(), json!({ "name": "" })),
        ("/api/tasks/lists".to_owned(), json!({ "name": null })),
        (comment_uri.clone(), json!({ "body": "😀".repeat(5001) })),
        (comment_uri.clone(), json!({ "body": "" })),
        (comment_uri.clone(), json!({ "body": null })),
        (
            format!("/api/tasks/{TASK}/checkout"),
            json!({ "actor": "x".repeat(201) }),
        ),
        (
            format!("/api/tasks/{TASK}/checkout"),
            json!({ "early": "true" }),
        ),
        (format!("/api/tasks/{TASK}/release"), json!({ "force": 1 })),
        (
            "/api/tasks/lists/move".to_owned(),
            json!({ "taskIds": vec!["x"; 1001], "name": null }),
        ),
        (
            "/api/tasks/lists/move".to_owned(),
            json!({ "taskIds": [null], "name": null }),
        ),
        (
            "/api/tasks/lists/move".to_owned(),
            json!({ "taskIds": [], "name": "" }),
        ),
    ] {
        let (s, response, kind) = w.call_json("POST", &uri, &auth, &body).await;
        assert_eq!(
            (s, kind),
            (StatusCode::UNPROCESSABLE_ENTITY, None),
            "{uri}: {response}"
        );
    }
    let (s, _, kind) = w
        .call_json(
            "POST",
            &comment_uri,
            &[],
            &json!({ "body": "unauthorized" }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::UNAUTHORIZED, None));
    let (s, _, kind) = w
        .call("DELETE", "/api/tasks/lists?name=x&name=y", &auth)
        .await
        .into_parts3();
    assert_eq!((s, kind), (StatusCode::UNPROCESSABLE_ENTITY, None));
    assert_eq!(published.load(Ordering::SeqCst), 0);
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM task_comments")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM task_lists")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        w.scalar(&format!("SELECT status FROM tasks WHERE id = '{TASK}'"))
            .await
            .as_deref(),
        Some("open")
    );

    // Inclusive array and actor limits; invalid UUID strings are ignored, never cast by PostgreSQL.
    let (s, body, kind) = w
        .call_json(
            "POST",
            "/api/tasks/lists/move",
            &auth,
            &json!({ "taskIds": vec!["invalid"; 1000], "name": null }),
        )
        .await;
    assert_eq!(
        (s, body, kind),
        (StatusCode::OK, json!({ "taskIds": [] }), None)
    );
    let actor = "x".repeat(200);
    let (s, body, kind) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{TASK}/checkout"),
            &auth,
            &json!({ "actor": actor }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body["checkedOutBy"], actor);
    let (s, body, kind) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{TASK}/release"),
            &auth,
            &json!({ "actor": actor }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(body["checkedOutBy"], Value::Null);
    assert_eq!(published.swap(0, Ordering::SeqCst), 2);

    // Observational benchmark: no machine-dependent timing assertion.
    let began = std::time::Instant::now();
    for _ in 0..100 {
        let (s, body, kind) = w
            .call_json(
                "POST",
                "/api/tasks/lists/move",
                &auth,
                &json!({ "taskIds": [], "name": null }),
            )
            .await;
        assert_eq!(
            (s, body, kind),
            (StatusCode::OK, json!({ "taskIds": [] }), None)
        );
    }
    eprintln!("100 isolated dark task no-op moves: {:?}", began.elapsed());
    assert_eq!(published.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dark_admin_checkout_waits_on_other_owners_blockers_and_children() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const BLOCKED: &str = "c1c1c1c1-c1c1-4c1c-8c1c-c1c1c1c1c1c1";
    const BLOCKER: &str = "c2c2c2c2-c2c2-4c2c-8c2c-c2c2c2c2c2c2";
    const PARENT: &str = "c3c3c3c3-c3c3-4c3c-8c3c-c3c3c3c3c3c3";
    const CHILD: &str = "c4c4c4c4-c4c4-4c4c-8c4c-c4c4c4c4c4c4";
    let (_pg, pool) = start().await;
    let (w, state) = dark_world(pool, &["tasks", "gateway"]);
    seed(&w).await;
    // All Alice's: an admin reaches them by id, so they block the admin's claim as Node's `scope()` does.
    w.exec(&format!(
        "INSERT INTO tasks (id, user_id, title, blocked_by) VALUES
           ('{BLOCKER}', '{ALICE}', 'Blocker', '{{}}'),
           ('{BLOCKED}', '{ALICE}', 'Blocked', ARRAY['{BLOCKER}']::uuid[]),
           ('{PARENT}', '{ALICE}', 'Parent', '{{}}');
         INSERT INTO tasks (id, user_id, title, parent_id) VALUES ('{CHILD}', '{ALICE}', 'Child', '{PARENT}')"
    ))
    .await;
    w.session("tok-admin", ADMIN, 3_600_000, 0).await;
    let auth = [("authorization", "Bearer tok-admin")];
    let published = Arc::new(AtomicUsize::new(0));
    let sink = Arc::clone(&published);
    state.gateway().unwrap().hub().bus().subscribe(
        "*",
        Arc::new(move |_| {
            sink.fetch_add(1, Ordering::SeqCst);
        }),
    );

    for (task, waiting) in [
        (
            BLOCKED,
            json!({ "blockers": [{ "id": BLOCKER, "title": "Blocker" }], "openChildren": 0 }),
        ),
        (PARENT, json!({ "blockers": [], "openChildren": 1 })),
    ] {
        let (s, body, kind) = w
            .call_json(
                "POST",
                &format!("/api/tasks/{task}/checkout"),
                &auth,
                &json!({}),
            )
            .await;
        assert_eq!((s, kind), (StatusCode::CONFLICT, None), "{body}");
        assert_eq!(body["reason"], "blocked", "{body}");
        assert_eq!(body["waiting"], waiting, "{body}");
        assert_eq!(
            w.scalar(&format!(
                "SELECT status || '|' || coalesce(checked_out_by, '-') FROM tasks WHERE id = '{task}'"
            ))
            .await
            .as_deref(),
            Some("open|-")
        );
    }
    assert_eq!(published.load(Ordering::SeqCst), 0);
}

/// `(status, body, kind)` of [`World::call`].
trait Parts3 {
    fn into_parts3(self) -> (StatusCode, Value, Option<RouteKind>);
}

impl Parts3 for (StatusCode, Value, Option<RouteKind>, axum::http::HeaderMap) {
    fn into_parts3(self) -> (StatusCode, Value, Option<RouteKind>) {
        (self.0, self.1, self.2)
    }
}

/// Node's live push for a filed notification, run on the actual service and
/// hub: how many hub events `publishStored` causes, and which `src/` files
/// register an `onNotification` handler (the only way a push could reach a
/// client). Returns `(events, registering_files)`.
fn notification_node_push() -> (u64, Vec<String>) {
    let script = r"
        import { readdirSync, readFileSync } from 'node:fs';
        import { join } from 'node:path';
        import { getGatewayHub } from './src/core/gateway/hub.ts';
        import { getNotificationService } from './src/core/notification-service.ts';
        const hub = getGatewayHub();
        let events = 0;
        hub.eventBus.subscribe('*', () => { events++; });
        getNotificationService().publishStored({
            userId: 'owner', type: 'task_reminder', title: 'Follow-up: One', body: 'Due 2026-01-01', metadata: { taskId: 'task' },
        });
        const registering = readdirSync('src', { recursive: true })
            .filter(f => /\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f))
            .filter(f => /\.onNotification\(/.test(readFileSync(join('src', f), 'utf8')))
            .sort();
        setImmediate(() => {
            hub.eventBus.destroy();
            process.stdout.write('PUSH=' + JSON.stringify({ events, registering }) + '\n');
            process.exit(0);
        });
    ";
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let out = Command::new("node")
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "silent")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", "postgresql://test:test@127.0.0.1:1/test")
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .args(["--import", "tsx", "--input-type=module", "-e", script])
        .output()
        .expect("Node reference needs node and root tsx dependencies");
    assert!(
        out.status.success(),
        "Node notification reference exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let line = stdout
        .lines()
        .find_map(|line| line.strip_prefix("PUSH="))
        .expect("Node reference printed its result");
    let v: Value = serde_json::from_str(line).unwrap();
    let files = v["registering"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap().to_owned())
        .collect();
    (v["events"].as_u64().unwrap(), files)
}

/// 3j-3b-8c notification live push: Node's `publishStored` reaches only
/// `onNotification` handlers, no module registers one, and the gateway hub
/// sees nothing. A notification Rust files (here a follow-up reminder) under
/// the dark gateway must likewise publish nothing on the Rust hub.
#[tokio::test]
async fn dark_filed_notification_publishes_no_hub_event_like_node() {
    use std::sync::Mutex;
    const TASK: &str = "d1d1d1d1-d1d1-4d1d-8d1d-d1d1d1d1d1d1";
    const FUTURE: &str = "d2d2d2d2-d2d2-4d2d-8d2d-d2d2d2d2d2d2";
    let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let (node_events, registering) = notification_node_push();
    assert_eq!(
        node_events, 0,
        "Node's publishStored put an event on the hub"
    );
    assert!(
        registering.is_empty(),
        "Node registers onNotification handlers in {registering:?}: port their push"
    );

    let (_pg, pool) = start().await;
    let (w, state) = dark_world(pool.clone(), &["tasks", "gateway"]);
    seed(&w).await;
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = Arc::clone(&events);
    state
        .gateway()
        .expect("a dark gateway")
        .hub()
        .bus()
        .subscribe(
            "*",
            Arc::new(move |e| sink.lock().unwrap().push(e.to_json())),
        );
    w.exec(&format!(
        "INSERT INTO tasks (id, user_id, title, remind_at) VALUES
         ('{TASK}', '{ALICE}', 'One', '2026-01-01T12:00:00Z'),
         ('{FUTURE}', '{BOB}', 'Future', '2026-01-01T12:00:00.001Z')"
    ))
    .await;
    // Neither an empty batch nor a rejected batch may file or publish anything.
    assert_eq!(
        octipus_api::reminders::fire_due_reminders(&pool, now, 0)
            .await
            .unwrap(),
        0
    );
    assert!(
        octipus_api::reminders::fire_due_reminders(&pool, now, -1)
            .await
            .is_err()
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM notifications WHERE metadata->>'taskId' IN ('{TASK}', '{FUTURE}')"
        ))
            .await
            .as_deref(),
        Some("0")
    );
    assert!(events.lock().unwrap().is_empty());
    let filed = octipus_api::reminders::fire_due_reminders(
        &pool,
        now,
        octipus_api::reminders::REMINDERS_PER_TICK,
    )
    .await
    .unwrap();
    assert_eq!(filed, 1);
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM notifications WHERE user_id = '{ALICE}' AND type = 'task_reminder'"
        ))
        .await
        .as_deref(),
        Some("1")
    );
    // Equality is due; one millisecond later is not. A repeated tick is a no-op.
    assert_eq!(
        octipus_api::reminders::fire_due_reminders(
            &pool,
            now,
            octipus_api::reminders::REMINDERS_PER_TICK,
        )
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM tasks WHERE id = '{FUTURE}' AND reminded_at IS NULL"
        ))
        .await
        .as_deref(),
        Some("1")
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM notifications WHERE metadata->>'taskId' IN ('{TASK}', '{FUTURE}')"
        ))
            .await
            .as_deref(),
        Some("1")
    );
    let observed = events.lock().unwrap();
    assert!(observed.is_empty(), "Rust published {observed:?}");
}

#[tokio::test]
async fn dark_skill_reload_rechecks_expired_sessions_and_revoked_admin() {
    let home = tempfile::tempdir().unwrap();
    let (_pg, pool) = start().await;
    let env: Env = [("HOME".to_owned(), home.path().to_str().unwrap().to_owned())]
        .into_iter()
        .collect();
    let (w, _) = dark_world_env(pool, &["skills"], env);
    seed(&w).await;
    w.session("reload-admin", ADMIN, 3_600_000, 0).await;
    w.session("reload-expired", ADMIN, -60_000, 0).await;
    let admin = [("authorization", "Bearer reload-admin")];
    let expired = [("authorization", "Bearer reload-expired")];
    let bundle = home.path().join(".agents/skills/qa-recheck");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: Before\ndescription: Auth recheck fixture\n---\nBefore\n",
    )
    .unwrap();
    let path = "/api/skills/external:agents-user:qa-recheck:SKILL";
    let (status, body, kind, _) = w.call("GET", path, &admin).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(body["name"], "Before");
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: After\ndescription: Auth recheck fixture\n---\nAfter\n",
    )
    .unwrap();

    let (status, _, kind, _) = w.call("POST", "/api/skills/reload-mounted", &expired).await;
    assert_eq!((status, kind), (StatusCode::UNAUTHORIZED, None));
    let (_, body, _, _) = w.call("GET", path, &admin).await;
    assert_eq!(body["name"], "Before", "expired session must not rescan");

    w.exec(&format!(
        "UPDATE users SET is_admin = false WHERE id = '{ADMIN}'"
    ))
    .await;
    let (status, _, kind, _) = w.call("POST", "/api/skills/reload-mounted", &admin).await;
    assert_eq!((status, kind), (StatusCode::FORBIDDEN, None));
    let (_, body, _, _) = w.call("GET", path, &admin).await;
    assert_eq!(body["name"], "Before", "revoked admin must not rescan");

    w.exec(&format!(
        "UPDATE users SET is_admin = true WHERE id = '{ADMIN}'"
    ))
    .await;
    let (status, body, kind, _) = w.call("POST", "/api/skills/reload-mounted", &admin).await;
    assert_eq!(
        (status, body, kind),
        (StatusCode::OK, json!({ "reloaded": true }), None)
    );
    let (status, body, kind, _) = w.call("GET", path, &admin).await;
    assert_eq!((status, kind), (StatusCode::OK, None));
    assert_eq!(body["name"], "After");
}

/// The live document hub behind the dark `/gateway` with `notes` dark too
/// (3j-3b-8e): the `doc.*` frames and the space-note routes of the
/// `gateway-native` and `notes-native` scenarios, in the order those run,
/// against a real Postgres; then neither is served without the switch.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One ordered frame and route sequence, as the scenarios run it.
async fn dark_space_notes_live_documents_follow_node() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as B64;
    let (_pg, pool) = start().await;
    let (w, front) = dark_world(pool.clone(), &["spaces", "rooms", "gateway", "notes"]);
    seed(&w).await;
    w.session("docs-alice", ALICE, 3_600_000, 0).await;
    let note = "e1e1e1e1-e1e1-41e1-81e1-e1e1e1e1e1e1";
    let closed = "e2e2e2e2-e2e2-41e2-81e2-e2e2e2e2e2e2";
    let proposal = "e3e3e3e3-e3e3-41e3-81e3-e3e3e3e3e3e3";
    let accepted = "e4e4e4e4-e4e4-41e4-81e4-e4e4e4e4e4e4";
    let body = "# Gateway plan\n\nfirst line\n";
    w.exec(&format!(
        "UPDATE workspace_members SET role = 'owner' WHERE workspace_id = '{SPACE}' AND user_id = '{ALICE}';
         INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
           ('{note}', '{ALICE}', '{SPACE}', 'gateway-plan', 'Gateway plan', '{body}', '{sha}'),
           ('{closed}', '{ALICE}', '{SPACE}', 'team-plan', 'Team plan', 'line one\nline two\n', '{sha2}');
         INSERT INTO note_edit_proposals (id, note_id, workspace_id, user_id, base_body, base_sha256, body) VALUES
           ('{proposal}', '{note}', '{SPACE}', '{ALICE}', '{body}', '{sha}', '{body}proposed line\n'),
           ('{accepted}', '{closed}', '{SPACE}', '{ALICE}', 'line one\nline two\n', '{sha2}', 'line one\nline two\nline three\n');",
        sha = octipus_collab::hub::sha256(body),
        sha2 = octipus_collab::hub::sha256("line one\nline two\n"),
    ))
    .await;
    let space = [
        ("authorization", "Bearer docs-alice"),
        ("x-octipus-workspace", SPACE),
    ];
    let app = w.app.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut tab_a, _) = gateway_login(addr, "docs-alice").await;
    let (mut tab_b, _) = gateway_login(addr, "docs-alice").await;
    let missing = "00000000-0000-4000-8000-00000000dead";
    let doc_error = |f: &Value| f["type"] == "doc.error";

    send_frame(&mut tab_a, json!({"type": "doc.join", "noteId": missing})).await;
    let refused = next_frame(&mut tab_a, doc_error).await;
    assert_eq!(
        refused,
        json!({"type": "doc.error", "noteId": missing, "code": "NOT_FOUND", "message": "Note not found"})
    );
    send_frame(
        &mut tab_a,
        json!({"type": "doc.update", "noteId": note, "epoch": "x", "update": "AAA="}),
    )
    .await;
    assert_eq!(
        next_frame(&mut tab_a, doc_error).await["code"],
        "NOT_JOINED"
    );

    send_frame(&mut tab_a, json!({"type": "doc.join", "noteId": note})).await;
    let sync = next_frame(&mut tab_a, |f| f["type"] == "doc.sync").await;
    assert_eq!(
        (&sync["readOnly"], &sync["maxBytes"], &sync["sha256"]),
        (
            &json!(false),
            &json!(114_688),
            &json!(octipus_collab::hub::sha256(body))
        )
    );
    let epoch = sync["epoch"].as_str().unwrap().to_owned();
    let mut client = octipus_collab::Document::new("");
    client
        .apply_update(&B64.decode(sync["state"].as_str().unwrap()).unwrap())
        .unwrap();
    assert_eq!(client.body(), body);
    send_frame(&mut tab_b, json!({"type": "doc.join", "noteId": note})).await;
    next_frame(&mut tab_b, |f| f["type"] == "doc.sync").await;

    // A malformed Yjs payload must leave the document usable. The following
    // valid update and saved revision also prove that it did not alter state.
    send_frame(
        &mut tab_a,
        json!({"type": "doc.update", "noteId": note, "epoch": epoch, "update": B64.encode([255_u8])}),
    )
    .await;
    assert_eq!(
        next_frame(&mut tab_a, doc_error).await["code"],
        "INVALID_UPDATE"
    );

    let edit_started = std::time::Instant::now();
    let update = client.replace_text(&format!("{body}live line\n")).unwrap();
    send_frame(
        &mut tab_a,
        json!({"type": "doc.update", "noteId": note, "epoch": epoch, "update": B64.encode(&update)}),
    )
    .await;
    let relayed = next_frame(&mut tab_b, |f| f["type"] == "doc.update").await;
    assert_eq!(relayed["epoch"], json!(epoch));
    send_frame(
        &mut tab_a,
        json!({"type": "doc.update", "noteId": note, "epoch": "stale-epoch", "update": B64.encode(&update)}),
    )
    .await;
    assert_eq!(
        next_frame(&mut tab_a, doc_error).await["code"],
        "STALE_EPOCH"
    );
    next_frame(&mut tab_a, |f| f["type"] == "doc.sync").await;
    let saved = next_frame(&mut tab_a, |f| f["type"] == "doc.saved").await;
    next_frame(&mut tab_b, |f| f["type"] == "doc.saved").await;
    let live = format!("{body}live line\n");
    eprintln!(
        "live document edit through broadcast and persistence: {:?} (observational; includes debounce)",
        edit_started.elapsed()
    );
    assert_eq!(saved["sha256"], json!(octipus_collab::hub::sha256(&live)));
    assert_eq!(
        w.scalar(&format!(
            "SELECT origin || ':' || body FROM note_revisions WHERE id = '{}'",
            saved["revisionId"].as_str().unwrap()
        ))
        .await,
        Some(format!("live:{live}"))
    );

    // A proposal decision reaches every editor with the note open.
    let rejected = w
        .call(
            "POST",
            &format!("/api/notes/proposals/{proposal}/reject"),
            &space,
        )
        .await;
    assert_eq!(
        (rejected.0, rejected.2),
        (StatusCode::OK, None),
        "{}",
        rejected.1
    );
    assert_eq!(rejected.1["proposal"]["status"], "rejected");
    let pending = json!({"type": "doc.proposals", "noteId": note, "spaceId": SPACE, "pending": 0});
    assert_eq!(
        next_frame(&mut tab_a, |f| f["type"] == "doc.proposals").await,
        pending
    );
    assert_eq!(
        next_frame(&mut tab_b, |f| f["type"] == "doc.proposals").await,
        pending
    );

    // Archiving the space turns open documents read-only, and back.
    for (path, read_only) in [("archive", true), ("unarchive", false)] {
        let r = w
            .call(
                "POST",
                &format!("/api/spaces/{SPACE}/{path}"),
                &[("authorization", "Bearer docs-alice")],
            )
            .await;
        assert_eq!(r.0, StatusCode::OK, "{path}: {}", r.1);
        let status = json!({"type": "doc.status", "noteId": note, "readOnly": read_only});
        assert_eq!(
            next_frame(&mut tab_a, |f| f["type"] == "doc.status").await,
            status
        );
        assert_eq!(
            next_frame(&mut tab_b, |f| f["type"] == "doc.status").await,
            status
        );
        if read_only {
            send_frame(
                &mut tab_a,
                json!({"type": "doc.update", "noteId": note, "epoch": epoch, "update": B64.encode(&update)}),
            )
            .await;
            assert_eq!(next_frame(&mut tab_a, doc_error).await["code"], "ARCHIVED");
            assert_eq!(
                w.scalar(&format!("SELECT body FROM notes WHERE id = '{note}'"))
                    .await,
                Some(live.clone())
            );
        }
    }

    // The editor's merge, history and restore of a closed note, natively.
    let merged = w
        .call_json(
            "POST",
            &format!("/api/notes/{closed}/merge"),
            &space,
            &json!({"base": "line one\nline two\n", "text": "line one changed\nline two\n"}),
        )
        .await;
    assert_eq!((merged.0, merged.2), (StatusCode::OK, None), "{}", merged.1);
    assert_eq!(
        (&merged.1["changed"], &merged.1["merged"]),
        (&json!(true), &json!(false))
    );
    let clash = w
        .call_json(
            "POST",
            &format!("/api/notes/{closed}/merge"),
            &space,
            &json!({"base": "line one\nline two\n", "text": "line one other\nline two\n"}),
        )
        .await;
    assert_eq!(clash.0, StatusCode::CONFLICT, "{}", clash.1);
    assert_eq!(clash.1["code"], "stale");
    let revisions = w
        .call("GET", &format!("/api/notes/{closed}/revisions"), &space)
        .await;
    assert_eq!(revisions.0, StatusCode::OK, "{}", revisions.1);
    let list = revisions.1["revisions"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["origin"], "external");
    assert_eq!(
        list[0]["authors"],
        json!([{"userId": ALICE, "username": "alice"}])
    );
    let rid = list[0]["id"].as_str().unwrap();
    let one = w
        .call(
            "GET",
            &format!("/api/notes/{closed}/revisions/{rid}"),
            &space,
        )
        .await;
    assert_eq!(one.1["revision"]["body"], "line one changed\nline two\n");
    // Back to the seeded text by accepting the agent's proposal over it is
    // stale now: the proposal's base is gone.
    let accept = w
        .call(
            "POST",
            &format!("/api/notes/proposals/{accepted}/accept"),
            &space,
        )
        .await;
    assert_eq!(accept.0, StatusCode::OK, "{}", accept.1);
    assert_eq!(
        (&accept.1["status"], &accept.1["merged"]),
        (&json!("accepted"), &json!(true))
    );
    let restored = w
        .call(
            "POST",
            &format!("/api/notes/{closed}/revisions/{rid}/restore"),
            &space,
        )
        .await;
    assert_eq!(restored.0, StatusCode::OK, "{}", restored.1);
    assert_eq!(
        w.scalar(&format!("SELECT body FROM notes WHERE id = '{closed}'"))
            .await
            .as_deref(),
        Some("line one changed\nline two\n")
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT string_agg(origin, ',' ORDER BY created_at) FROM note_revisions WHERE note_id = '{closed}'"
        ))
        .await
        .as_deref(),
        Some("external,proposal,restore")
    );
    let proposals = w.call("GET", "/api/notes/proposals", &space).await;
    assert_eq!(proposals.0, StatusCode::OK, "{}", proposals.1);
    assert_eq!(proposals.1["proposals"].as_array().unwrap().len(), 2);

    // Deleting the open note archives it and closes it for its editors.
    send_frame(&mut tab_b, json!({"type": "doc.leave", "noteId": note})).await;
    let removed = w
        .call("DELETE", &format!("/api/notes/{note}"), &space)
        .await;
    assert_eq!(
        (removed.0, removed.2),
        (StatusCode::OK, None),
        "{}",
        removed.1
    );
    assert_eq!(
        next_frame(&mut tab_a, |f| f["type"] == "doc.closed").await,
        json!({"type": "doc.closed", "noteId": note, "reason": "archived"})
    );

    // Without `gateway` (or without `notes`) every space note request is Node's.
    for groups in [&["spaces", "rooms", "gateway"][..], &["notes"][..]] {
        let (off, off_state) = dark_world(pool.clone(), groups);
        for (method, path) in [
            ("GET", "/api/notes/proposals".to_owned()),
            ("GET", format!("/api/notes/{closed}/revisions")),
            ("GET", format!("/api/notes/{closed}/revisions/{rid}")),
            (
                "POST",
                format!("/api/notes/{closed}/revisions/{rid}/restore"),
            ),
            ("POST", format!("/api/notes/proposals/{proposal}/accept")),
            ("POST", format!("/api/notes/proposals/{proposal}/reject")),
            ("DELETE", format!("/api/notes/{closed}")),
        ] {
            let r = off.call(method, &path, &space).await;
            assert_eq!(
                (r.0, r.2),
                (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied)),
                "{groups:?} {method} {path}"
            );
        }
        let r = off
            .call_json(
                "POST",
                &format!("/api/notes/{closed}/merge"),
                &space,
                &json!({"base": "", "text": ""}),
            )
            .await;
        assert_eq!(
            (r.0, r.2),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied))
        );
        // No hub: no live documents in this front.
        assert!(
            off_state
                .gateway_handler()
                .is_none_or(|d| d.built_docs().is_none())
        );
    }
    drop((tab_a, tab_b));
    server.abort();
    drop(front);
}

/// Waits until a statement starting with `prefix` waits on a row lock.
async fn wait_for_lock(pool: &PgPool, prefix: &str) {
    let deadline = Instant::now() + FRAME_WAIT;
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE $1",
        )
        .bind(format!("{prefix}%"))
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no statement `{prefix}` waits on a lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Review of 3j-3b-8e-r: an accept blocked between its note write and its
/// decision keeps a concurrent reject out (the proposal row stays locked),
/// and a socket closed with `doc.join`s still queued leaves no peer behind
/// (the close cleanup waits for the connection's queued `doc.*` frames).
/// Interleavings are forced by holding the note's row, not by timing.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One forced interleaving, step by step.
async fn dark_space_note_accept_excludes_reject_and_close_outlasts_queued_joins() {
    let (_pg, pool) = start().await;
    let (w, front) = dark_world(pool.clone(), &["spaces", "rooms", "gateway", "notes"]);
    seed(&w).await;
    w.session("race-alice", ALICE, 3_600_000, 0).await;
    let note = "f1f1f1f1-f1f1-41f1-81f1-f1f1f1f1f1f1";
    let other = "f2f2f2f2-f2f2-41f2-81f2-f2f2f2f2f2f2";
    let proposal = "f3f3f3f3-f3f3-41f3-81f3-f3f3f3f3f3f3";
    let body = "alpha\nbeta\n";
    let proposed = "alpha\nbeta\ngamma\n";
    w.exec(&format!(
        "UPDATE workspace_members SET role = 'owner' WHERE workspace_id = '{SPACE}' AND user_id = '{ALICE}';
         INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
           ('{note}', '{ALICE}', '{SPACE}', 'race-note', 'Race note', '{body}', '{sha}'),
           ('{other}', '{ALICE}', '{SPACE}', 'race-other', 'Race other', '{body}', '{sha}');
         INSERT INTO note_edit_proposals (id, note_id, workspace_id, user_id, base_body, base_sha256, body) VALUES
           ('{proposal}', '{note}', '{SPACE}', '{ALICE}', '{body}', '{sha}', '{proposed}');",
        sha = octipus_collab::hub::sha256(body),
    ))
    .await;
    let space = [
        ("authorization", "Bearer race-alice"),
        ("x-octipus-workspace", SPACE),
    ];
    let app = w.app.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    // The accept stops at its note write: the row is held here.
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM notes WHERE id = $1::uuid FOR UPDATE")
        .bind(note)
        .execute(&mut *holder)
        .await
        .unwrap();
    let accept_path = format!("/api/notes/proposals/{proposal}/accept");
    let accept = w.call("POST", &accept_path, &space);
    tokio::pin!(accept);
    tokio::select! {
        r = &mut accept => panic!("accept passed a held note row: {:?} {}", r.0, r.1),
        () = wait_for_lock(&pool, "UPDATE notes SET body") => {}
    }

    // Joins queued behind the blocked write (the note's hub lock), then the
    // socket closes. `other` has no hub slot yet when the close arrives.
    let (mut tab, conn) = gateway_login(addr, "race-alice").await;
    send_frame(&mut tab, json!({"type": "doc.join", "noteId": note})).await;
    send_frame(&mut tab, json!({"type": "doc.join", "noteId": other})).await;
    send_frame(&mut tab, json!({"type": "ping"})).await;
    next_frame(&mut tab, |f| f["type"] == "pong").await;
    tab.close(None).await.unwrap();
    drop(tab);

    // The reject waits for the accept's decision instead of landing first.
    let reject_path = format!("/api/notes/proposals/{proposal}/reject");
    let reject = w.call("POST", &reject_path, &space);
    tokio::pin!(reject);
    let reject_done_early = tokio::select! {
        r = &mut reject => Some(r),
        () = wait_for_lock(&pool, "UPDATE note_edit_proposals") => None,
    };
    holder.commit().await.unwrap();
    let (accepted, rejected) = if let Some(r) = reject_done_early {
        (accept.await, r)
    } else {
        tokio::join!(accept, reject)
    };
    assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
    assert_eq!(accepted.1["status"], "accepted");
    assert_eq!(rejected.0, StatusCode::BAD_REQUEST, "{}", rejected.1);
    assert_eq!(rejected.1["error"], "This proposal was decided meanwhile");
    assert_eq!(
        w.scalar(&format!(
            "SELECT p.status || ':' || n.body FROM note_edit_proposals p JOIN notes n ON n.id = p.note_id
             WHERE p.id = '{proposal}'"
        ))
        .await,
        Some(format!("accepted:{proposed}"))
    );

    // Both queued joins ran, after which the close released them.
    let docs = front.gateway_handler().unwrap().docs().await.unwrap();
    let deadline = Instant::now() + FRAME_WAIT;
    loop {
        let open = docs.open_docs_for(ALICE, Some(SPACE)).await;
        if open.iter().all(|d| d["connectionId"] != json!(conn)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "closed connection still a document peer: {open:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.abort();
    drop(front);
}

/// Task writes in a shared space under the dark switch (3j-3b-8f): the
/// space's scope and roles, `task.changed` to `space:<id>` in Node's frame
/// (Node's own `eventMessage`), `notifyAssigned` rows, a guest's rooms, an
/// archived space, and the writes Node keeps there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One space: every write, its frames and rows, then the hand-overs.
async fn dark_task_writes_8f_space_scope_frames_notices_and_hand_overs() {
    const ROOM: &str = "e8e8e8e8-e8e8-4e8e-8e8e-e8e8e8e8e8e8";
    const ROOM_TASK: &str = "e1e1e1e1-e1e1-4e1e-8e1e-e1e1e1e1e1e1";
    const PLAIN: &str = "e2e2e2e2-e2e2-4e2e-8e2e-e2e2e2e2e2e2";
    const MINE: &str = "e3e3e3e3-e3e3-4e3e-8e3e-e3e3e3e3e3e3";
    const LINE: &str = "e4e4e4e4-e4e4-4e4e-8e4e-e4e4e4e4e4e4";
    const NOTE: &str = "e5e5e5e5-e5e5-4e5e-8e5e-e5e5e5e5e5e5";
    const GUEST: &str = "e6e6e6e6-e6e6-4e6e-8e6e-e6e6e6e6e6e6";
    const WS_G: &str = "e7e7e7e7-e7e7-4e7e-8e7e-e7e7e7e7e7e7";
    const PERSONAL_NOTE: &str = "e9e9e9e9-e9e9-4e9e-8e9e-e9e9e9e9e9e9";
    let (_pg, pool) = start().await;
    let (w, _) = dark_world(pool.clone(), &["tasks", "gateway", "spaces", "rooms"]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{GUEST}', 'gail', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS_G}', '{GUEST}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES
           ('{SPACE}', '{BOB}', 'editor', NULL), ('{SPACE}', '{ADMIN}', 'viewer', NULL),
           ('{SPACE}', '{GUEST}', 'guest', '{{\"rooms\": [\"{ROOM}\"], \"folders\": []}}');
         INSERT INTO tasks (id, user_id, workspace_id, title, source_ref) VALUES
           ('{ROOM_TASK}', '{ALICE}', '{SPACE}', 'From the room', '{{\"sessionId\": \"{ROOM}\"}}'),
           ('{PLAIN}', '{ALICE}', '{SPACE}', 'Plain', NULL),
           ('{LINE}', '{ALICE}', '{SPACE}', 'A line', NULL),
           ('{MINE}', '{ALICE}', NULL, 'Personal', NULL);
         INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
           ('{NOTE}', '{ALICE}', '{SPACE}', 'plan', 'Plan', '- [ ] a line ^todo-abc123', 'x'),
           ('{PERSONAL_NOTE}', '{BOB}', NULL, 'mine', 'Mine', 'x', 'x');
         INSERT INTO task_note_links (task_id, note_id, anchor, created_by) VALUES ('{LINE}', '{NOTE}', 'abc123', '{ALICE}');"
    ))
    .await;
    for (token, user) in [
        ("s-alice", ALICE),
        ("s-bob", BOB),
        ("s-viewer", ADMIN),
        ("s-guest", GUEST),
    ] {
        w.session(token, user, 3_600_000, 0).await;
    }
    let as_ = |token: &'static str| [("authorization", token), ("x-octipus-workspace", SPACE)];
    let (alice, bob, viewer, guest) = (
        as_("Bearer s-alice"),
        as_("Bearer s-bob"),
        as_("Bearer s-viewer"),
        as_("Bearer s-guest"),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = w.app.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let mut sockets = vec![];
    for token in ["s-alice", "s-bob", "s-guest"] {
        let (mut ws, _) = gateway_login(addr, token).await;
        send_frame(
            &mut ws,
            json!({"type": "space.subscribe", "spaceId": SPACE}),
        )
        .await;
        next_frame(&mut ws, |f| f["type"] == "subscribed").await;
        sockets.push(ws);
    }
    let node = space_task_node_frame();
    let changed = |task: String| {
        move |f: &Value| is_event("task.changed")(f) && f["event"]["payload"]["taskId"] == task
    };
    let normalized = |f: &Value| {
        let mut n = f.clone();
        n["event"]["id"] = json!("<id>");
        n["event"]["timestamp"] = json!(0);
        n["event"]["payload"]["taskId"] = json!("task");
        assert_eq!(n["event"]["payload"]["workspaceId"], SPACE, "{f}");
        n["event"]["payload"]["workspaceId"] = json!("space");
        n
    };

    // A member's create: the space's row, the author stamped; members hear
    // it in Node's frame; the assignee is told.
    let (s, made, kind) = w
        .call_json(
            "POST",
            "/api/tasks",
            &bob,
            &json!({ "title": "Team job", "assigneeKind": "user", "assigneeRef": ALICE }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{made}");
    let id = made["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (
            made["userId"].as_str(),
            made["workspaceId"].as_str(),
            &made["linkedNotes"],
            &made["important"]
        ),
        (Some(BOB), Some(SPACE), &json!([]), &json!(false))
    );
    for ws in &mut sockets[..2] {
        let frame = next_frame(ws, changed(id.clone())).await;
        assert_eq!(normalized(&frame), node, "Node's taskChanged frame");
    }
    let notice = w
        .scalar(&format!(
            "SELECT json_build_object('w', workspace_id, 't', title, 'b', body, 'm', metadata)::text
               FROM notifications WHERE user_id = '{ALICE}' AND type = 'task_assigned'"
        ))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&notice).unwrap(),
        json!({ "w": SPACE, "t": "bob assigned you a task in Team", "b": "Team job",
                "m": { "taskId": id, "assignedBy": BOB } })
    );

    // The assignee rule of a space, and no notice to oneself.
    for (body, error) in [
        (
            json!({ "title": "x", "assigneeKind": "role", "assigneeRef": "coder" }),
            "A space task is assigned to a member, never to a role or a node",
        ),
        (
            json!({ "title": "x", "assigneeKind": "user", "assigneeRef": GUEST }),
            "The assignee is not a member of this space",
        ),
        (
            json!({ "title": "x", "assigneeKind": "user", "assigneeRef": WS_A }),
            "The assignee is not a member of this space",
        ),
    ] {
        let (s, body, _) = w.call_json("POST", "/api/tasks", &bob, &body).await;
        assert_eq!(
            (s, body),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": error, "code": "invalid_input" })
            )
        );
    }
    let (s, own, _) = w
        .call_json(
            "POST",
            "/api/tasks",
            &bob,
            &json!({ "title": "Mine to do", "assigneeKind": "user", "assigneeRef": BOB }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{own}");
    let notices = "SELECT count(*)::text FROM notifications WHERE type = 'task_assigned'";
    assert_eq!(w.scalar(notices).await.unwrap_or_default(), "1");

    // A viewer: no field write, but their own star.
    let task_uri = format!("/api/tasks/{id}");
    let (s, body, _) = w
        .call_json("PATCH", &task_uri, &viewer, &json!({ "title": "No" }))
        .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::FORBIDDEN,
            json!({ "error": "Your role (viewer) cannot write in this space", "code": "forbidden_role" })
        )
    );
    let (s, body, _) = w
        .call_json("PATCH", &task_uri, &viewer, &json!({ "important": true }))
        .await;
    assert_eq!(
        (s, &body["important"], &body["title"]),
        (StatusCode::OK, &json!(true), &json!("Team job"))
    );

    // An edit that keeps the assignee tells nobody new; a reassignment does.
    // A rejected reassignment must roll back other fields and create no notice.
    let (s, body, _) = w
        .call_json(
            "PATCH",
            &task_uri,
            &bob,
            &json!({ "title": "Must not persist", "assigneeKind": "user", "assigneeRef": GUEST }),
        )
        .await;
    assert_eq!(
        (s, body["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_input"))
    );
    assert_eq!(
        w.scalar(&format!("SELECT title FROM tasks WHERE id = '{id}'"))
            .await
            .as_deref(),
        Some("Team job")
    );
    assert_eq!(w.scalar(notices).await.unwrap_or_default(), "1");
    let (s, body, _) = w
        .call_json("PATCH", &task_uri, &alice, &json!({ "priority": 2 }))
        .await;
    assert_eq!(
        (s, &body["priority"], &body["important"]),
        (StatusCode::OK, &json!(2), &json!(false))
    );
    assert_eq!(w.scalar(notices).await.unwrap_or_default(), "1");
    let started = std::time::Instant::now();
    for _ in 0..10 {
        let (s, body, kind) = w
            .call_json("PATCH", &task_uri, &alice, &json!({ "priority": 2 }))
            .await;
        assert_eq!((s, kind), (StatusCode::OK, None));
        assert_eq!(body["title"], "Team job");
        assert_eq!(body["priority"], 2);
    }
    eprintln!(
        "10 native space task patches: {:?} (observational)",
        started.elapsed()
    );
    assert_eq!(w.scalar(notices).await.unwrap_or_default(), "1");
    let (s, _, _) = w
        .call_json(
            "PATCH",
            &task_uri,
            &bob,
            &json!({ "assigneeKind": "user", "assigneeRef": ADMIN }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        w.scalar(&format!("SELECT count(*)::text FROM notifications WHERE user_id = '{ADMIN}' AND type = 'task_assigned' AND workspace_id = '{SPACE}'")).await.unwrap_or_default(),
        "1"
    );
    // A personal task is not in the space's reach.
    let (s, _, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{MINE}"),
            &alice,
            &json!({ "title": "x" }),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Comments: a viewer may not; a guest only on their rooms' tasks, as its author.
    let comment = |task: &str| format!("/api/tasks/{task}/comments");
    let (s, body, _) = w
        .call_json("POST", &comment(&id), &viewer, &json!({ "body": "x" }))
        .await;
    assert_eq!(
        (s, body["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("forbidden_role"))
    );
    let (s, _, _) = w
        .call_json("POST", &comment(PLAIN), &guest, &json!({ "body": "x" }))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, body, _) = w
        .call_json(
            "POST",
            &comment(ROOM_TASK),
            &guest,
            &json!({ "body": "hello" }),
        )
        .await;
    assert_eq!(
        (s, body["userId"].as_str(), body["authorRef"].as_str()),
        (StatusCode::OK, Some(GUEST), Some(GUEST))
    );
    // The guest heard nothing before: their first task.changed is their room's task.
    let first = next_frame(&mut sockets[2], is_event("task.changed")).await;
    assert_eq!(first["event"]["payload"]["taskId"], ROOM_TASK);
    let (s, body, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{ROOM_TASK}"),
            &guest,
            &json!({ "title": "x" }),
        )
        .await;
    assert_eq!(
        (s, body["error"].as_str()),
        (
            StatusCode::FORBIDDEN,
            Some("Your role (guest) cannot write in this space")
        )
    );

    // Claims, lists and a delete in the space.
    let (s, body, _) = w
        .call_json("POST", &format!("{task_uri}/checkout"), &bob, &json!({}))
        .await;
    assert_eq!(
        (s, body["status"].as_str()),
        (StatusCode::OK, Some("in_progress")),
        "{body}"
    );
    let (s, _, _) = w
        .call_json(
            "POST",
            &format!("{task_uri}/release"),
            &alice,
            &json!({ "force": true }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, body, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &bob,
            &json!({ "name": "Sprint" }),
        )
        .await;
    assert_eq!((s, body), (StatusCode::OK, json!({ "name": "Sprint" })));
    let (s, _, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &guest,
            &json!({ "name": "Nope" }),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let personal = [("authorization", "Bearer s-alice")];
    let (s, _, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists",
            &personal,
            &json!({ "name": "Sprint" }),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "a personal list of the same name is apart"
    );
    let (s, body, _) = w
        .call_json(
            "POST",
            "/api/tasks/lists/move",
            &alice,
            &json!({ "taskIds": [id, MINE], "name": "Sprint" }),
        )
        .await;
    assert_eq!((s, body), (StatusCode::OK, json!({ "taskIds": [id] })));
    let (s, body, _) = w
        .call_json(
            "PATCH",
            "/api/tasks/lists",
            &bob,
            &json!({ "name": "Sprint", "newName": "Next" }),
        )
        .await;
    assert_eq!(
        (s, body),
        (StatusCode::OK, json!({ "name": "Next", "taskIds": [id] }))
    );
    assert_eq!(
        w.scalar("SELECT string_agg(name || ':' || coalesce(workspace_id::text, '-'), ',' ORDER BY name) FROM task_lists").await.unwrap_or_default(),
        format!("Next:{SPACE},Sprint:{WS_A}")
    );
    // Drain the claim/list frames for `id`: every write above broadcast before
    // its reply, so a pong queued now comes after them, and the next
    // `task.changed` for `id` can only be the delete's.
    send_frame(&mut sockets[0], json!({"type": "ping"})).await;
    next_frame(&mut sockets[0], |f| f["type"] == "pong").await;
    let (s, body, _) = w.call("DELETE", &task_uri, &bob).await.into_parts3();
    assert_eq!((s, body), (StatusCode::OK, json!({ "deleted": true })));
    let gone = next_frame(&mut sockets[0], changed(id.clone())).await;
    assert_eq!(normalized(&gone), node);

    // Note links are the space's: a to-do made from a line of a space note,
    // a link, an unlink — each after the role's `can('write')`.
    let (s, made, kind) = w
        .call_json(
            "POST",
            "/api/tasks",
            &bob,
            &json!({ "title": "From the plan", "noteId": NOTE, "noteAnchor": "zz9900" }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{made}");
    assert_eq!(made["workspaceId"], SPACE);
    assert_eq!(
        (
            &made["linkedNotes"][0]["id"],
            &made["linkedNotes"][0]["anchor"]
        ),
        (&json!(NOTE), &json!("zz9900"))
    );
    let link_count = |task: String| {
        let w = &w;
        async move {
            w.scalar(&format!(
                "SELECT count(*)::text FROM task_note_links WHERE task_id = '{task}'"
            ))
            .await
        }
    };
    assert_eq!(
        link_count(made["id"].as_str().unwrap().to_owned()).await,
        Some("1".into())
    );
    let tasks_named = |title: &'static str| {
        let w = &w;
        async move {
            w.scalar(&format!(
                "SELECT count(*)::text FROM tasks WHERE title = '{title}'"
            ))
            .await
        }
    };
    // Another to-do's line, a note out of the space, a role that may not
    // write (checked before the note is read): nothing is made.
    for (who, body, want) in [
        (
            &bob,
            json!({ "title": "Refused link", "noteId": NOTE, "noteAnchor": "abc123" }),
            (StatusCode::CONFLICT, "anchor_taken"),
        ),
        (
            &bob,
            json!({ "title": "Refused link", "noteId": PERSONAL_NOTE }),
            (StatusCode::NOT_FOUND, "not_found"),
        ),
        (
            &viewer,
            json!({ "title": "Refused link", "noteId": "e0e0e0e0-e0e0-4e0e-8e0e-e0e0e0e0e0e0" }),
            (StatusCode::FORBIDDEN, "forbidden_role"),
        ),
    ] {
        let (s, body, kind) = w.call_json("POST", "/api/tasks", who, &body).await;
        assert_eq!(
            (s, kind, body["code"].as_str()),
            (want.0, None, Some(want.1)),
            "{body}"
        );
    }
    assert_eq!(tasks_named("Refused link").await, Some("0".into()));
    let link_uri = format!("/api/tasks/{PLAIN}/notes");
    let (s, body, kind) = w
        .call_json("POST", &link_uri, &bob, &json!({ "noteId": NOTE }))
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(
        (
            &body["note"]["id"],
            &body["note"]["title"],
            &body["note"]["anchor"]
        ),
        (&json!(NOTE), &json!("Plan"), &Value::Null)
    );
    let (s, body, _) = w
        .call_json("POST", &link_uri, &bob, &json!({ "noteId": PERSONAL_NOTE }))
        .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Note not found", "code": "not_found" })
        )
    );
    let (s, body, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{MINE}/notes"),
            &bob,
            &json!({ "noteId": NOTE }),
        )
        .await;
    assert_eq!(
        (s, body["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("Task not found"))
    );
    let unlink_uri = format!("/api/tasks/{PLAIN}/notes/{NOTE}");
    for who in [&viewer, &guest] {
        let (s, body, kind) = w
            .call_json("POST", &link_uri, who, &json!({ "noteId": NOTE }))
            .await;
        assert_eq!(
            (s, kind, body["code"].as_str()),
            (StatusCode::FORBIDDEN, None, Some("forbidden_role"))
        );
        let (s, body, kind, _) = w.call("DELETE", &unlink_uri, who).await;
        assert_eq!(
            (s, kind, body["code"].as_str()),
            (StatusCode::FORBIDDEN, None, Some("forbidden_role"))
        );
    }
    assert_eq!(link_count(PLAIN.to_owned()).await, Some("1".into()));
    let (s, body, kind, _) = w.call("DELETE", &unlink_uri, &bob).await;
    assert_eq!(
        (s, kind, body),
        (StatusCode::OK, None, json!({ "unlinked": true }))
    );
    let (s, body, _, _) = w.call("DELETE", &unlink_uri, &bob).await;
    assert_eq!(
        (s, body),
        (StatusCode::NOT_FOUND, json!({ "error": "Link not found" }))
    );

    // The space reads and the quick-add parse are native.
    let (s, b, kind, _) = w.call("GET", "/api/tasks", &bob).await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{b}");
    assert!(b["tasks"].is_array(), "{b}");
    let (s, b, kind) = w
        .call_json("POST", "/api/tasks/parse", &bob, &json!({ "text": "x" }))
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{b}");
    assert_eq!(b["title"], "x");
    // The note writes Node owns (`notes` is not dark here) are this front's
    // task writes calling Node as the caller; Node is down in this world.
    // A line's status is written and its tick owed, as Node's own fallback.
    let (s, body, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{LINE}"),
            &bob,
            &json!({ "status": "done" }),
        )
        .await;
    assert_eq!(
        (s, kind, body["status"].as_str()),
        (StatusCode::OK, None, Some("done"))
    );
    let owed: Option<bool> =
        sqlx::query_scalar("SELECT pending_checked FROM task_note_links WHERE task_id = $1::uuid")
            .bind(LINE)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(owed, Some(true), "the tick is owed while Node is down");
    // A link that makes a new note saves it here, with Node down.
    let before = link_count(PLAIN.to_owned()).await;
    let (s, _, kind) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{PLAIN}/notes"),
            &bob,
            &json!({ "title": "A new note" }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None));
    let n = |c: Option<String>| c.and_then(|c| c.parse::<i64>().ok()).unwrap_or(0);
    assert_eq!(n(link_count(PLAIN.to_owned()).await), n(before) + 1);
    // A status change of a to-do not made from a line is this front's.
    let (s, body, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{PLAIN}"),
            &bob,
            &json!({ "status": "done" }),
        )
        .await;
    assert_eq!(
        (s, kind, body["status"].as_str()),
        (StatusCode::OK, None, Some("done"))
    );

    // An archived space reads only; the caller's own layer still moves.
    w.exec(&format!(
        "UPDATE workspaces SET archived_at = now() WHERE id = '{SPACE}'"
    ))
    .await;
    let (s, body, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{PLAIN}"),
            &bob,
            &json!({ "title": "x" }),
        )
        .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::CONFLICT,
            json!({ "error": "This space is archived", "code": "archived" })
        )
    );
    let (s, _, _) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{PLAIN}"),
            &bob,
            &json!({ "important": true }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, body, _) = w
        .call_json("POST", &link_uri, &bob, &json!({ "noteId": NOTE }))
        .await;
    assert_eq!(
        (s, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("archived"))
    );

    // Without the switch every one of these is Node's.
    let (plain, _) = dark_world(pool.clone(), &[]);
    for (method, uri) in [
        ("POST", "/api/tasks".to_owned()),
        ("PATCH", format!("/api/tasks/{PLAIN}")),
        ("DELETE", format!("/api/tasks/{PLAIN}")),
        ("POST", format!("/api/tasks/{PLAIN}/comments")),
        ("POST", format!("/api/tasks/{PLAIN}/checkout")),
        ("POST", "/api/tasks/lists".to_owned()),
        ("POST", format!("/api/tasks/{PLAIN}/notes")),
        ("DELETE", format!("/api/tasks/{PLAIN}/notes/{NOTE}")),
    ] {
        let (s, _, kind) = plain
            .call_json(
                method,
                &uri,
                &bob,
                &json!({ "title": "x", "body": "x", "name": "x" }),
            )
            .await;
        assert_eq!(
            (s, kind),
            (StatusCode::BAD_GATEWAY, Some(RouteKind::Proxied)),
            "{method} {uri}"
        );
    }
    drop(sockets);
    server.abort();
    let _ = server.await;
    pool.close().await;
}

/// The note writes of a space task write while Node owns the space's notes
/// (3j-3b-8f, 7bf36576): a line to-do's status has Node make the owed tick
/// by opening the note (`GET /api/notes/{id}`, `healNoteLines`) as the
/// caller, with the front's own forwarding headers; a link that makes a new
/// note saves it natively (`newNoteFor` in the space scope: the next name
/// when a note holds the slug, the first revision, the space's link edges)
/// and never calls Node. A stand-in Node records the calls and plays Node's
/// part on the database.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One stand-in Node, both bridged writes.
async fn dark_task_writes_8f_space_note_writes_call_node_as_the_caller() {
    use std::sync::Mutex;
    const PLAIN: &str = "c1c1c1c1-c1c1-4c1c-8c1c-c1c1c1c1c1c1";
    const LINE: &str = "c2c2c2c2-c2c2-4c2c-8c2c-c2c2c2c2c2c2";
    const NOTE: &str = "c3c3c3c3-c3c3-4c3c-8c3c-c3c3c3c3c3c3";
    type Seen = Arc<Mutex<Vec<Value>>>;
    let (_pg, pool) = start().await;
    let seen: Seen = Arc::default();

    // The stand-in Node.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let header = |h: &axum::http::HeaderMap, k: &str| {
        h.get(k).and_then(|v| v.to_str().ok()).map(str::to_owned)
    };
    let (save_seen, save_pool) = (seen.clone(), pool.clone());
    let (open_seen, open_pool) = (seen.clone(), pool.clone());
    let node = Router::new()
        .route(
            "/api/notes",
            axum::routing::post(
                move |h: axum::http::HeaderMap, axum::Json(b): axum::Json<Value>| async move {
                    save_seen.lock().unwrap().push(json!({
                        "call": "save", "auth": header(&h, "authorization"),
                        "ws": header(&h, "x-octipus-workspace"),
                        "xff": header(&h, "x-forwarded-for"), "body": b,
                    }));
                    let (title, slug) = (b["title"].as_str().unwrap(), b["slug"].as_str().unwrap());
                    if title == "Refused" {
                        return (
                            StatusCode::FORBIDDEN,
                            axum::Json(json!({ "error": "Your role (viewer) cannot write in this space", "code": "forbidden_role" })),
                        );
                    }
                    match title {
                        "Exhausted" => return (
                            StatusCode::CONFLICT,
                            axum::Json(json!({ "error": "Name taken", "code": "exists" })),
                        ),
                        "Unavailable" => return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(json!({ "error": "Unavailable", "code": "exists" })),
                        ),
                        "MissingId" => return (
                            StatusCode::OK,
                            axum::Json(json!({ "note": {} })),
                        ),
                        "WrongIdType" => return (
                            StatusCode::OK,
                            axum::Json(json!({ "note": { "id": 42 } })),
                        ),
                        _ => {}
                    }
                    if slug == "Taken" {
                        return (
                            StatusCode::CONFLICT,
                            axum::Json(json!({ "error": "A note already exists at taken", "code": "exists" })),
                        );
                    }
                    let id: String = sqlx::query_scalar(
                        "INSERT INTO notes (user_id, workspace_id, slug, title, body, body_sha256)
                         VALUES ($4::uuid, $5::uuid, $1, $2, $3, 'x') RETURNING id::text",
                    )
                    .bind(slug)
                    .bind(title)
                    .bind(b["body"].as_str())
                    .bind(BOB)
                    .bind(SPACE)
                    .fetch_one(&save_pool)
                    .await
                    .unwrap();
                    (StatusCode::OK, axum::Json(json!({ "note": { "id": id } })))
                },
            ),
        )
        .route(
            "/api/notes/{id}",
            axum::routing::get(
                move |h: axum::http::HeaderMap, axum::extract::Path(id): axum::extract::Path<String>| async move {
                    // `healNoteLines`: what is owed now, made and cleared.
                    let owed: Option<bool> = sqlx::query_scalar(
                        "SELECT pending_checked FROM task_note_links WHERE note_id = $1::uuid",
                    )
                    .bind(&id)
                    .fetch_one(&open_pool)
                    .await
                    .unwrap();
                    open_seen.lock().unwrap().push(json!({
                        "call": "open", "note": id, "owed": owed,
                        "auth": header(&h, "authorization"),
                        "ws": header(&h, "x-octipus-workspace"),
                    }));
                    sqlx::query(
                        "UPDATE notes SET body = '- [x] a line ^todo-abc123' WHERE id = $1::uuid",
                    )
                    .bind(&id)
                    .execute(&open_pool)
                    .await
                    .unwrap();
                    sqlx::query(
                        "UPDATE task_note_links SET pending_checked = NULL WHERE note_id = $1::uuid",
                    )
                    .bind(&id)
                    .execute(&open_pool)
                    .await
                    .unwrap();
                    axum::Json(json!({ "id": id }))
                },
            ),
        );
    let server = tokio::spawn(async move { axum::serve(listener, node).await.unwrap() });

    let state = Arc::new(
        AppState::new(None, &upstream.parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default()))
            .with_dark_groups(vec!["tasks".to_owned()]),
    );
    let w = World {
        pool: pool.clone(),
        app: router(Arc::clone(&state)),
    };
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES
           ('{SPACE}', '{BOB}', 'editor', NULL), ('{SPACE}', '{ADMIN}', 'viewer', NULL);
         INSERT INTO tasks (id, user_id, workspace_id, title) VALUES
           ('{PLAIN}', '{ALICE}', '{SPACE}', 'Plain'), ('{LINE}', '{ALICE}', '{SPACE}', 'A line');
         INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
           ('{NOTE}', '{ALICE}', '{SPACE}', 'plan', 'Plan', '- [ ] a line ^todo-abc123', 'x');
         INSERT INTO task_note_links (task_id, note_id, anchor, created_by) VALUES ('{LINE}', '{NOTE}', 'abc123', '{ALICE}');"
    ))
    .await;
    w.session("s-bob", BOB, 3_600_000, 0).await;
    w.session("s-viewer", ADMIN, 3_600_000, 0).await;
    // A client's own forwarding header never reaches Node: the TCP peer does.
    let bob = [
        ("authorization", "Bearer s-bob"),
        ("x-octipus-workspace", SPACE),
        ("x-forwarded-for", "6.6.6.6"),
    ];
    let viewer = [
        ("authorization", "Bearer s-viewer"),
        ("x-octipus-workspace", SPACE),
    ];
    let take = || std::mem::take(&mut *seen.lock().unwrap());
    let links = |task: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT note_id::text FROM task_note_links WHERE task_id = $1::uuid",
            )
            .bind(task)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };

    // A line's status: native, and Node opens the note with the tick owed.
    let (s, body, kind) = w
        .call_json(
            "PATCH",
            &format!("/api/tasks/{LINE}"),
            &bob,
            &json!({ "status": "done" }),
        )
        .await;
    assert_eq!(
        (s, kind, body["status"].as_str()),
        (StatusCode::OK, None, Some("done"))
    );
    assert_eq!(
        take(),
        vec![
            json!({ "call": "open", "note": NOTE, "owed": true, "auth": "Bearer s-bob", "ws": SPACE })
        ]
    );
    let (note_body, owed): (String, Option<bool>) = sqlx::query_as(
        "SELECT n.body, l.pending_checked FROM notes n JOIN task_note_links l ON l.note_id = n.id WHERE n.id = $1::uuid",
    )
    .bind(NOTE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (note_body.as_str(), owed),
        ("- [x] a line ^todo-abc123", None)
    );
    // Nothing owed (a field write, the same status again): Node is not called.
    for patch in [json!({ "title": "Renamed" }), json!({ "status": "done" })] {
        let (s, _, _) = w
            .call_json("PATCH", &format!("/api/tasks/{LINE}"), &bob, &patch)
            .await;
        assert_eq!(s, StatusCode::OK, "{patch}");
    }
    assert_eq!(take(), Vec::<Value>::new());

    // A link that makes a new note: saved here at the next name (a note
    // holds `taken`), with its first revision, and linked. Node is not called.
    w.exec(&format!(
        "INSERT INTO notes (user_id, workspace_id, slug, title, body, body_sha256)
         VALUES ('{ALICE}', '{SPACE}', 'taken', 'Taken', 'held', 'x')"
    ))
    .await;
    let (s, body, kind) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{PLAIN}/notes"),
            &bob,
            &json!({ "title": "  Taken  " }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::OK, None), "{body}");
    assert_eq!(take(), Vec::<Value>::new());
    let made = body["note"]["id"].as_str().unwrap().to_owned();
    let row: Value = serde_json::from_str(
        &sqlx::query_scalar::<_, String>(
            "SELECT json_build_object('u', n.user_id, 'w', n.workspace_id, 's', n.slug, 't', n.title,
               'b', n.body, 'sha', n.body_sha256 = encode(sha256(convert_to(n.body, 'UTF8')), 'hex'),
               'r', (SELECT json_agg(json_build_object('a', r.authors, 'o', r.origin, 'w', r.workspace_id, 'b', r.body, 't', r.tick))
                     FROM note_revisions r WHERE r.note_id = n.id))::text
             FROM notes n WHERE n.id = $1::uuid",
        )
        .bind(&made)
        .fetch_one(&pool)
        .await
        .unwrap(),
    )
    .unwrap();
    let slug = row["s"].as_str().unwrap();
    let suffix = slug.strip_prefix("taken-").unwrap();
    assert!(
        suffix.len() == 4
            && suffix
                .bytes()
                .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase()),
        "{slug}"
    );
    assert_eq!(
        row,
        json!({ "u": BOB, "w": SPACE, "s": slug, "t": "Taken", "b": "Taken\n\n", "sha": true,
                "r": [{ "a": [BOB], "o": "external", "w": SPACE, "b": "Taken\n\n", "t": false }] })
    );
    assert_eq!(
        (body["note"]["title"].as_str(), &body["note"]["anchor"]),
        (Some("Taken"), &Value::Null)
    );
    assert_eq!(links(PLAIN).await, vec![made]);

    // Its `[[links]]` and `#tags` are the space's edges; a link to a note of
    // the space is bound to it. A to-do marker on its line comes off.
    let (s, body, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{PLAIN}/notes"),
            &bob,
            &json!({ "title": "- [ ] see [[plan]] #team ^todo-abc123" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let made = body["note"]["id"].as_str().unwrap();
    let edges: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT link_type, to_ref, to_id::text, workspace_id::text FROM knowledge_links
         WHERE from_id = $1::uuid ORDER BY link_type",
    )
    .bind(made)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        edges,
        vec![
            (
                "references".into(),
                "plan".into(),
                Some(NOTE.into()),
                Some(SPACE.into())
            ),
            ("tagged".into(), "team".into(), None, Some(SPACE.into())),
        ]
    );
    let (body_text, tags): (String, Vec<String>) =
        sqlx::query_as("SELECT body, tags FROM notes WHERE id = $1::uuid")
            .bind(made)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!body_text.contains("^todo-"), "{body_text}");
    assert_eq!(tags, vec!["team".to_owned()]);

    // A credential template is refused (Node's thrown error, a 500): no note, no link.
    let before_links = links(PLAIN).await;
    let (s, _, kind) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{PLAIN}/notes"),
            &bob,
            &json!({ "title": "{{ secret:k }}" }),
        )
        .await;
    assert_eq!((s, kind), (StatusCode::INTERNAL_SERVER_ERROR, None));
    assert_eq!(links(PLAIN).await, before_links);
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM notes WHERE title LIKE '%secret%'")
            .await
            .as_deref(),
        Some("0")
    );

    // Invalid inputs cannot trigger a remote save or alter any link.
    for (input, expected) in [
        (json!({}), StatusCode::BAD_REQUEST),
        (json!({ "title": "", }), StatusCode::UNPROCESSABLE_ENTITY),
        (json!({ "title": 42 }), StatusCode::UNPROCESSABLE_ENTITY),
        (
            json!({ "title": "x".repeat(201) }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "title": "X", "noteId": NOTE }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "noteId": "invalid" }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (s, _, kind) = w
            .call_json("POST", &format!("/api/tasks/{PLAIN}/notes"), &bob, &input)
            .await;
        assert_eq!((s, kind), (expected, None), "{input}");
        assert_eq!(take(), Vec::<Value>::new(), "{input}");
        assert_eq!(links(PLAIN).await, before_links);
    }
    // Refused before Node is called: a missing task, a viewer.
    let missing = "c9c9c9c9-c9c9-4c9c-8c9c-c9c9c9c9c9c9";
    let (s, body, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{missing}/notes"),
            &bob,
            &json!({ "title": "X" }),
        )
        .await;
    assert_eq!(
        (s, body["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("Task not found"))
    );
    let (s, body, _) = w
        .call_json(
            "POST",
            &format!("/api/tasks/{PLAIN}/notes"),
            &viewer,
            &json!({ "title": "X" }),
        )
        .await;
    assert_eq!(
        (s, body["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("forbidden_role"))
    );
    assert_eq!(take(), Vec::<Value>::new());

    server.abort();
    let _ = server.await;
    pool.close().await;
}

/// The tasks tool's `todos_from_note` in a space whose notes this front's
/// hub owns: a commenter is refused, a `direct` space marks the lines
/// through the hub, a `suggest` space only links the note
/// (`makeTodosFromNote` with `markLines: false`); while Node's hub owns the
/// space's notes, Node answers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One ordered sequence of modes on the same note.
async fn dark_space_todos_from_note_marks_through_the_hub_or_links_when_suggesting() {
    use octipus_tools::environment::SpaceRun;
    use octipus_tools::{ToolContext, ToolError, ToolGroup};
    const NOTE: &str = "d4d4d4d4-d4d4-4d4d-8d4d-d4d4d4d4d4d4";
    let body = "# Plan\n- [ ] call ann\n- [x] filed\nprose\n";
    let (_pg, pool) = start().await;
    let (w, front) = dark_world(
        pool.clone(),
        &["tasks", "gateway", "spaces", "rooms", "notes"],
    );
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES ('{SPACE}', '{BOB}', 'commenter', NULL);
         UPDATE workspaces SET agent_edit_mode = 'direct' WHERE id = '{SPACE}';
         INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
           ('{NOTE}', '{BOB}', '{SPACE}', 'plan', 'Plan', '{body}', '{sha}');",
        sha = octipus_collab::hub::sha256(body),
    ))
    .await;
    let call = |state: Arc<AppState>, user: &str, args: Value| {
        let group: Arc<dyn ToolGroup> =
            Arc::new(octipus_api::Tasks::new(pool.clone()).with_state(state));
        let ctx = ToolContext {
            agent_id: "agent-1".into(),
            user_id: user.into(),
            role: "general".into(),
            in_space: true,
            workspace_id: Some(SPACE.into()),
            space: Some(SpaceRun {
                workspace_id: SPACE.into(),
                may_write: true,
                ..SpaceRun::default()
            }),
            ..ToolContext::default()
        };
        let args = args.as_object().cloned().unwrap();
        tokio::task::spawn_blocking(move || {
            octipus_tools::call(group.as_ref(), "todos_from_note", &args, &ctx)
        })
    };
    let made = || {
        let w = &w;
        async move {
            w.scalar(&format!(
                "SELECT coalesce(string_agg(t.title || ':' || t.status || ':' || t.workspace_id || ':' || coalesce(l.anchor, '-'), ',' ORDER BY t.title), '')
                   FROM tasks t JOIN task_note_links l ON l.task_id = t.id WHERE l.note_id = '{NOTE}'"
            ))
            .await
            .unwrap()
        }
    };
    let stored = || {
        let w = &w;
        async move {
            w.scalar(&format!("SELECT body FROM notes WHERE id = '{NOTE}'"))
                .await
                .unwrap()
        }
    };

    // A commenter may not write: refused before the note is read.
    let refused = call(Arc::clone(&front), BOB, json!({ "noteId": NOTE }))
        .await
        .unwrap();
    assert!(
        matches!(&refused, Err(ToolError::Failed(m)) if m.contains("commenter")),
        "{refused:?}"
    );
    assert_eq!(made().await, "");
    // A note the space does not hold (or no id) is not found.
    for missing in [json!("nope"), json!(SPACE)] {
        let answer = call(Arc::clone(&front), ALICE, json!({ "noteId": missing }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer, json!({ "error": "Note not found" }));
    }

    // Direct: the open line becomes a space to-do, its line marked through the hub.
    let answer = call(Arc::clone(&front), ALICE, json!({ "noteId": NOTE }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            &answer["created"],
            &answer["linesMarked"],
            answer.get("notice")
        ),
        (&json!(1), &json!(true), None),
        "{answer}"
    );
    assert_eq!(answer["tasks"][0]["title"], "call ann");
    let anchor = w
        .scalar(&format!(
            "SELECT anchor FROM task_note_links WHERE note_id = '{NOTE}'"
        ))
        .await
        .unwrap();
    assert_eq!(made().await, format!("call ann:open:{SPACE}:{anchor}"));
    assert_eq!(
        stored().await,
        format!("# Plan\n- [ ] call ann ^todo-{anchor}\n- [x] filed\nprose\n")
    );
    // Again: the marked line is a to-do already, the ticked one is not asked for.
    let again = call(Arc::clone(&front), ALICE, json!({ "noteId": NOTE }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        again,
        json!({ "created": 0, "tasks": [], "linesMarked": true })
    );

    // Suggest: the asked-for ticked line becomes a done to-do, linked unmarked.
    w.exec(&format!(
        "UPDATE workspaces SET agent_edit_mode = 'suggest' WHERE id = '{SPACE}'"
    ))
    .await;
    let before = stored().await;
    let answer = call(
        Arc::clone(&front),
        ALICE,
        json!({ "noteId": NOTE, "lines": [2] }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        (
            &answer["created"],
            &answer["linesMarked"],
            &answer["notice"]
        ),
        (
            &json!(1),
            &json!(false),
            &json!("The note's lines were not marked: the note takes changes as proposals here")
        ),
        "{answer}"
    );
    assert_eq!(
        made().await,
        format!("call ann:open:{SPACE}:{anchor},filed:done:{SPACE}:-")
    );
    assert_eq!(stored().await, before);

    // Node's hub owns the space's notes: Node answers, nothing is written.
    let (_, node_front) = dark_world(pool.clone(), &["tasks"]);
    let handed = call(node_front, ALICE, json!({ "noteId": NOTE, "lines": [1] }))
        .await
        .unwrap();
    assert!(
        matches!(handed, Err(ToolError::NotExecuted(_))),
        "{handed:?}"
    );
    assert_eq!(
        made().await,
        format!("call ann:open:{SPACE}:{anchor},filed:done:{SPACE}:-")
    );
}

/// A space to-do made from a note line, with this front's live document hub
/// (`notes` and `gateway` dark, 3j-3b-8f): its status reaches its line
/// natively (`syncNoteLines` → `writeNoteBody` with `mirror`). A closed note
/// takes one tick revision per member run (`insertTickRevision`), an open
/// one the hub's merge; nothing is left owed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One note: closed-note runs, then the open note.
async fn dark_task_writes_8f_space_note_line_ticks_through_the_hub() {
    const LINE_A: &str = "d1d1d1d1-d1d1-4d1d-8d1d-d1d1d1d1d1d1";
    const LINE_B: &str = "d2d2d2d2-d2d2-4d2d-8d2d-d2d2d2d2d2d2";
    const NOTE: &str = "d3d3d3d3-d3d3-4d3d-8d3d-d3d3d3d3d3d3";
    let body = "- [ ] a line ^todo-abc123\n- [ ] b line ^todo-def456\n";
    let (_pg, pool) = start().await;
    let (w, front) = dark_world(
        pool.clone(),
        &["tasks", "gateway", "spaces", "rooms", "notes"],
    );
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES ('{SPACE}', '{BOB}', 'editor', NULL);
         INSERT INTO tasks (id, user_id, workspace_id, title) VALUES
           ('{LINE_A}', '{ALICE}', '{SPACE}', 'a line'), ('{LINE_B}', '{ALICE}', '{SPACE}', 'b line');
         INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
           ('{NOTE}', '{ALICE}', '{SPACE}', 'plan', 'Plan', '{body}', '{sha}');
         INSERT INTO task_note_links (task_id, note_id, anchor, created_by) VALUES
           ('{LINE_A}', '{NOTE}', 'abc123', '{ALICE}'), ('{LINE_B}', '{NOTE}', 'def456', '{ALICE}');",
        sha = octipus_collab::hub::sha256(body),
    ))
    .await;
    w.session("t-alice", ALICE, 3_600_000, 0).await;
    w.session("t-bob", BOB, 3_600_000, 0).await;
    let as_ = |token: &'static str| [("authorization", token), ("x-octipus-workspace", SPACE)];
    let (alice, bob) = (as_("Bearer t-alice"), as_("Bearer t-bob"));
    let status = |task: &'static str, who: [(&'static str, &'static str); 2], to: &'static str| {
        let w = &w;
        async move {
            let (s, row, kind) = w
                .call_json(
                    "PATCH",
                    &format!("/api/tasks/{task}"),
                    &who,
                    &json!({ "status": to }),
                )
                .await;
            assert_eq!(
                (s, kind, row["status"].as_str()),
                (StatusCode::OK, None, Some(to)),
                "{row}"
            );
        }
    };
    let stored = || {
        let w = &w;
        async move {
            w.scalar(&format!(
                "SELECT body || '|' || (body_sha256 = encode(sha256(convert_to(body, 'UTF8')), 'hex'))::text
                   FROM notes WHERE id = '{NOTE}'"
            ))
            .await
            .unwrap()
        }
    };
    let revisions = || {
        let w = &w;
        async move {
            w.scalar(&format!(
                "SELECT string_agg(authors::text || ':' || tick::text || ':' || (body = (SELECT body FROM notes WHERE id = '{NOTE}'))::text, ',' ORDER BY created_at)
                   FROM note_revisions WHERE note_id = '{NOTE}'"
            ))
            .await
        }
    };

    // Closed note: one member's run of ticks is one revision.
    status(LINE_A, bob, "done").await;
    assert_eq!(
        stored().await,
        "- [x] a line ^todo-abc123\n- [ ] b line ^todo-def456\n|true"
    );
    status(LINE_B, bob, "done").await;
    assert_eq!(
        stored().await,
        "- [x] a line ^todo-abc123\n- [x] b line ^todo-def456\n|true"
    );
    assert_eq!(revisions().await, Some(format!("{{{BOB}}}:true:true")));
    // Another member's tick is its own revision.
    status(LINE_A, alice, "open").await;
    assert_eq!(
        stored().await,
        "- [ ] a line ^todo-abc123\n- [x] b line ^todo-def456\n|true"
    );
    assert_eq!(
        revisions().await,
        Some(format!("{{{BOB}}}:true:false,{{{ALICE}}}:true:true"))
    );

    // Repeating a status is a no-op for the note and revision history.
    let before = stored().await;
    let history = revisions().await;
    status(LINE_A, alice, "open").await;
    assert_eq!(stored().await, before);
    assert_eq!(revisions().await, history);
    for (invalid, expected) in [
        (json!(null), StatusCode::UNPROCESSABLE_ENTITY),
        (json!("unknown"), StatusCode::BAD_REQUEST),
        (json!(42), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let (code, _, kind) = w
            .call_json(
                "PATCH",
                &format!("/api/tasks/{LINE_A}"),
                &alice,
                &json!({"status": invalid}),
            )
            .await;
        assert_eq!((code, kind), (expected, None));
        assert_eq!(stored().await, before);
        assert_eq!(revisions().await, history);
        assert_eq!(
            w.scalar(&format!("SELECT status FROM tasks WHERE id = '{LINE_A}'"))
                .await,
            Some("open".into())
        );
    }

    // Move fixture timestamps instead of sleeping across the join window.
    w.exec(&format!("UPDATE note_revisions SET created_at = created_at - interval '11 minutes' WHERE note_id = '{NOTE}'")).await;
    status(LINE_B, alice, "open").await;
    assert_eq!(
        stored().await,
        "- [ ] a line ^todo-abc123\n- [ ] b line ^todo-def456\n|true"
    );
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM note_revisions WHERE note_id = '{NOTE}'"
        ))
        .await,
        Some("3".into())
    );
    assert_eq!(w.scalar(&format!("SELECT count(*)::text FROM note_revisions WHERE note_id = '{NOTE}' AND created_at < now() - interval '10 minutes'")).await,
        Some("2".into()));
    // A non-tick revision by the same author also starts a new tick revision.
    w.exec(&format!("UPDATE note_revisions SET tick = false WHERE note_id = '{NOTE}' AND created_at > now() - interval '10 minutes'")).await;
    status(LINE_B, alice, "done").await;
    assert_eq!(
        w.scalar(&format!(
            "SELECT count(*)::text FROM note_revisions WHERE note_id = '{NOTE}'"
        ))
        .await,
        Some("4".into())
    );
    assert_eq!(stored().await, before);

    // Open note: the tick merges into the live text.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = w.app.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let (mut tab, _) = gateway_login(addr, "t-bob").await;
    send_frame(&mut tab, json!({"type": "doc.join", "noteId": NOTE})).await;
    next_frame(&mut tab, |f| f["type"] == "doc.sync").await;
    status(LINE_A, bob, "done").await;
    let docs = front.gateway_handler().unwrap().docs().await.unwrap();
    assert_eq!(
        docs.read_live(NOTE).await.map(|l| l.text),
        Some("- [x] a line ^todo-abc123\n- [x] b line ^todo-def456\n".to_owned())
    );
    assert_eq!(
        w.scalar("SELECT count(*)::text FROM task_note_links WHERE pending_checked IS NOT NULL")
            .await,
        Some("0".into())
    );
    tab.close(None).await.unwrap();
    drop(tab);
    server.abort();
    let _ = server.await;
    pool.close().await;
}

/// Review finding (C1bc-rest): the walker's production autonomy resolver
/// answers nothing in a shared workspace, even for the owner's own
/// unscoped full-autonomy environment (`executionEnvironmentFor` returns
/// `undefined` for a space caller), and still grants in a personal one.
#[tokio::test]
async fn pipeline_autonomy_never_answers_in_a_shared_workspace() {
    let (_pg, pool) = start().await;
    let w = World::new(pool.clone(), &[]);
    seed(&w).await;
    let env = json!([{
        "id": "env-1", "name": "Box", "userId": ALICE, "workspaceId": null, "backend": "host", "hostIdentity": true,
        "roots": ["/"], "enabled": true, "isDefault": true, "authority": "account",
        "pipelineAutonomy": true, "background": "automatic", "approval": "automatic", "revision": 2
    }]);
    w.exec(&format!(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', '{env}', 'json', 'security')"
    ))
    .await;
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::default()));
    let ctx = json!({ "executionEnvironmentId": "env-1" });
    let personal = octipus_api::pipeline_autonomy(&state, ALICE, Some(WS_A), &ctx)
        .await
        .unwrap();
    assert_eq!(
        personal.map(|e| (e.id, e.revision)),
        Some(("env-1".into(), 2))
    );
    assert_eq!(
        octipus_api::pipeline_autonomy(&state, ALICE, Some(SPACE), &ctx).await,
        Ok(None)
    );
    // A removed environment selected in a space is not reached either.
    let gone = json!({ "executionEnvironmentId": "gone" });
    assert_eq!(
        octipus_api::pipeline_autonomy(&state, ALICE, Some(SPACE), &gone).await,
        Ok(None)
    );
    assert!(
        octipus_api::pipeline_autonomy(&state, ALICE, Some(WS_A), &gone)
            .await
            .is_err()
    );
    pool.close().await;
}
