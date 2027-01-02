//! The dark gateway's c2s handler (`gateway::handlers`) over real sockets
//! and a throwaway Postgres (needs Docker; container label
//! `octipus-rust-test=1`, removed on drop).
//!
//! The Node-recorded sockets of `fixtures/node-recordings/40-gateway-native.json`
//! for `agent.stop`, `approval.respond`, `permission.respond`,
//! `session.stop`, `replay`, a foreign user's `session.stop`/`replay`,
//! `voice.set` and `remote.frame` replay through the Rust front: the frames
//! received equal Node's after the conformance placeholders.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;
use crate::saved;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use octipus_agent::service::{ChatConnection, ChatSend};
use octipus_agent::work_plan::{PlanUpdate, WorkPlanState, format_work_plan, revise_work_plan};
use octipus_api::gateway::BoxFut;
use octipus_api::gateway::handlers::ChatFrames;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const ADMIN: &str = "22222222-2222-4222-8222-222222222222";
const BOB: &str = "66666666-6666-4666-8666-666666666666";
const SESSION: &str = "44444444-4444-4444-8444-444444444444";
const MISSING: &str = "99999999-9999-4999-8999-999999999999";
const WAIT: Duration = Duration::from_secs(5);

/// A socket recording of the last Node version.
fn recording(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/fixtures/node-recordings/{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn baseline_socket(n: usize) -> Vec<Value> {
    let v = recording("40-gateway-native");
    v["ws"][n]["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["dir"] == "in")
        .map(|f| f["data"].clone())
        .collect()
}

/// Node's placeholders for this test's ids; event ids number from `first_id`.
struct Norm {
    uuids: HashMap<String, String>,
    ids: Mutex<HashMap<String, String>>,
    next_id: Mutex<u32>,
}

impl Norm {
    fn new(first_id: u32) -> Self {
        let uuids = [(ADMIN, 2), (SESSION, 4), (MISSING, 9), (BOB, 3)]
            .into_iter()
            .map(|(u, n)| (u.to_owned(), format!("<uuid:{n}>")))
            .collect();
        Self {
            uuids,
            ids: Mutex::default(),
            next_id: Mutex::new(first_id),
        }
    }

    fn apply(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => match s.strip_prefix("user:") {
                Some(u) if self.uuids.contains_key(u) => json!(format!("user:{}", self.uuids[u])),
                _ => json!(self.uuids.get(s).unwrap_or(s)),
            },
            Value::Array(a) => Value::Array(a.iter().map(|x| self.apply(x)).collect()),
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, x)| {
                        let x = match (k.as_str(), x) {
                            ("timestamp", _) => json!("<time>"),
                            ("id", Value::String(id)) if !self.uuids.contains_key(id) => {
                                json!(self.event_id(id))
                            }
                            _ => self.apply(x),
                        };
                        (k.clone(), x)
                    })
                    .collect(),
            ),
            _ => v.clone(),
        }
    }

    fn event_id(&self, id: &str) -> String {
        let mut ids = self.ids.lock().unwrap();
        if let Some(p) = ids.get(id) {
            return p.clone();
        }
        let mut n = self.next_id.lock().unwrap();
        let p = format!("<id:{n}>");
        *n += 1;
        ids.insert(id.to_owned(), p.clone());
        p
    }
}

/// Frames in a key-order independent order (the baseline sorts them).
fn sorted(mut v: Vec<Value>) -> Vec<Value> {
    fn canon(v: &Value) -> String {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<_> = m.iter().collect();
                keys.sort_by_key(|(k, _)| *k);
                let inner: Vec<String> = keys
                    .iter()
                    .map(|(k, x)| format!("{k:?}:{}", canon(x)))
                    .collect();
                format!("{{{}}}", inner.join(","))
            }
            Value::Array(a) => format!("[{}]", a.iter().map(canon).collect::<Vec<_>>().join(",")),
            _ => v.to_string(),
        }
    }
    v.sort_by_key(canon);
    v
}

async fn session_token(pool: &PgPool, token: &str, user: &str) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": "conformance_user", "isAdmin": true,
        "createdAt": iso(now), "expiresAt": iso(now + chrono::Duration::hours(1)),
        "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(token))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

struct Front {
    addr: SocketAddr,
    state: Arc<AppState>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Front {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn front(pool: &PgPool, env: &[(&str, &str)]) -> Front {
    let env: Env = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["gateway".into()])
            .with_native(Native::new(pool.clone(), env)),
    );
    let app = router(Arc::clone(&state));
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
    Front {
        addr,
        state,
        server,
    }
}

/// A signed-in socket subscribed to `*`, past its `permission.pending`.
async fn open(f: &Front, token: &str, got: &mut Vec<Value>) -> Ws {
    open_addr(f.addr, token, got).await
}

async fn open_addr(addr: SocketAddr, token: &str, got: &mut Vec<Value>) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    send(
        &mut ws,
        json!({"type": "auth", "method": "session_token", "credentials": {"token": token},
               "clientType": "webchat", "clientVersion": "1.0.0"}),
    )
    .await;
    // Node answers any frame that arrives while its session lookup is still
    // running with AUTH_REQUIRED: wait for auth_ok first.
    until(&mut ws, got, |v| v["type"] == "auth_ok").await;
    send(&mut ws, json!({"type": "subscribe", "patterns": ["*"]})).await;
    until(&mut ws, got, |v| v["type"] == "permission.pending").await;
    ws
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

async fn until(ws: &mut Ws, got: &mut Vec<Value>, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let next = match tokio::time::timeout_at(deadline, ws.next()).await {
            Ok(Some(Ok(next))) => next,
            Ok(end) => panic!("the socket ended ({end:?}) before the awaited frame; got {got:?}"),
            Err(late) => panic!("no awaited frame in {WAIT:?} ({late}); got {got:?}"),
        };
        if let Message::Text(t) = next {
            let v: Value = serde_json::from_str(&t).unwrap();
            got.push(v.clone());
            if done(&v) {
                return v;
            }
        }
    }
}

/// `settle`: everything sent before the pong has arrived; the pong is not
/// kept (the baseline filters nothing, but its sockets close after it).
async fn settle(ws: &mut Ws, got: &mut Vec<Value>) {
    send(ws, json!({"type": "ping"})).await;
    until(ws, got, |v| v["type"] == "pong").await;
    got.retain(|v| v["type"] != "pong");
}

/// What the baseline keeps of a socket: frames other than `auth_ok`.
fn kept(got: &[Value], norm: &Norm) -> Vec<Value> {
    sorted(
        got.iter()
            .filter(|v| v["type"] != "auth_ok")
            .map(|v| norm.apply(v))
            .collect(),
    )
}

fn expected(n: usize) -> Vec<Value> {
    sorted(
        baseline_socket(n)
            .into_iter()
            .filter(|v| v["type"] != "auth_ok")
            .collect(),
    )
}

async fn eventually(cond: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not reached"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn world() -> (common::Pg, PgPool) {
    let (pg, _, pool) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ADMIN}', 'conformance_user', true),
           ('{BOB}', 'bob', false);
         INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{ADMIN}', 'default', 'Default', 'default', true, 'personal'),
           ('{BOB}', 'default', 'Default', 'default-b', true, 'personal');
         INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{SESSION}', '{ADMIN}', 'webchat', 'w');"
    )))
    .execute(&pool)
    .await
    .unwrap_or_else(|e| panic!("seed: {e}"));
    session_token(&pool, "admin-token", ADMIN).await;
    session_token(&pool, "bob-token", BOB).await;
    (pg, pool)
}

#[tokio::test]
async fn agent_and_session_frames_answer_like_node() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[("MODULES_ENABLED", "voice")]).await;

    // Socket 3: unknown ids for agent.stop, approval.respond, permission.respond.
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    send(&mut ws, json!({"type": "agent.stop", "agentId": MISSING})).await;
    until(&mut ws, &mut got, |v| v["code"] == "AGENT_NOT_FOUND").await;
    send(
        &mut ws,
        json!({"type": "approval.respond", "requestId": MISSING, "response": "yes", "approved": true}),
    )
    .await;
    until(&mut ws, &mut got, |v| v["type"] == "error").await;
    send(
        &mut ws,
        json!({"type": "permission.respond", "requestId": MISSING, "approved": false}),
    )
    .await;
    until(&mut ws, &mut got, |v| v["code"] == "PERMISSION_ERROR").await;
    until(&mut ws, &mut got, |v| v["type"] == "permission.pending").await;
    settle(&mut ws, &mut got).await;
    assert_eq!(kept(&got, &Norm::new(1)), expected(3));
    drop(ws);

    // Socket 4: session.stop twice, replay after the first, without a
    // cursor, and of a missing session.
    let norm = Norm::new(10);
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    send(
        &mut ws,
        json!({"type": "session.stop", "sessionId": SESSION}),
    )
    .await;
    let first = until(&mut ws, &mut got, |v| {
        v["event"]["type"] == "session.stopped"
    })
    .await;
    norm.event_id(first["event"]["id"].as_str().unwrap());
    send(
        &mut ws,
        json!({"type": "session.stop", "sessionId": SESSION}),
    )
    .await;
    until(&mut ws, &mut got, |v| {
        v["event"]["type"] == "session.stopped"
    })
    .await;
    send(
        &mut ws,
        json!({"type": "replay", "sessionId": SESSION, "afterEventId": first["event"]["id"]}),
    )
    .await;
    let replay = until(&mut ws, &mut got, |v| v["type"] == "replay").await;
    assert_eq!(replay["gap"], false);
    send(&mut ws, json!({"type": "replay", "sessionId": SESSION})).await;
    until(&mut ws, &mut got, |v| v["type"] == "replay").await;
    send(
        &mut ws,
        json!({"type": "replay", "sessionId": MISSING, "afterEventId": first["event"]["id"]}),
    )
    .await;
    until(&mut ws, &mut got, |v| v["code"] == "SESSION_NOT_FOUND").await;
    settle(&mut ws, &mut got).await;
    assert_eq!(kept(&got, &norm), expected(4));
    drop(ws);

    // Socket 5, without its chat.steer: another user is refused.
    let mut got = vec![];
    let mut ws = open(&f, "bob-token", &mut got).await;
    send(
        &mut ws,
        json!({"type": "session.stop", "sessionId": SESSION}),
    )
    .await;
    until(&mut ws, &mut got, |v| v["type"] == "error").await;
    send(
        &mut ws,
        json!({"type": "replay", "sessionId": SESSION, "afterEventId": "x"}),
    )
    .await;
    until(&mut ws, &mut got, |v| v["type"] == "error").await;
    settle(&mut ws, &mut got).await;
    let want: Vec<Value> = expected(5)
        .into_iter()
        .filter(|v| v.get("sessionId").is_none())
        .collect();
    assert_eq!(kept(&got, &Norm::new(1)), want);
    drop(ws);

    // Socket 8: voice.set on, off, and off for a session not held: no frame.
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    for (sid, on) in [(SESSION, true), (SESSION, false), (MISSING, false)] {
        send(
            &mut ws,
            json!({"type": "voice.set", "sessionId": sid, "on": on}),
        )
        .await;
    }
    settle(&mut ws, &mut got).await;
    assert_eq!(kept(&got, &Norm::new(1)), expected(8));
    let handler = f.state.gateway_handler().unwrap();
    // The frames' tails are async: the pong does not wait for them.
    eventually(|| !handler.voice_mode(SESSION, ADMIN)).await;
    send(
        &mut ws,
        json!({"type": "voice.set", "sessionId": SESSION, "on": true}),
    )
    .await;
    eventually(|| handler.voice_mode(SESSION, ADMIN)).await;
    // Closing the only connection holding it takes the session out.
    ws.close(None).await.unwrap();
    eventually(|| !handler.voice_mode(SESSION, ADMIN)).await;

    // Socket 13: remote.frame while visiting is off.
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    send(
        &mut ws,
        json!({"type": "remote.frame", "remoteSpaceId": MISSING, "frame": {"type": "ping"}}),
    )
    .await;
    until(&mut ws, &mut got, |v| v["type"] == "remote.event").await;
    settle(&mut ws, &mut got).await;
    assert_eq!(kept(&got, &Norm::new(1)), expected(13));
}

#[tokio::test]
async fn voice_off_scoped_tokens_and_unported_frames() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    // Voice module off: refused before anything changes.
    send(
        &mut ws,
        json!({"type": "voice.set", "sessionId": SESSION, "on": true}),
    )
    .await;
    let off = until(&mut ws, &mut got, |v| v["type"] == "error").await;
    assert_eq!(
        off,
        json!({"type": "error", "code": "FORBIDDEN", "message": "Voice is switched off on this install"})
    );
    // Visiting is off: refused before any pointer row is read.
    send(
        &mut ws,
        json!({"type": "remote.frame", "remoteSpaceId": MISSING, "frame": {"type": "room.post", "roomId": MISSING, "content": "hi"}}),
    )
    .await;
    let refused = until(&mut ws, &mut got, |v| v["type"] == "remote.event").await;
    assert_eq!(refused["event"]["code"], "FORBIDDEN");
    // No chat service installed yet.
    send(
        &mut ws,
        json!({"type": "chat.interject", "sessionId": SESSION, "content": "x"}),
    )
    .await;
    let e = until(&mut ws, &mut got, |v| v["type"] == "error").await;
    assert_eq!(e["code"], "NO_HANDLER", "{e}");
}

/// Every `command` frame a Node-recorded socket of `scenario` sent, and
/// the `command.result` frames it received.
fn baseline_commands(scenario: &str) -> Vec<(Vec<Value>, Vec<Value>)> {
    let v = recording(scenario);
    v["ws"]
        .as_array()
        .unwrap()
        .iter()
        .map(|socket| {
            let frames = socket["frames"].as_array().unwrap();
            let of = |dir: &str, kind: &str| -> Vec<Value> {
                frames
                    .iter()
                    .filter(|f| f["dir"] == dir && f["data"]["type"] == kind)
                    .map(|f| f["data"].clone())
                    .collect()
            };
            (of("out", "command"), of("in", "command.result"))
        })
        .collect()
}

#[tokio::test]
async fn baseline_command_frames_replay_like_node() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let mut replayed = 0;
    for scenario in ["27-expert-routing-flow", "28-expert-registry-parity"] {
        for (sent, want) in baseline_commands(scenario) {
            assert!(!sent.is_empty(), "{scenario}: a socket without a command");
            let mut got = vec![];
            let mut ws = open(&f, "admin-token", &mut got).await;
            got.clear();
            for frame in sent {
                send(&mut ws, frame).await;
                until(&mut ws, &mut got, |v| v["type"] == "command.result").await;
                replayed += 1;
            }
            settle(&mut ws, &mut got).await;
            let norm = Norm::new(1);
            assert_eq!(kept(&got, &norm), sorted(want), "{scenario}");
        }
    }
    assert_eq!(replayed, 10);
}

/// One `command` frame's `command.result`.
async fn command(ws: &mut Ws, frame: Value) -> Value {
    let mut got = vec![];
    let mut m = json!({"type": "command"});
    m.as_object_mut()
        .unwrap()
        .extend(frame.as_object().unwrap().clone());
    send(ws, m).await;
    until(ws, &mut got, |v| v["type"] == "command.result").await
}

fn result(v: &Value) -> &str {
    v["result"]
        .as_str()
        .unwrap_or_else(|| panic!("no result: {v}"))
}

/// `/proposals` lists what was learned in the workspace of the chat, and what
/// was learned in none.
#[tokio::test]
async fn proposals_are_those_of_the_chats_workspace() {
    const A: &str = "bbbbbbbb-0000-4000-8000-0000000000a9";
    const B: &str = "bbbbbbbb-0000-4000-8000-0000000000b9";
    let (_pg, pool) = world().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DELETE FROM skill_proposals;
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES ('{B}', '{ADMIN}', 'b9', 'B', 'b9', 'personal');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{B}', '{ADMIN}', '{B}', 'webchat', 'b9');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
         SELECT '{A}', '{ADMIN}', id, 'webchat', 'a9' FROM workspaces WHERE user_id = '{ADMIN}' AND is_default;
         INSERT INTO skill_proposals (user_id, fingerprint, name, description, draft_prompt_template, kind, status, last_exemplar_at, workspace_id)
         SELECT '{ADMIN}', n, n, 'd', 'x', 'skill', 'pending', now(), w FROM (
           SELECT 'learned-b' AS n, '{B}'::uuid AS w UNION ALL SELECT 'learned-nowhere', NULL
           UNION ALL SELECT 'learned-default', id FROM workspaces WHERE user_id = '{ADMIN}' AND is_default) x;"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut rust = open(&f, "admin-token", &mut got).await;
    for (frame, here, elsewhere) in [
        (
            json!({"name": "proposals", "sessionId": B}),
            "learned-b",
            "learned-default",
        ),
        (
            json!({"name": "proposals", "sessionId": A}),
            "learned-default",
            "learned-b",
        ),
    ] {
        let reply = command(&mut rust, frame).await;
        let text = result(&reply);
        assert!(
            text.contains(here) && text.contains("learned-nowhere") && !text.contains(elsewhere),
            "{text}"
        );
    }
}

/// Node's saved command results, rather than source-derived strings.
#[tokio::test]
async fn command_registry_stateless_results_match_node() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut rust = open(&f, "admin-token", &mut got).await;
    for name in [
        "Expert",
        " ",
        "compact",
        "clear",
        "work-plan",
        "work-plan-status",
        "plan-feedback",
        "model",
        "cost",
        "history",
        "plan",
        "mcp",
        "?",
    ] {
        let frame = json!({"name": name});
        let actual = command(&mut rust, frame).await;
        let mut want = saved::saved("commands", name);
        if let Some(text) = want["result"].as_str() {
            // `--workspace` came after them.
            want["result"] =
                json!(text.replace("|auto [--global]", "|auto [--global|--workspace]"));
        }
        assert_eq!(actual, want, "command {name:?}");
    }
    rust.close(None).await.unwrap();
}

/// Privilege changes must take effect on an already authenticated socket.
#[tokio::test]
async fn commands_recheck_admin_after_role_and_activity_changes() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    for (admin, active, allowed) in [
        (true, true, true),
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        sqlx::query("UPDATE users SET is_admin = $1, is_active = $2 WHERE id = $3::uuid")
            .bind(admin)
            .bind(active)
            .bind(ADMIN)
            .execute(&pool)
            .await
            .unwrap();
        let help = command(&mut ws, json!({"name": "H"})).await;
        assert_eq!(result(&help).contains("/reload-extensions"), allowed);
        let reply = command(&mut ws, json!({"name": "ReLoAd"})).await;
        assert_eq!(reply["name"], "ReLoAd");
        assert_eq!(
            result(&reply),
            if allowed {
                "Reloaded extensions (0 active)."
            } else {
                "Insufficient permissions for /reload-extensions."
            }
        );
    }
    ws.close(None).await.unwrap();
}

/// Refused session switches preserve connection state and cannot mutate peers.
#[tokio::test]
async fn command_session_refusals_preserve_adoption_and_isolate_connections() {
    let (_pg, pool) = world().await;
    sqlx::query("INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ($1::uuid, $2::uuid, 'webchat', 'bob')")
        .bind(MISSING).bind(BOB).execute(&pool).await.unwrap();
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut admin = open(&f, "admin-token", &mut got).await;
    let mut bob = open(&f, "bob-token", &mut got).await;
    command(&mut admin, json!({"name": "status", "sessionId": SESSION})).await;
    command(&mut bob, json!({"name": "status", "sessionId": MISSING})).await;
    for session in [MISSING] {
        let reply = command(
            &mut admin,
            json!({"name": "plan", "sessionId": session, "args": {"mode": "on"}}),
        )
        .await;
        assert_eq!(
            reply,
            json!({"type": "command.result", "name": "plan", "result": null, "error": "Session not found"})
        );
        let status = command(&mut admin, json!({"name": "status"})).await;
        assert!(result(&status).starts_with("Session: 44444444\n"));
    }
    let bob_status = command(&mut bob, json!({"name": "status"})).await;
    assert!(result(&bob_status).starts_with("Session: 99999999\n"));
    let modes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sessions WHERE context->>'planMode' = 'true'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(modes, 0);
    // Schema rejects malformed UUIDs before command dispatch.
    send(
        &mut admin,
        json!({"type": "command", "name": "plan", "sessionId": "not-a-uuid"}),
    )
    .await;
    let invalid = until(&mut admin, &mut got, |v| v["type"] == "error").await;
    assert_eq!(invalid["code"], "INVALID_MESSAGE");
    assert_eq!(
        invalid["message"],
        "Invalid message: sessionId — Invalid UUID"
    );
    let status = command(&mut admin, json!({"name": "status"})).await;
    assert!(result(&status).starts_with("Session: 44444444\n"));
    // Terminal clients allocate UUIDs before first message: missing rows are allowed.
    let fresh = "99999999-9999-4999-8999-999999999998";
    let status = command(&mut admin, json!({"name": "status", "sessionId": fresh})).await;
    assert!(result(&status).starts_with("Session: 99999999\n"));
    admin.close(None).await.unwrap();
    bob.close(None).await.unwrap();
}

/// Last-50 boundary excludes internal/tool rows and other sessions.
#[tokio::test]
async fn command_history_limits_visible_messages_and_keeps_chronological_order() {
    let (_pg, pool) = world().await;
    sqlx::query("INSERT INTO messages (session_id, role, content, created_at) SELECT $1::uuid, 'user', 'visible-' || n, TIMESTAMPTZ '2026-01-01 00:00:00Z' + n * interval '1 second' FROM generate_series(1, 51) n")
        .bind(SESSION).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO messages (session_id, role, content, metadata, created_at) VALUES ($1::uuid, 'assistant', 'hidden', '{\"visibility\":\"internal\"}', TIMESTAMPTZ '2026-01-02 00:00:00Z'), ($1::uuid, 'assistant', 'working', '{\"kind\":\"progress\"}', TIMESTAMPTZ '2026-01-02 00:00:00Z')")
        .bind(SESSION).execute(&pool).await.unwrap();
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    let reply = command(&mut ws, json!({"name": "history", "sessionId": SESSION})).await;
    let rows = reply["data"].as_array().unwrap();
    assert_eq!(rows.len(), 50);
    assert_eq!(rows[0]["content"], "visible-2");
    assert_eq!(rows[49]["content"], "visible-51");
    assert!(!result(&reply).contains("hidden"));
    ws.close(None).await.unwrap();
}

/// A measured socket round-trip benchmark, without a host-load latency cutoff.
#[tokio::test]
async fn command_dispatch_round_trip_benchmark() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    let start = std::time::Instant::now();
    for n in 0..20 {
        let name = format!("unknown-{n}");
        let reply = command(&mut ws, json!({"name": name})).await;
        assert_eq!(reply["name"], name);
        assert_eq!(
            result(&reply),
            format!("Unknown command: /{name}. Use /help to see available commands.")
        );
    }
    eprintln!(
        "command socket benchmark: 20 round trips in {:?}",
        start.elapsed()
    );
    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn commands_answer_with_node_texts() {
    let (_pg, pool) = world().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO sessions (id, user_id, channel_type, channel_id, title) VALUES
           ('{MISSING}', '{BOB}', 'webchat', 'b', 'Bob');
         INSERT INTO messages (session_id, role, content, created_at) VALUES
           ('{SESSION}', 'user', 'first   question', now() - interval '2 minutes'),
           ('{SESSION}', 'assistant', 'an answer', now() - interval '1 minute'),
           ('{SESSION}', 'assistant', '   ', now());
         UPDATE sessions SET message_count = 3 WHERE id = '{SESSION}';
         INSERT INTO cost_log (user_id, session_id, model_name, input_tokens, output_tokens, total_cost)
           VALUES ('{ADMIN}', '{SESSION}', 'm', 1200, 34, 0.5);"
    )))
    .execute(&pool)
    .await
    .unwrap_or_else(|e| panic!("seed: {e}"));
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut admin = open(&f, "admin-token", &mut got).await;
    let mut bob = open(&f, "bob-token", &mut got).await;

    // Unknown, empty and alias names; the frame's own name is echoed.
    let r = command(&mut admin, json!({"name": "Expert"})).await;
    assert_eq!(
        r,
        json!({"type": "command.result", "name": "Expert",
               "result": "Unknown command: /expert. Use /help to see available commands."})
    );
    let r = command(&mut admin, json!({"name": " "})).await;
    assert_eq!(
        r,
        json!({"type": "command.result", "name": " ", "result": null, "error": "Unknown command"})
    );
    let help = command(&mut admin, json!({"name": "?"})).await;
    assert!(result(&help).starts_with("Available commands:\n  /skills — List or select skills"));
    assert!(result(&help).contains("  /help (/h, /?) — List available commands"));
    assert!(result(&help).contains("/reload-extensions (/reload)"));
    // Admin-only commands are hidden and refused for others.
    let help = command(&mut bob, json!({"name": "help"})).await;
    assert!(!result(&help).contains("/reload-extensions"));
    let r = command(&mut bob, json!({"name": "reload"})).await;
    assert_eq!(
        result(&r),
        "Insufficient permissions for /reload-extensions."
    );
    let r = command(&mut bob, json!({"name": "mcp"})).await;
    assert_eq!(
        result(&r),
        "MCP server status and reconnects need an admin account."
    );
    let r = command(&mut admin, json!({"name": "mcp"})).await;
    assert_eq!(
        result(&r),
        "No MCP servers configured. Add one on the MCP page."
    );

    // No session yet.
    let r = command(&mut admin, json!({"name": "work-plan-status"})).await;
    assert_eq!(r["result"], Value::Null);
    assert!(r.get("error").is_none());
    for name in ["work-plan", "model", "plan", "clear", "history", "cost"] {
        let r = command(&mut admin, json!({"name": name})).await;
        assert_eq!(result(&r), "No active session.", "{name}");
    }
    let r = command(&mut admin, json!({"name": "compact"})).await;
    assert_eq!(result(&r), "No active session to compact.");
    let r = command(&mut admin, json!({"name": "status"})).await;
    assert_eq!(result(&r), "Session: none\nAgents: 0 running / 0 total");
    let r = command(&mut admin, json!({"name": "abort"})).await;
    assert_eq!(result(&r), "No running agents to stop.");

    // A foreign session is refused and not adopted.
    let r = command(&mut admin, json!({"name": "status", "sessionId": MISSING})).await;
    assert_eq!(
        r,
        json!({"type": "command.result", "name": "status", "result": null, "error": "Session not found"})
    );
    // The own session is adopted for this and later commands.
    let r = command(&mut admin, json!({"name": "s", "sessionId": SESSION})).await;
    assert_eq!(result(&r), "Session: 44444444\nAgents: 0 running / 0 total");
    let r = command(&mut admin, json!({"name": "work-plan"})).await;
    assert_eq!(result(&r), "No plan published yet.");
    let r = command(
        &mut admin,
        json!({"name": "plan-feedback", "args": {"t": "more"}}),
    )
    .await;
    assert_eq!(result(&r), "No plan published yet.");
    // A published plan takes feedback once per revision, and its clients hear of it.
    let parsed = PlanUpdate::parse(
        &json!({"revision": 0, "title": "T", "goal": "G", "summary": "S",
        "steps": [{"id": "a", "title": "A", "status": "pending", "evidence": ""}]}),
    )
    .unwrap();
    let plan = revise_work_plan(
        &WorkPlanState::default(),
        parsed,
        "2026-01-01T00:00:00.000Z",
        || "p1".into(),
    )
    .unwrap();
    sqlx::query("UPDATE sessions SET metadata = jsonb_build_object('workPlan', $1::jsonb) WHERE id = $2::uuid")
        .bind(serde_json::to_string(&plan).unwrap())
        .bind(SESSION)
        .execute(&pool)
        .await
        .unwrap();
    let r = command(&mut admin, json!({"name": "work-plan-status"})).await;
    assert_eq!(
        r["result"].as_str(),
        Some(format_work_plan(&plan, true).as_str())
    );
    let r = command(
        &mut admin,
        json!({"name": "plan-feedback", "args": {"t": "${vault.x}"}}),
    )
    .await;
    assert!(
        result(&r).starts_with("Vault interpolation is disabled"),
        "{r}"
    );
    // Saved, then published, then answered (Node's order).
    let mut seen = vec![];
    send(
        &mut admin,
        json!({"type": "command", "name": "plan-feedback", "args": {"t": "please", "u": "also tests"}}),
    )
    .await;
    let r = until(&mut admin, &mut seen, |v| v["type"] == "command.result").await;
    assert!(result(&r).starts_with("Feedback saved as pending."), "{r}");
    let ev = seen
        .iter()
        .find(|v| v["type"] == "event")
        .expect("plan_updated event");
    assert_eq!(ev["event"]["type"], "session.plan_updated");
    assert_eq!(ev["event"]["payload"]["revision"], plan.revision + 1);
    let stored: String =
        sqlx::query_scalar("SELECT (metadata->'workPlan')::text FROM sessions WHERE id = $1::uuid")
            .bind(SESSION)
            .fetch_one(&pool)
            .await
            .unwrap();
    let stored = WorkPlanState::from_stored(Some(&serde_json::from_str(&stored).unwrap())).unwrap();
    let feedback = &stored.current.unwrap().feedback;
    assert_eq!(feedback.len(), 1);
    assert_eq!(feedback[0].text, "please also tests");

    let r = command(&mut admin, json!({"name": "history"})).await;
    assert_eq!(result(&r), "❯ first   question\n\n  an answer");
    assert_eq!(r["data"].as_array().unwrap().len(), 2);
    assert_eq!(r["data"][0]["role"], "user");
    let r = command(&mut admin, json!({"name": "cost"})).await;
    assert_eq!(
        result(&r),
        "📊 Session token usage:\n  Input: 1,200 tokens\n  Output: 34 tokens\n  Total: 1,234 tokens\n  Requests: 1\n  Cost: $0.5000"
    );
    let r = command(&mut admin, json!({"name": "sessions"})).await;
    let line = result(&r);
    assert!(line.starts_with(" 1  44444444  "), "{line}");
    assert!(line.ends_with("  3 msg  first question"), "{line}");
    assert_eq!(r["data"][0]["title"], "first question");
    assert_eq!(r["data"][0]["channel"], "webchat");

    let r = command(&mut admin, json!({"name": "plan", "args": {"m": "on"}})).await;
    assert!(result(&r).starts_with("Plan mode ON"));
    assert_eq!(r["data"], json!({"planMode": true}));
    let r = command(&mut admin, json!({"name": "work-plan-status"})).await;
    assert_eq!(r["data"], json!({"planMode": true}));
    let r = command(&mut admin, json!({"name": "plan"})).await;
    assert!(result(&r).starts_with("Plan mode OFF"));
    let on: bool = sqlx::query_scalar(
        "SELECT (context->>'planMode')::boolean FROM sessions WHERE id = $1::uuid",
    )
    .bind(SESSION)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!on);
    let r = command(&mut admin, json!({"name": "cls"})).await;
    assert_eq!(result(&r), "[clear]");
    let cleared: bool = sqlx::query_scalar(
        "SELECT context ? 'clearedAt' AND context ? 'conversationGeneration' FROM sessions WHERE id = $1::uuid",
    )
    .bind(SESSION)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(cleared);

    let r = command(&mut admin, json!({"name": "model"})).await;
    assert_eq!(
        result(&r),
        "No session override set. Root agent will use the configured default. Use `/model <id>` to switch."
    );
    assert_eq!(r["data"], json!({"current": null, "models": []}));
    let r = command(&mut admin, json!({"name": "model", "args": {"a": "list"}})).await;
    assert_eq!(
        result(&r),
        "No models configured. Add models in the Models page."
    );
    let r = command(&mut admin, json!({"name": "model", "args": {"a": "nope"}})).await;
    assert_eq!(
        result(&r),
        "No model named `nope`. Use `/model list` to see available models."
    );
    let r = command(&mut admin, json!({"name": "model", "args": {"a": "clear"}})).await;
    assert_eq!(result(&r), "No session override was active.");

    let r = command(
        &mut admin,
        json!({"name": "persona", "args": {"a": "tone", "b": "loud"}}),
    )
    .await;
    assert_eq!(
        result(&r),
        "Unknown tone \"loud\". Valid: dry | playful | neutral | professional | terse | verbose."
    );
    let r = command(&mut admin, json!({"name": "persona"})).await;
    assert_eq!(
        result(&r),
        "**Active persona**: Octipus (octipus)\nTone: dry   Narration: minimal   Pronouns: it/we"
    );
    let r = command(
        &mut admin,
        json!({"name": "persona", "args": {"a": "arm", "b": "nobody", "c": "x"}}),
    )
    .await;
    assert!(
        result(&r).starts_with("Unknown role \"nobody\". Valid roles: "),
        "{r}"
    );

    // Session compaction runs in Rust (compared with Node in
    // `compact_with_a_session_matches_node`): an empty session has
    // nothing to summarise.
    let r = command(&mut admin, json!({"name": "compact"})).await;
    assert_eq!(
        result(&r),
        "Session was not compacted: no summarizable history, an empty summary, or the session changed. Recent messages are preserved."
    );
}

/// `/model` on the socket sets the override the root turn reads (the REST
/// command port runs on the same handler), kept with its session.
#[tokio::test]
async fn model_command_sets_the_override_turns_read() {
    let (_pg, pool) = world().await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, is_enabled) VALUES ('Mine', 'ollama', 'llama3:8b', true)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let f = front(&pool, &[]).await;
    let mut ws = open(&f, "admin-token", &mut vec![]).await;
    let seen = async || -> Option<String> {
        sqlx::query_scalar("SELECT context->>'modelChoice' FROM sessions WHERE id = $1::uuid")
            .bind(SESSION)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let r = command(
        &mut ws,
        json!({"name": "model", "sessionId": SESSION, "args": {"a": "mine"}}),
    )
    .await;
    assert!(
        result(&r).starts_with("Root agent model switched to `llama3:8b`"),
        "{r}"
    );
    assert_eq!(seen().await.as_deref(), Some("Mine"));
    command(
        &mut ws,
        json!({"name": "model", "sessionId": SESSION, "args": {"a": "clear"}}),
    )
    .await;
    assert_eq!(seen().await, None);

    // Chosen before the first message: the TUI has only picked the id.
    let r = command(
        &mut ws,
        json!({"name": "model", "sessionId": FRESH, "args": {"a": "mine"}}),
    )
    .await;
    assert!(
        result(&r).starts_with("Root agent model switched to"),
        "{r}"
    );
    let kept: String =
        sqlx::query_scalar("SELECT context->>'modelChoice' FROM sessions WHERE id = $1::uuid")
            .bind(FRESH)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kept, "Mine");

    // So is plan mode, which said ON and kept nothing.
    let unsent = "88888888-8888-4888-8888-888888888888";
    let r = command(
        &mut ws,
        json!({"name": "plan", "sessionId": unsent, "args": {"m": "on"}}),
    )
    .await;
    assert!(result(&r).starts_with("Plan mode ON"), "{r}");
    let r = command(&mut ws, json!({"name": "work-plan-status"})).await;
    assert_eq!(r["data"], json!({"planMode": true}));
    pool.close().await;
}

const FRESH: &str = "77777777-7777-4777-8777-777777777777";

/// The fixed state the stateful commands start from: two learned skills
/// (one owner-edited), five pending proposals plus a row merged into the
/// first, no selections, no `FRESH` session.
async fn reset_command_state(pool: &PgPool) {
    use sha2::Digest;
    let base = format!("{:x}", sha2::Sha256::digest("Push it.\nTag it."));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DELETE FROM skill_selections; DELETE FROM skill_proposals;
         DELETE FROM skills WHERE user_id = '{ADMIN}';
         DELETE FROM sessions WHERE id = '{FRESH}';
         INSERT INTO skills (id, name, description, content, category, user_id, owner_edited_at) VALUES
           ('sk-learned', 'Deploy Steps', 'How to deploy', 'Push it.\nTag it.', 'general', '{ADMIN}', NULL),
           ('sk-edited', 'Locked One', 'Edited by hand', 'mine', 'general', '{ADMIN}', '2026-01-02T03:04:05Z');
         INSERT INTO skill_proposals (id, user_id, fingerprint, name, description, draft_prompt_template,
             exemplar_count, last_exemplar_at, status, kind, target_skill_id, patch_old_text, patch_new_text,
             base_content_hash, merged_into_id, created_at) VALUES
           ('a0000000-0000-4000-8000-000000000001', '{ADMIN}', 'f1', 'Release Notes', 'Write notes', 'Collect the merged PRs.',
             3, now(), 'pending', 'skill', NULL, NULL, NULL, NULL, NULL, '2026-01-01T00:00:01Z'),
           ('a0000000-0000-4000-8000-000000000002', '{ADMIN}', 'f2', 'Deploy Steps', 'Sharpen the push', '',
             1, now(), 'pending', 'patch', 'sk-learned', 'Push it.', 'Push it to main.', '{base}', NULL, '2026-01-01T00:00:02Z'),
           ('a0000000-0000-4000-8000-000000000003', '{ADMIN}', 'f3', 'deploy  steps', 'Deploy, merged', 'Push, tag, announce.',
             1, now(), 'pending', 'skill', NULL, NULL, NULL, NULL, NULL, '2026-01-01T00:00:03Z'),
           ('a0000000-0000-4000-8000-000000000004', '{ADMIN}', 'f4', 'Locked One', 'Would overwrite', 'theirs',
             1, now(), 'pending', 'skill', NULL, NULL, NULL, NULL, NULL, '2026-01-01T00:00:04Z'),
           ('a0000000-0000-4000-8000-000000000005', '{ADMIN}', 'f5', 'Deploy Steps', 'Stale patch', '',
             1, now(), 'pending', 'patch', 'sk-learned', 'Tag it.', 'Tag and push it.', 'stale', NULL, '2026-01-01T00:00:05Z'),
           ('a0000000-0000-4000-8000-000000000006', '{ADMIN}', 'f6', 'Release Notes', 'Merged twin', 'x',
             1, now(), 'merged', 'skill', NULL, NULL, NULL, NULL, 'a0000000-0000-4000-8000-000000000001', '2026-01-01T00:00:06Z');"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// A `/skills` reply with its lines sorted: the skills are listed in
/// table order, and [`reset_command_state`] may put its rows into space that
/// Postgres freed in between.
fn any_order(mut reply: Value) -> Value {
    if reply["name"] == "skills"
        && let Some(text) = reply["result"].as_str()
    {
        let mut lines: Vec<&str> = text.lines().collect();
        lines.sort_unstable();
        reply["result"] = lines.join("\n").into();
    }
    reply
}

/// What the stateful commands may have written, without generated ids
/// and clocks.
async fn command_state(pool: &PgPool) -> Value {
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object(
           'skills', (SELECT coalesce(json_agg(json_build_object('name', name, 'description', description,
               'content', content, 'category', category, 'system', is_system, 'edited', owner_edited_at IS NOT NULL,
               'embedded', description_hash IS NOT NULL) ORDER BY name, description), '[]') FROM skills WHERE user_id = '{ADMIN}'),
           'proposals', (SELECT json_agg(json_build_object('id', p.id, 'status', p.status, 'skill', s.name,
               'untilDays', round(extract(epoch FROM p.rejected_until - now()) / 86400)) ORDER BY p.id) FROM skill_proposals p
               LEFT JOIN skills s ON s.id = p.promoted_skill_id),
           'selections', (SELECT coalesce(json_agg(json_build_object('skill', skill_id, 'scope', scope, 'mode', mode)
               ORDER BY skill_id, scope), '[]') FROM skill_selections),
           'fresh', (SELECT json_build_object('user', user_id, 'workspace', workspace_id IS NOT NULL, 'channel', channel_type,
               'channelId', channel_id, 'title', title, 'status', status, 'kind', kind) FROM sessions WHERE id = '{FRESH}'))::text"
    )))
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// `/skills`, `/proposals` and `/changes` change and read real state: each
/// step starts from the same rows, and the reply and the rows afterwards must
/// equal the ones saved from Node.
#[tokio::test]
async fn stateful_commands_match_node() {
    let (_pg, pool) = world().await;
    // The built-in skills are there from the first boot on.
    assert!(octipus_db::seed::seed(&pool).await.is_empty());
    let ws = tempfile::tempdir().unwrap();
    let root = ws
        .path()
        .join(format!("users/{ADMIN}/workspaces/default/files"));
    std::fs::create_dir_all(root.join("dir with space")).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(root.join("gone.txt"), "bye\n").unwrap();
    git(&root, &["add", "."]);
    git(
        &root,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "init",
        ],
    );
    std::fs::write(root.join("a.txt"), "one\nthree\n").unwrap();
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    std::fs::write(root.join("dir with space/new file.md"), "hi\n").unwrap();
    let ws_path = ws.path().to_str().unwrap();
    let f = front(&pool, &[("WORKSPACE_PATH", ws_path)]).await;
    let mut got = vec![];
    let mut rust = open(&f, "admin-token", &mut got).await;
    let steps: Vec<Value> = [
        json!({"name": "proposals"}),
        json!({"name": "proposals", "args": {"action": "approve", "index": "1"}}),
        json!({"name": "proposals", "args": {"action": "Approve", "index": "2"}}),
        json!({"name": "proposals", "args": {"action": "approve", "index": "3"}}),
        json!({"name": "proposals", "args": {"action": "approve", "index": "4"}}),
        json!({"name": "proposals", "args": {"action": "approve", "index": "5"}}),
        json!({"name": "proposals", "args": {"action": "reject", "index": "1"}}),
        json!({"name": "proposals", "args": {"action": "reject", "index": "6"}}),
        json!({"name": "proposals", "args": {"action": "approve", "index": "2x"}}),
        json!({"name": "proposals", "args": {"action": "approve"}}),
        json!({"name": "proposals", "args": {"action": "merge", "index": "1"}}),
        json!({"name": "skills-proposals"}),
        json!({"name": "skills", "sessionId": SESSION}),
        json!({"name": "skills", "args": {"a": "help"}}),
        json!({"name": "skills", "args": {"a": "nonsense"}}),
        json!({"name": "skills", "args": {"a": "sk-learned", "b": "always"}}),
        json!({"name": "skills", "args": {"a": "'deploy", "b": "steps'", "c": "SESSION"}}),
        json!({"name": "skills", "args": {"a": "sk-learned", "b": "auto"}}),
        json!({"name": "skills", "args": {"a": "sk-learned", "b": "auto", "c": "--global"}}),
        json!({"name": "skills", "args": {"a": "sk-learned", "b": "session", "c": "--global"}}),
        json!({"name": "skills", "args": {"a": "nope", "b": "always"}}),
        json!({"name": "skills", "sessionId": FRESH}),
        json!({"name": "skills", "sessionId": FRESH, "args": {"a": "sk-edited", "b": "session"}}),
        json!({"name": "changes", "sessionId": SESSION}),
        json!({"name": "changes", "args": {"a": "a.txt"}}),
        json!({"name": "changes", "args": {"a": "gone.txt"}}),
        json!({"name": "changes", "args": {"a": "dir", "b": "with", "c": "space/new", "d": "file.md"}}),
        json!({"name": "changes", "args": {"a": "missing.txt"}}),
        json!({"name": "changes", "args": {"a": "/etc/passwd"}}),
    ]
    .into();
    for frame in steps {
        reset_command_state(&pool).await;
        let actual = command(&mut rust, frame.clone()).await;
        let mut want = saved::saved("commands", &frame.to_string());
        if let Some(text) = want["reply"]["result"].as_str() {
            // Saved on 2026-12-23: a rejected proposal rests for 90 days.
            let until = (chrono::Utc::now() + chrono::Duration::days(90)).format("%Y-%m-%d");
            // `--workspace` came after them.
            want["reply"]["result"] = json!(
                text.replace("2027-03-23", &until.to_string())
                    .replace("cannot use --global.", "cannot use --global or --workspace.")
                    .replace(
                        "all chats. Session",
                        "all chats, with --workspace for those of this workspace. Session"
                    )
                    .replace(
                        "| /skills <id or name> auto --global",
                        "| /skills <id or name> auto --global | /skills <id or name> always|auto --workspace"
                    )
            );
        }
        assert_eq!(any_order(actual), want["reply"], "reply to {frame}");
        assert_eq!(
            command_state(&pool).await,
            want["state"],
            "state after {frame}"
        );
    }
    // Outside a git repository.
    std::fs::remove_dir_all(root.join(".git")).unwrap();
    let frame = json!({"name": "changes"});
    let want = saved::saved("commands", "changes outside a repository");
    assert_eq!(command(&mut rust, frame).await, want);
    assert_eq!(result(&want), "Not a git repository — no changes to show.");
    rust.close(None).await.unwrap();
}

/// Records what reaches the chat service.
#[derive(Default)]
struct Recorder(Mutex<Vec<Value>>);

impl ChatFrames for Recorder {
    fn chat_send(
        self: Arc<Self>,
        conn: ChatConnection,
        send: ChatSend,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move {
            let v = json!({"send": send.session_id, "mode": send.mode, "turn": send.turn_id,
                           "files": send.has_files, "user": conn.user_id});
            self.0.lock().unwrap().push(v.clone());
            reply(json!({"type": "chat.delivery", "seen": v}));
        })
    }

    fn chat_aside(
        self: Arc<Self>,
        _conn: ChatConnection,
        session_id: String,
        question: String,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move {
            reply(json!({"type": "chat.aside", "sessionId": session_id, "question": question}));
        })
    }

    fn chat_interject(
        self: Arc<Self>,
        _conn: ChatConnection,
        session_id: String,
        content: String,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move {
            reply(
                json!({"type": "chat.delivery", "seen": {"interject": session_id, "content": content}}),
            );
        })
    }
}

#[tokio::test]
async fn chat_frames_reach_the_installed_service() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    f.state
        .gateway_handler()
        .unwrap()
        .set_chat(Arc::new(Recorder::default()));
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    send(
        &mut ws,
        json!({"type": "chat.steer", "sessionId": SESSION, "content": "go", "mode": "steer"}),
    )
    .await;
    let steer = until(&mut ws, &mut got, |v| v["type"] == "chat.delivery").await;
    assert_eq!(
        steer["seen"],
        json!({"send": SESSION, "mode": "steer", "turn": null, "files": false, "user": ADMIN})
    );
    send(
        &mut ws,
        json!({"type": "chat.send", "sessionId": SESSION, "content": "hi", "turnId": "t1"}),
    )
    .await;
    let sent = until(&mut ws, &mut got, |v| v["type"] == "chat.delivery").await;
    assert_eq!(sent["seen"]["turn"], "t1");
    send(
        &mut ws,
        json!({"type": "chat.interject", "sessionId": SESSION, "content": "q?"}),
    )
    .await;
    let side = until(&mut ws, &mut got, |v| v["type"] == "chat.delivery").await;
    assert_eq!(side["seen"], json!({"interject": SESSION, "content": "q?"}));
}

/// Takes the turn `slow` in late, never answers `silent`, and runs each turn
/// it took in until the test ends.
struct Slow;

impl ChatFrames for Slow {
    fn chat_send(
        self: Arc<Self>,
        _conn: ChatConnection,
        send: ChatSend,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move {
            let turn = send.turn_id.unwrap_or_default();
            if turn == "slow" {
                tokio::time::sleep(Duration::from_millis(500)).await;
            } else if turn == "silent" {
                return;
            }
            reply(json!({"type": "chat.delivery", "turnId": turn}));
            std::future::pending::<()>().await;
        })
    }

    fn chat_aside(
        self: Arc<Self>,
        _conn: ChatConnection,
        _session_id: String,
        _question: String,
        _reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async {})
    }

    fn chat_interject(
        self: Arc<Self>,
        _conn: ChatConnection,
        _session_id: String,
        _content: String,
        _reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async {})
    }
}

/// Two messages sent right after each other are taken in as they were sent,
/// and none waits for another's turn. Another chat and `/stop` wait for none.
#[tokio::test]
async fn messages_of_a_chat_are_taken_in_as_they_were_sent() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    f.state.gateway_handler().unwrap().set_chat(Arc::new(Slow));
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    for (session, turn, content) in [
        (SESSION, "slow", "first"),
        (SESSION, "silent", "second"),
        (SESSION, "last", "third"),
        (SESSION, "stop", "/stop"),
        (FRESH, "other", "elsewhere"),
    ] {
        send(
            &mut ws,
            json!({"type": "chat.send", "sessionId": session, "content": content, "turnId": turn}),
        )
        .await;
    }
    until(&mut ws, &mut got, |v| v["turnId"] == "last").await;
    let turns: Vec<_> = got.iter().filter_map(|v| v["turnId"].as_str()).collect();
    assert_eq!(turns.len(), 4, "{turns:?}");
    assert_eq!(turns[2..], ["slow", "last"], "{turns:?}");
}

/// A stop also reaches the messages sent before it that are not taken in yet.
#[tokio::test]
async fn a_stop_drops_the_messages_still_on_their_way() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    f.state.gateway_handler().unwrap().set_chat(Arc::new(Slow));
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    let message = |turn: &str| json!({"type": "chat.send", "sessionId": SESSION, "content": "hi", "turnId": turn});
    send(&mut ws, message("slow")).await;
    send(&mut ws, message("waits")).await;
    send(
        &mut ws,
        json!({"type": "session.stop", "sessionId": SESSION}),
    )
    .await;
    until(&mut ws, &mut got, |v| {
        v["event"]["type"] == "session.stopped"
    })
    .await;
    send(&mut ws, message("after")).await;
    until(&mut ws, &mut got, |v| {
        v["type"] == "chat.delivery" && v["turnId"] == "after"
    })
    .await;
    let answers: Vec<_> = got
        .iter()
        .filter(|v| v["turnId"] == "waits")
        .map(|v| v["code"].clone())
        .collect();
    assert_eq!(answers, ["CHAT_CANCELLED"], "{got:?}");
    let ended = |v: &&Value| {
        v["event"]["type"] == "chat.error" && v["event"]["payload"]["turnId"] == "waits"
    };
    assert_eq!(got.iter().filter(ended).count(), 1, "{got:?}");
}

#[tokio::test]
async fn scoped_connection_refusal_preserves_chat_correlation() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let recorder = Arc::new(Recorder::default());
    f.state
        .gateway_handler()
        .unwrap()
        .set_chat(recorder.clone());
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    let gateway = f.state.gateway().unwrap();
    let connection = gateway.connections_by_user(ADMIN).pop().unwrap();
    // Isolate WS6 dispatch policy from credential validation.
    gateway.with_context(&connection.connection_id, |c| {
        c.scopes = vec!["api:read".into()];
    });
    for turn in [Some("turn-1"), Some("t"), Some(""), None] {
        let mut frame = json!({"type": "chat.send", "sessionId": SESSION, "content": "hello"});
        if let Some(turn) = turn {
            frame["turnId"] = json!(turn);
        }
        send(&mut ws, frame).await;
        let error = until(&mut ws, &mut got, |v| v["type"] == "error").await;
        let mut expected = json!({"type": "error", "code": "FORBIDDEN",
            "message": "API token missing required scope \"api:chat\"", "sessionId": SESSION});
        if turn == Some("") {
            expected["code"] = json!("INVALID_MESSAGE");
            expected["message"] = json!(
                "Invalid message: turnId — Too small: expected string to have >=1 characters"
            );
        }
        if let Some(turn) = turn {
            expected["turnId"] = json!(turn);
        }
        assert_eq!(error, expected);
    }
    for kind in ["chat.steer", "chat.interject"] {
        send(
            &mut ws,
            json!({"type": kind, "sessionId": SESSION, "content": "hello"}),
        )
        .await;
        let error = until(&mut ws, &mut got, |v| v["type"] == "error").await;
        assert_eq!(error["code"], "FORBIDDEN");
        assert!(error.get("sessionId").is_none());
        assert!(error.get("turnId").is_none());
    }
    assert!(recorder.0.lock().unwrap().is_empty());
    gateway.with_context(&connection.connection_id, |c| {
        c.scopes = vec!["api:chat".into()];
    });
    send(
        &mut ws,
        json!({"type": "chat.send", "sessionId": SESSION, "content": "allowed"}),
    )
    .await;
    until(&mut ws, &mut got, |v| v["type"] == "chat.delivery").await;
    assert_eq!(recorder.0.lock().unwrap().len(), 1);
}

/// Carried room posts are passthrough: scope checks must preserve JSON types
/// before dispatch, including falsey but non-null inline UI values.
#[tokio::test]
async fn carried_room_post_scope_checks_preserve_json_types_over_socket() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    let gateway = f.state.gateway().unwrap();
    let connection = gateway.connections_by_user(ADMIN).pop().unwrap();
    gateway.with_context(&connection.connection_id, |c| {
        c.scopes = vec!["api:read".into()];
    });

    let mut cases = vec![(json!({"addressed": true}), false)];
    for content in [
        json!(null),
        json!(false),
        json!(true),
        json!(0),
        json!([]),
        json!({}),
    ] {
        cases.push((json!({"content": content, "addressed": true}), false));
    }
    for (content, blocked) in [
        ("", true),
        ("hello", true),
        ("/help", false),
        (" 	/help", false),
    ] {
        cases.push((json!({"content": content, "addressed": true}), blocked));
    }
    for addressed in [json!(null), json!(false), json!(1), json!("true")] {
        cases.push((json!({"content": "hello", "addressed": addressed}), false));
    }
    cases.push((json!({"content": "@octipus help"}), true));
    cases.push((json!({"content": "hello", "inlineUi": null}), false));
    for inline_ui in [json!(false), json!(0), json!(""), json!([]), json!({})] {
        // Any non-null inlineUi independently asks for api:chat, even
        // with non-string content or a slash command.
        cases.push((json!({"content": 0, "inlineUi": inline_ui}), true));
        cases.push((json!({"content": "/help", "inlineUi": inline_ui}), true));
    }

    for (mut inner, blocked) in cases {
        inner["type"] = json!("room.post");
        inner["roomId"] = json!(MISSING);
        let frame = json!({"type": "remote.frame", "remoteSpaceId": MISSING, "frame": inner});
        send(&mut ws, frame.clone()).await;
        let reply = until(&mut ws, &mut got, |v| {
            v["type"] == "error" || v["type"] == "remote.event"
        })
        .await;
        let expected = if blocked {
            json!({"type": "error", "code": "FORBIDDEN",
                "message": r#"API token missing required scope "api:chat""#})
        } else {
            json!({"type": "remote.event", "remoteSpaceId": MISSING,
                "event": {"type": "error", "code": "FORBIDDEN",
                    "message": "This install does not join spaces on other installs (federation.mode)"}})
        };
        assert_eq!(reply, expected, "{frame}");
    }
    // Same agent-driving frame reaches remote dispatch once scope is granted.
    gateway.with_context(&connection.connection_id, |c| {
        c.scopes = vec!["api:chat".into()];
    });
    send(
        &mut ws,
        json!({"type": "remote.frame", "remoteSpaceId": MISSING,
        "frame": {"type": "room.post", "content": "hello", "addressed": true}}),
    )
    .await;
    let reply = until(&mut ws, &mut got, |v| {
        v["type"] == "error" || v["type"] == "remote.event"
    })
    .await;
    assert_eq!(reply["type"], "remote.event");
    assert_eq!(reply["event"]["code"], "FORBIDDEN");
    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn voice_switch_and_close_preserve_another_connections_hold() {
    let (_pg, pool) = world().await;
    sqlx::query("INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ($1::uuid, $2::uuid, 'webchat', 'second')")
        .bind(MISSING).bind(ADMIN).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ($1::uuid, $1::uuid, 'webchat', 'foreign')")
        .bind(BOB).execute(&pool).await.unwrap();
    let f = front(&pool, &[("MODULES_ENABLED", "voice")]).await;
    let handler = f.state.gateway_handler().unwrap();
    let mut got = vec![];
    let mut first = open(&f, "admin-token", &mut got).await;
    let mut second = open(&f, "admin-token", &mut got).await;
    let gateway = f.state.gateway().unwrap();
    for ws in [&mut first, &mut second] {
        send(
            ws,
            json!({"type": "voice.set", "sessionId": SESSION, "on": true}),
        )
        .await;
    }
    eventually(|| {
        gateway
            .connections_by_user(ADMIN)
            .iter()
            .filter(|c| c.voice_session_id.as_deref() == Some(SESSION))
            .count()
            == 2
    })
    .await;
    send(
        &mut first,
        json!({"type": "voice.set", "sessionId": MISSING, "on": true}),
    )
    .await;
    eventually(|| handler.voice_mode(MISSING, ADMIN)).await;
    assert!(handler.voice_mode(SESSION, ADMIN));
    // Switching and closing one socket cannot clear another socket's hold.
    first.close(None).await.unwrap();
    eventually(|| !handler.voice_mode(MISSING, ADMIN)).await;
    assert!(handler.voice_mode(SESSION, ADMIN));
    // An off frame for another owned session must leave the active hold alone.
    send(
        &mut second,
        json!({"type": "voice.set", "sessionId": MISSING, "on": false}),
    )
    .await;
    send(
        &mut second,
        json!({"type": "voice.set", "sessionId": BOB, "on": true}),
    )
    .await;
    let error = until(&mut second, &mut got, |v| v["type"] == "error").await;
    assert_eq!(error["code"], "SESSION_NOT_FOUND");
    assert!(handler.voice_mode(SESSION, ADMIN));
    send(
        &mut second,
        json!({"type": "voice.set", "sessionId": SESSION, "on": false}),
    )
    .await;
    eventually(|| !handler.voice_mode(SESSION, ADMIN)).await;
    assert!(!handler.voice_mode(MISSING, ADMIN));
    second.close(None).await.unwrap();
}

#[tokio::test]
async fn permission_response_enforces_owner_expiry_and_single_resolution() {
    let (_pg, pool) = world().await;
    let ids = [
        "11111111-1111-4111-8111-111111111111",
        "33333333-3333-4333-8333-333333333333",
    ];
    for (id, hours) in [(ids[0], 1), (ids[1], -1)] {
        sqlx::query("INSERT INTO permission_requests (id, user_id, agent_id, session_id, skill_id, action, context, expires_at) VALUES ($1::uuid, $2::uuid, 'agent-test', $3::uuid, 'shell', 'execute', '{}'::jsonb, now() + make_interval(hours => $4))")
            .bind(id).bind(ADMIN).bind(SESSION).bind(hours).execute(&pool).await.unwrap();
    }
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut bob = open(&f, "bob-token", &mut got).await;
    send(
        &mut bob,
        json!({"type": "permission.respond", "requestId": ids[0], "approved": true}),
    )
    .await;
    let error = until(&mut bob, &mut got, |v| v["type"] == "error").await;
    assert_eq!(error["code"], "PERMISSION_ERROR");
    until(&mut bob, &mut got, |v| v["type"] == "permission.pending").await;
    let status: String =
        sqlx::query_scalar("SELECT status FROM permission_requests WHERE id = $1::uuid")
            .bind(ids[0])
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    let mut admin = open(&f, "admin-token", &mut got).await;
    send(
        &mut admin,
        json!({"type": "permission.respond", "requestId": ids[1], "approved": true}),
    )
    .await;
    let error = until(&mut admin, &mut got, |v| v["type"] == "error").await;
    assert_eq!(error["code"], "PERMISSION_ERROR");
    until(&mut admin, &mut got, |v| v["type"] == "permission.pending").await;
    send(&mut admin, json!({"type": "permission.respond", "requestId": ids[0], "approved": true, "resolution": "once"})).await;
    // Poll durable state: a pong does not wait for asynchronous permission work.
    tokio::time::timeout(WAIT, async {
        loop {
            let row: (String, Option<String>, Option<String>) = sqlx::query_as("SELECT status, resolved_by::text, resolution FROM permission_requests WHERE id = $1::uuid")
                .bind(ids[0]).fetch_one(&pool).await.unwrap();
            if row.0 == "approved" {
                assert_eq!(row.1.as_deref(), Some(ADMIN));
                assert_eq!(row.2.as_deref(), Some("once"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    send(
        &mut admin,
        json!({"type": "permission.respond", "requestId": ids[0], "approved": false}),
    )
    .await;
    let error = until(&mut admin, &mut got, |v| v["type"] == "error").await;
    assert_eq!(error["code"], "PERMISSION_ERROR");
    until(&mut admin, &mut got, |v| v["type"] == "permission.pending").await;
    let status: String =
        sqlx::query_scalar("SELECT status FROM permission_requests WHERE id = $1::uuid")
            .bind(ids[0])
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "approved");
}

#[tokio::test]
async fn ping_round_trip_benchmark() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    let mut samples = Vec::new();
    for _ in 0..32 {
        let start = std::time::Instant::now();
        send(&mut ws, json!({"type": "ping"})).await;
        until(&mut ws, &mut got, |v| v["type"] == "pong").await;
        samples.push(start.elapsed());
    }
    samples.sort();
    eprintln!(
        "gateway ping RTT, 32 sequential samples: p50={:?}, p95={:?}, max={:?}",
        samples[15], samples[30], samples[31]
    );
    // WAIT is a liveness bound, not a hardware-sensitive performance threshold.
    assert!(samples[31] < WAIT);
    ws.close(None).await.unwrap();
}

/// A close that lands while `voice.set` awaits its session and settings
/// checks leaves no voice hold behind (review finding on 8c503d55).
#[tokio::test]
async fn voice_on_racing_close_leaves_no_hold() {
    use octipus_api::gateway::MessageHandler;
    let (_pg, pool) = world().await;
    let f = front(&pool, &[("MODULES_ENABLED", "voice")]).await;
    let handler = f.state.gateway_handler().unwrap();
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    let gateway = f.state.gateway().unwrap();
    let context = gateway.connections_by_user(ADMIN).pop().unwrap();
    // Built, not polled: the frame's awaits run only after the close.
    let pending = handler
        .handle(
            gateway,
            &context.connection_id,
            &context,
            json!({"type": "voice.set", "sessionId": SESSION, "on": true}),
        )
        .unwrap();
    gateway.handle_close(&context.connection_id, Some(1000), Some("race"));
    assert!(gateway.connections_by_user(ADMIN).is_empty());
    pending.await.unwrap();
    assert!(!handler.voice_mode(SESSION, ADMIN));
    ws.close(None).await.ok();
}

/// Queued voice frames from a closed socket cannot create a new hold or
/// disturb a live peer's hold. Build the futures before closing so FIFO
/// dispatch and the close hook run in a deterministic order.
#[tokio::test]
async fn queued_voice_switch_after_close_preserves_live_peer() {
    use octipus_api::gateway::MessageHandler;
    let (_pg, pool) = world().await;
    sqlx::query("INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ($1::uuid, $2::uuid, 'webchat', 'second')")
        .bind(MISSING).bind(ADMIN).execute(&pool).await.unwrap();
    let f = front(&pool, &[("MODULES_ENABLED", "voice")]).await;
    let handler = f.state.gateway_handler().unwrap();
    let gateway = f.state.gateway().unwrap();
    let mut got = vec![];
    let mut first = open(&f, "admin-token", &mut got).await;
    let mut second = open(&f, "admin-token", &mut got).await;
    let contexts = gateway.connections_by_user(ADMIN);
    assert_eq!(contexts.len(), 2);
    for context in &contexts {
        handler
            .handle(
                gateway,
                &context.connection_id,
                context,
                json!({"type": "voice.set", "sessionId": SESSION, "on": true}),
            )
            .unwrap()
            .await
            .unwrap();
    }
    assert!(handler.voice_mode(SESSION, ADMIN));
    let closing = &contexts[0];
    let pending_on = handler
        .handle(
            gateway,
            &closing.connection_id,
            closing,
            json!({"type": "voice.set", "sessionId": MISSING, "on": true}),
        )
        .unwrap();
    let pending_off = handler
        .handle(
            gateway,
            &closing.connection_id,
            closing,
            json!({"type": "voice.set", "sessionId": MISSING, "on": false}),
        )
        .unwrap();
    gateway.handle_close(&closing.connection_id, Some(1000), Some("queued switch"));
    pending_on.await.unwrap();
    pending_off.await.unwrap();
    assert!(!handler.voice_mode(MISSING, ADMIN));
    assert!(handler.voice_mode(SESSION, ADMIN));
    let live = gateway.connections_by_user(ADMIN);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].voice_session_id.as_deref(), Some(SESSION));
    gateway.handle_close(&live[0].connection_id, Some(1000), Some("last holder"));
    assert!(!handler.voice_mode(SESSION, ADMIN));
    assert!(!handler.voice_mode(MISSING, ADMIN));
    assert!(gateway.connections_by_user(ADMIN).is_empty());
    first.close(None).await.ok();
    second.close(None).await.ok();
}

// ── `/compact` with a session (2f5227f8) ──

const CHAIN: &str = "88888888-8888-4888-8888-888888888888";
const LONE: &str = "abababab-abab-4bab-8bab-abababababab";
const ROOM: &str = "cdcdcdcd-cdcd-4dcd-8dcd-cdcdcdcdcdcd";
/// The checkpoint `CHAIN` already carries.
const OLD_ENTRY: &str = "e0e0e0e0-e0e0-4e0e-8e0e-e0e0e0e0e0e0";
const OLD_SUMMARY: &str = "[Context Summary - 1 earlier messages compacted]\n\nOLD";

/// An OpenAI-compatible summary model: `SUMMARY`, cut at `length` when the
/// request asks to `TRUNCATE`; streamed when asked.
async fn fake_summarizer() -> String {
    use axum::response::IntoResponse;
    let app = axum::Router::new().fallback(|body: axum::body::Bytes| async move {
        let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let finish = if body.windows(8).any(|w| w == b"TRUNCATE") {
            "length"
        } else {
            "stop"
        };
        let usage = json!({ "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 });
        if req["stream"] == Value::Bool(true) {
            let chunk = |delta: Value, finish: Value| {
                json!({ "id": "c", "object": "chat.completion.chunk", "created": 1, "model": "fake-summary",
                        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] })
            };
            let tail = json!({ "id": "c", "object": "chat.completion.chunk", "created": 1,
                               "model": "fake-summary", "choices": [], "usage": usage });
            let sse = format!(
                "data: {}\n\ndata: {}\n\ndata: {tail}\n\ndata: [DONE]\n\n",
                chunk(json!({ "content": "SUMMARY" }), Value::Null),
                chunk(json!({}), json!(finish))
            );
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
        } else {
            let v = json!({ "id": "c", "object": "chat.completion", "created": 1, "model": "fake-summary",
                "choices": [{ "index": 0, "finish_reason": finish,
                              "message": { "role": "assistant", "content": "SUMMARY" } }],
                "usage": usage });
            ([(axum::http::header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

fn msg_id(session: u8, i: usize) -> String {
    format!("{session:08x}-0000-4000-8000-{i:012x}")
}

fn at(i: usize) -> String {
    format!("2026-12-01T10:00:{i:02}.000Z")
}

/// The sessions `/compact` runs on, as each step starts: `SESSION` with two
/// exchanges, `CHAIN` past a checkpoint with four exchanges and a native
/// snapshot of them, `LONE` with one row, `ROOM` a room with two rows.
async fn reset_compaction_state(pool: &PgPool) {
    use std::fmt::Write as _;
    let mut sql = format!(
        "DELETE FROM compaction_entries; DELETE FROM messages WHERE session_id IN ('{SESSION}', '{CHAIN}', '{LONE}', '{ROOM}');
         DELETE FROM sessions WHERE id IN ('{CHAIN}', '{LONE}', '{ROOM}');
         UPDATE sessions SET context = '{{}}', native_conversation = NULL WHERE id = '{SESSION}';
         INSERT INTO sessions (id, user_id, channel_type, channel_id, kind, room_visibility) VALUES
           ('{CHAIN}', '{ADMIN}', 'webchat', 'c', 'chat', NULL), ('{LONE}', '{ADMIN}', 'webchat', 'l', 'chat', NULL),
           ('{ROOM}', '{ADMIN}', 'webchat', 'r', 'room', 'private');
         INSERT INTO compaction_entries (id, session_id, summary, file_ops, tokens_before, tokens_after, savings_ratio,
             messages_summarized, trigger_reason, created_at)
           VALUES ('{OLD_ENTRY}', '{CHAIN}', 'OLD', '{{\"read\":[\"a.txt\"],\"written\":[],\"edited\":[]}}', 100, 10, 0.9, 1,
             'first-pass', '2026-12-01T09:00:00Z');"
    );
    let row = |sql: &mut String, s: (u8, &str), i: usize, role: &str, content: &str| {
        write!(
            sql,
            "INSERT INTO messages (id, session_id, role, content, created_at) VALUES ('{}', '{}', '{role}', '{content}', '{}');",
            msg_id(s.0, i), s.1, at(i)
        )
        .unwrap();
    };
    for i in 0..4 {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        row(
            &mut sql,
            (1, SESSION),
            i,
            role,
            &format!("first session line {i} about the deploy"),
        );
    }
    row(&mut sql, (2, CHAIN), 0, "user", "before the checkpoint");
    let mut native = vec![
        json!({ "role": "user", "content": format!("[Conversation checkpoint]\n{OLD_SUMMARY}"), "timestamp": at(0) }),
    ];
    for i in 1..9 {
        let role = if i % 2 == 1 { "user" } else { "assistant" };
        let content = format!("chain line {i}: Read file: notes/{i}.md");
        row(&mut sql, (2, CHAIN), i, role, &content);
        let mut m = json!({ "role": role, "content": content, "timestamp": at(i) });
        if role == "user" {
            m["sourceMessageId"] = json!(msg_id(2, i));
        } else {
            m["providerRaw"] = json!({ "anthropicContent": [{ "type": "thinking", "thinking": "t" }, { "type": "text", "text": content }] });
        }
        native.push(m);
    }
    row(&mut sql, (3, LONE), 0, "user", "only one");
    row(&mut sql, (4, ROOM), 0, "user", "room hello");
    row(&mut sql, (4, ROOM), 1, "assistant", "room hi");
    let checkpoint = json!({ "checkpoint": { "generation": "", "through": { "id": msg_id(2, 0), "createdAt": at(0) },
        "summary": OLD_SUMMARY, "fileOps": { "read": ["a.txt"], "written": [], "edited": [] }, "entryId": OLD_ENTRY },
        "cliSessions": { "Claude Code::child": { "id": "x" } } });
    let snapshot = json!({ "generation": "", "checkpointId": OLD_ENTRY, "model": "fake-summary", "modelName": "summary",
        "acknowledged": { "id": msg_id(2, 8), "createdAt": at(8) }, "messages": native });
    write!(
        sql,
        "UPDATE sessions SET context = '{}'::jsonb, native_conversation = '{}'::jsonb WHERE id = '{CHAIN}';",
        checkpoint.to_string().replace('\'', "''"),
        snapshot.to_string().replace('\'', "''")
    )
    .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// The sessions' `context` and snapshot and the `compaction_entries` rows,
/// generated ids and clocks replaced.
async fn compaction_state(pool: &PgPool) -> Value {
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object(
           'sessions', (SELECT json_agg(json_build_object('id', id, 'context', context, 'native', native_conversation)
               ORDER BY id) FROM sessions WHERE id IN ('{SESSION}', '{CHAIN}', '{LONE}', '{ROOM}')),
           'entries', (SELECT coalesce(json_agg(json_build_object('id', id, 'session', session_id, 'parent', parent_entry_id,
               'summary', summary, 'fileOps', file_ops, 'instructions', user_instructions, 'before', tokens_before,
               'after', tokens_after, 'ratio', savings_ratio, 'summarized', messages_summarized,
               'trigger', trigger_reason) ORDER BY session_id, created_at), '[]') FROM compaction_entries))::text"
    )))
    .fetch_one(pool)
    .await
    .unwrap();
    let new: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM compaction_entries WHERE id <> $1::uuid")
            .bind(OLD_ENTRY)
            .fetch_all(pool)
            .await
            .unwrap();
    let mut text = text;
    for id in new {
        text = text.replace(&id, "<entry>");
    }
    let mut v: Value = serde_json::from_str(&text).unwrap();
    for s in v["sessions"].as_array_mut().unwrap() {
        if let Some(state) = s["context"].get_mut("compactionState") {
            state["lastCompactedAt"] = json!("<t>");
        }
    }
    v
}

/// `/compact` and `/compact <focus>` with a session: the reply and what it
/// wrote equal the ones saved from Node for the same rows and summary model.
#[tokio::test]
async fn compact_with_a_session_matches_node() {
    let (_pg, pool) = world().await;
    let model = fake_summarizer().await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default)
         VALUES ('summary', 'custom-openai', 'fake-summary', $1,
                 '{\"customProvider\": {\"auth\": {\"type\": \"bearer\"}}}', true, true)",
    )
    .bind(&model)
    .execute(&pool)
    .await
    .unwrap();
    let key = [("CUSTOM_OPENAI_API_KEY", "k")];
    let f = front(&pool, &key).await;
    let mut got = vec![];
    let mut rust = open(&f, "admin-token", &mut got).await;
    let steps = [
        json!({"name": "compact", "sessionId": SESSION}),
        json!({"name": "compact", "sessionId": CHAIN, "args": {"a": "keep", "b": "the", "c": "file", "d": "names"}}),
        json!({"name": "compact", "sessionId": SESSION, "args": {"a": "TRUNCATE"}}),
        json!({"name": "compact", "sessionId": LONE}),
        json!({"name": "compact", "sessionId": ROOM}),
    ];
    let mut texts = vec![];
    let mut states = vec![];
    for frame in steps {
        reset_compaction_state(&pool).await;
        let actual = command(&mut rust, frame.clone()).await;
        let want = saved::saved("commands", &frame.to_string());
        assert_eq!(actual, want["reply"], "reply to {frame}");
        assert_eq!(
            compaction_state(&pool).await,
            want["state"],
            "state after {frame}"
        );
        texts.push(
            want["reply"]["result"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
        states.push(want["state"].clone());
    }
    // Each outcome is covered: compacted, failed, not compacted; a room of
    // no space is refused before the command (`Session not found`).
    assert_eq!(
        texts[..4],
        [
            "Session compacted. Older messages summarized, recent messages preserved.",
            "Session compacted. Older messages summarized, recent messages preserved.",
            "Compaction failed: Checkpoint summary was empty or truncated",
            "Session was not compacted: no summarizable history, an empty summary, or the session changed. Recent messages are preserved.",
        ]
    );
    // `CHAIN`: chained onto the old entry, the snapshot rotated onto the new
    // checkpoint without the retained turns' signed reasoning, and the child
    // vendor session kept.
    let chain = states[1]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == CHAIN)
        .unwrap()
        .clone();
    assert_eq!(chain["context"]["checkpoint"]["entryId"], "<entry>");
    assert_eq!(chain["native"]["checkpointId"], "<entry>");
    let native = chain["native"]["messages"].as_array().unwrap();
    assert!(
        native[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("[Conversation checkpoint]\n[Context Summary - ")
    );
    assert!(native.iter().all(|m| !m.to_string().contains("thinking")));
    assert_eq!(
        chain["context"]["cliSessions"],
        json!({ "Claude Code::child": { "id": "x" } })
    );
    let entry = states[1]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "<entry>")
        .unwrap()
        .clone();
    assert_eq!(entry["parent"], OLD_ENTRY);
    assert_eq!(entry["instructions"], "keep the file names");
    assert_eq!(entry["trigger"], "force");
    rust.close(None).await.unwrap();
}

/// A tool call that needs approval asks through the process's manager: the
/// open socket hears of it once, and its answer resumes the call.
#[tokio::test]
async fn a_tool_approval_reaches_the_open_socket() {
    let (_pg, pool) = world().await;
    let f = front(&pool, &[]).await;
    let mut got = vec![];
    let mut ws = open(&f, "admin-token", &mut got).await;
    let caller = octipus_tools::middleware::Caller {
        user_id: ADMIN.into(),
        agent_id: "agent-tool".into(),
        session_id: SESSION.into(),
        permissions: f
            .state
            .gateway_handler()
            .map(|d| Arc::clone(d.permissions())),
        ..Default::default()
    };
    assert!(caller.permissions.is_some());
    let id = octipus_tools::approval::request(
        &pool,
        &caller,
        "shell",
        "execute",
        &json!({"command": "ls"}),
        "shell__execute",
    )
    .await
    .unwrap();
    let frame = until(&mut ws, &mut got, |v| {
        v["event"]["type"] == "permission.request"
    })
    .await;
    let asked = &frame["event"]["payload"];
    assert_eq!(asked["requestId"], id.as_str(), "{frame}");
    assert_eq!(asked["toolName"], "shell__execute");
    assert_eq!(asked["args"], json!({"command": "ls"}));
    send(
        &mut ws,
        json!({"type": "permission.respond", "requestId": id, "approved": true}),
    )
    .await;
    let (approved, _) = octipus_tools::approval::wait(&pool, &caller, &id).await;
    assert!(approved);
    until(&mut ws, &mut got, |v| {
        v["event"]["type"] == "permission.resolved"
    })
    .await;
    settle(&mut ws, &mut got).await;
    for kind in ["permission.request", "permission.resolved"] {
        let told = got.iter().filter(|v| v["event"]["type"] == kind).count();
        assert_eq!(told, 1, "{kind}: {got:?}");
    }
}
