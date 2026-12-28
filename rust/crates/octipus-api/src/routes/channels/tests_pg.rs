//! Channel delivery and Telegram inbound on a real Postgres (Docker, label
//! `octipus-rust-test=1`, removed on drop) against a fake Bot API server;
//! the Node upstream is `127.0.0.1:1`, so nothing reaches Node.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::post;
use octipus_core::config::Env;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::delivery::{self, Flushed};
use super::registry;
use super::telegram::Telegram;
use crate::AppState;
use crate::pipeline::Native;

mod reply_routing;

const USER: &str = "22222222-2222-4222-8222-222222222222";

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

#[tokio::test]
async fn legacy_channel_bindings_require_a_single_verified_owner() {
    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let external = r#"legacy_"chat"#;
    let bindings = json!([
        { "channelType": "telegram", "channelUserId": external, "isVerified": true, "channelUserName": "owner" },
        { "channelType": "telegram", "channelUserId": "unverified", "isVerified": false }
    ]);
    sqlx::query("UPDATE users SET channel_bindings = $2::jsonb WHERE id = $1::uuid")
        .bind(USER)
        .bind(json!(bindings.to_string()).to_string())
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (username, channel_bindings) VALUES ('other', $1::jsonb)")
        .bind(bindings.to_string())
        .execute(&db)
        .await
        .unwrap();
    let find = |external| super::inbound::find_user(&db, "telegram", external);
    assert_eq!(find(external).await.unwrap(), None);
    assert_eq!(find("unverified").await.unwrap(), None);
    sqlx::query("UPDATE users SET channel_bindings = NULL WHERE username = 'other'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(find(external).await.unwrap().as_deref(), Some(USER));
    sqlx::query("UPDATE users SET channel_bindings = $1::jsonb WHERE username = 'other'")
        .bind(bindings.to_string())
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(find(external).await.unwrap().as_deref(), Some(USER));
    drop(pg);
}

/// A fake Bot API: chat 77 always fails, everything else succeeds.
async fn fake_telegram() -> (String, Calls, tokio::task::JoinHandle<()>) {
    async fn handler(
        State(calls): State<Calls>,
        Path((_bot, method)): Path<(String, String)>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let mut body = body;
        // A prompt must be answerable the moment it shows (KI #68).
        if body["text"]
            .as_str()
            .is_some_and(|t| t.contains("Approval Required"))
        {
            body["recordedAtSend"] = json!(super::approvals::any_posted());
        }
        calls.lock().unwrap().push((method.clone(), body.clone()));
        if body["chat_id"] == 77 {
            return Json(
                json!({ "ok": false, "error_code": 500, "description": "Internal Server Error" }),
            );
        }
        Json(json!({ "ok": true, "result": { "message_id": 1000 + calls.lock().unwrap().len() } }))
    }
    let calls: Calls = Arc::default();
    let app = axum::Router::new()
        .route("/{bot}/{method}", post(handler))
        .with_state(Arc::clone(&calls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, calls, task)
}

async fn seed(db: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, email) VALUES ($1::uuid, 'u', 'u@example.test')")
        .bind(USER)
        .execute(db)
        .await
        .unwrap();
    for chat in ["42", "77"] {
        sqlx::query(
            "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
             VALUES ($1::uuid, 'telegram', $2, now())",
        )
        .bind(USER)
        .bind(chat)
        .execute(db)
        .await
        .unwrap();
    }
}

/// A public group turn's world: the native app on `db`, a fake Telegram
/// Bot API (`sent`) and a model endpoint that answers "Public answer"
/// (`requested`).
struct Rig {
    state: Arc<AppState>,
    channel: Arc<dyn super::registry::Channel>,
    sent: Calls,
    requested: Arc<Mutex<Vec<Value>>>,
    serving: tokio::task::JoinHandle<()>,
    bot: tokio::task::JoinHandle<()>,
}

type ReplyGate = Arc<(tokio::sync::Notify, tokio::sync::Notify)>;

async fn rig(db: &PgPool) -> Rig {
    rig_with_reply_gate(db, None).await
}

async fn rig_with_reply_gate(db: &PgPool, gate: Option<ReplyGate>) -> Rig {
    use axum::response::IntoResponse as _;
    let db = db.clone();
    let (bot_api, sent, bot) = fake_telegram().await;
    let requested = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requested);
    let gate = Arc::new(Mutex::new(gate));
    let provider = axum::Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let recorded = Arc::clone(&recorded);
            let gate = Arc::clone(&gate);
            async move {
                let stream = body["stream"] == json!(true);
                let is_room_turn = body["messages"].to_string().contains("Bridged question");
                recorded.lock().unwrap().push(body);
                let reply_gate = if is_room_turn {
                    gate.lock().unwrap().take()
                } else {
                    None
                };
                if let Some(gate) = reply_gate {
                    gate.0.notify_one();
                    gate.1.notified().await;
                }
                if !stream {
                    return Json(json!({"id":"group-test","object":"chat.completion",
                        "model":"group-test","created":0,"choices":[{"index":0,
                        "message":{"role":"assistant","content":"Public answer"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":12,"completion_tokens":2,"total_tokens":14}}))
                    .into_response();
                }
                let first = json!({"id":"group-test","object":"chat.completion.chunk",
                    "model":"group-test","created":0,"choices":[{"index":0,
                    "delta":{"role":"assistant","content":"Public answer"},"finish_reason":null}]});
                let last = json!({"id":"group-test","object":"chat.completion.chunk",
                    "model":"group-test","created":0,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                let usage = json!({"id":"group-test","object":"chat.completion.chunk",
                    "model":"group-test","created":0,"choices":[],
                    "usage":{"prompt_tokens":12,"completion_tokens":2,"total_tokens":14}});
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {first}\n\ndata: {last}\n\ndata: {usage}\n\ndata: [DONE]\n\n"),
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let serving = tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
         VALUES ('group-test', 'custom-openai', 'group-test', $1, $2::jsonb, true, true, true)",
    )
    .bind(endpoint)
    .bind(
        json!({"customProvider":{"auth":{"type":"none"},"pathOverride":"/chat/completions"},
            "dataPolicy":{"hosting":"cloud"}})
            .to_string(),
    )
    .execute(&db)
    .await
    .unwrap();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["chat".into()])
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let _app = crate::router(Arc::clone(&state));
    let channel: Arc<dyn super::registry::Channel> = Telegram::new(
        "TOKEN".into(),
        HashSet::default(),
        Some(bot_api),
        Arc::downgrade(&state),
    );
    Rig {
        state,
        channel,
        sent,
        requested,
        serving,
        bot,
    }
}

#[tokio::test]
async fn public_group_turn_uses_only_public_context_and_requires_current_link() {
    use super::group::{Dispatch, GroupInbound, Member, run_turn};
    use super::group_store::{Join, join, resolve_session};

    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let Rig {
        state,
        channel,
        sent,
        requested,
        serving,
        bot,
    } = rig(&db).await;
    let Join::Enrolled(group) = join(&db, "telegram", "-420042", None, USER).await.unwrap() else {
        panic!("group was not enrolled");
    };
    let thread = super::MAIN_THREAD;
    let session = resolve_session(&db, USER, &group, thread, None, false)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages (session_id, role, content) VALUES ($1::uuid, 'assistant', 'Private history sentinel')",
    )
    .bind(session)
    .execute(&db)
    .await
    .unwrap();
    let dispatch = Dispatch {
        member: Member {
            id: USER.to_owned(),
            username: "u".into(),
            is_active: true,
            is_admin: false,
        },
        user_name: "Guest in channel".into(),
        text: "Public question".into(),
        thread: thread.to_owned(),
        group,
        context: "Public transcript sentinel".into(),
        message: GroupInbound {
            user: "42".into(),
            channel: "-420042".into(),
            message: "11".into(),
            reply_thread: thread.to_owned(),
            mentioned: true,
            ..GroupInbound::default()
        },
        may_steer: true,
        take: None,
    };
    run_turn(&state, &channel, dispatch.clone()).await;
    {
        let captured = requested.lock().unwrap();
        let user_request = captured
            .iter()
            .find(|call| call["messages"].to_string().contains("Public question"))
            .unwrap();
        let messages = user_request["messages"].to_string();
        assert!(
            messages.contains("Public transcript sentinel"),
            "{messages}"
        );
        assert!(!messages.contains("Private history sentinel"), "{messages}");
        assert!(user_request.get("tools").is_none_or(|value| {
            value.is_null() || value.as_array().is_some_and(Vec::is_empty)
        }));
    }
    {
        let sent = sent.lock().unwrap();
        assert!(
            sent.iter().any(|(method, body)| {
                method == "sendMessage"
                    && body["chat_id"] == -420_042
                    && body["text"] == "Public answer"
                    && body["reply_to_message_id"] == 11
            }),
            "{sent:?}"
        );
    }

    let prior = requested.lock().unwrap().len();
    sqlx::query("DELETE FROM channel_identities WHERE user_id = $1::uuid AND external_id = '42'")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    run_turn(&state, &channel, dispatch).await;
    assert_eq!(requested.lock().unwrap().len(), prior);
    serving.abort();
    bot.abort();
    drop(pg);
}

/// M7: a turn in a channel bound to a space is a room turn (`handleBridgedTurn`):
/// the member's message lands in the thread's room, the room's answer comes
/// back to the thread, and a second message of the thread reuses the room.
#[tokio::test]
async fn bound_channel_turns_run_in_the_threads_room() {
    Box::pin(run_bound_channel_turn(false)).await;
}

#[tokio::test]
async fn bound_channel_membership_revoked_mid_turn_suppresses_reply() {
    Box::pin(run_bound_channel_turn(true)).await;
}

async fn run_bound_channel_turn(revoke_membership: bool) {
    use super::group::{Dispatch, GroupInbound, Member, run_turn};
    use super::group_store::{Join, join, resolve_bridged_room};

    const SPACE: &str = "33333333-3333-4333-8333-333333333333";
    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{USER}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{USER}', 'owner');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let gate: Option<ReplyGate> = revoke_membership.then(Arc::default);
    let Rig {
        state,
        channel,
        sent,
        requested,
        serving,
        bot,
    } = rig_with_reply_gate(&db, gate.clone()).await;
    let Join::Enrolled(mut group) = join(&db, "telegram", "-420043", Some("Crew"), USER)
        .await
        .unwrap()
    else {
        panic!("group was not enrolled");
    };
    sqlx::query("UPDATE group_channels SET workspace_id = $2::uuid WHERE id = $1::uuid")
        .bind(&group.id)
        .bind(SPACE)
        .execute(&db)
        .await
        .unwrap();
    group.workspace_id = Some(SPACE.into());
    let thread = super::MAIN_THREAD;
    let dispatch = Dispatch {
        member: Member {
            id: USER.to_owned(),
            username: "u".into(),
            is_active: true,
            is_admin: false,
        },
        user_name: "Anna".into(),
        text: "Bridged question".into(),
        thread: thread.to_owned(),
        group: group.clone(),
        context: String::new(),
        message: GroupInbound {
            user: "42".into(),
            channel: "-420043".into(),
            message: "12".into(),
            reply_thread: thread.to_owned(),
            mentioned: true,
            ..GroupInbound::default()
        },
        may_steer: true,
        take: None,
    };
    let turn = Box::pin(run_turn(&state, &channel, dispatch));
    let revoke = async {
        if let Some(gate) = gate {
            gate.0.notified().await;
            sqlx::query("DELETE FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid")
                .bind(SPACE)
                .bind(USER)
                .execute(&db)
                .await
                .unwrap();
            gate.1.notify_one();
        }
    };
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        tokio::join!(turn, revoke);
    })
    .await
    .expect("the bridged turn ended");

    let room = resolve_bridged_room(&db, &group, thread, None)
        .await
        .unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT role::text, content FROM messages WHERE session_id = $1::uuid ORDER BY created_at",
    )
    .bind(&room)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("user".to_owned(), "Bridged question".to_owned()),
            ("assistant".to_owned(), "Public answer".to_owned())
        ],
        "the member's post and the room's answer"
    );
    let ws: Option<String> =
        sqlx::query_scalar("SELECT workspace_id::text FROM sessions WHERE id = $1::uuid")
            .bind(&room)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(ws.as_deref(), Some(SPACE));
    assert!(
        requested
            .lock()
            .unwrap()
            .iter()
            .any(|c| c["messages"].to_string().contains("Bridged question"))
    );
    {
        let sent = sent.lock().unwrap();
        assert!(
            sent.iter().any(|(method, body)| method == "sendMessage"
                && body["chat_id"] == -420_043
                && body["text"] == "Public answer"
                && body["reply_to_message_id"] == 12)
                != revoke_membership,
            "{sent:?}"
        );
        assert!(
            !sent.iter().any(|(_, body)| body["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("Sorry"))),
            "{sent:?}"
        );
    }
    serving.abort();
    bot.abort();
    drop(pg);
}

async fn queue(db: &PgPool, chat: &str, content: &str, attempts: i32, meta: Value) -> String {
    sqlx::query_scalar(
        "INSERT INTO channel_deliveries (user_id, channel_type, channel_id, content, kind, meta, attempts, next_attempt_at)
         VALUES ($1::uuid, 'telegram', $2, $3, 'test', $4::jsonb, $5, now() - interval '1 second')
         RETURNING id::text",
    )
    .bind(USER)
    .bind(chat)
    .bind(content)
    .bind(meta.to_string())
    .bind(attempts)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn row(db: &PgPool, id: &str) -> (String, i32, Option<String>, bool, bool) {
    sqlx::query_as(
        "SELECT status, attempts, last_error, sent_at IS NOT NULL, next_attempt_at > now()
           FROM channel_deliveries WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn deliveries_retry_drop_fail_and_send_through_the_adapter() {
    let (pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let (base, calls, server) = fake_telegram().await;
    registry::register(Telegram::new(
        "TOKEN".into(),
        HashSet::default(),
        Some(base),
        std::sync::Weak::new(),
    ));

    let sent = queue(&db, "42", "hello there", 1, json!({})).await;
    let foreign = queue(&db, "99", "not yours", 1, json!({})).await;
    let orphan = queue(
        &db,
        "42",
        "old process",
        1,
        json!({ "__process": "someone-else" }),
    )
    .await;
    // A foreign process's row is only taken over once it is two hours old.
    sqlx::query(
        "UPDATE channel_deliveries SET created_at = now() - interval '3 hours' WHERE id = $1::uuid",
    )
    .bind(&orphan)
    .execute(&db)
    .await
    .unwrap();
    let fresh = queue(
        &db,
        "42",
        "live process",
        1,
        json!({ "__process": "someone-else" }),
    )
    .await;
    let local = queue(&db, "42", "this process", 1, delivery::process_meta()).await;
    let retry = queue(&db, "77", "flaky", 1, json!({})).await;
    let last = queue(&db, "77", "give up", 6, json!({})).await;

    let out = delivery::flush(&db, true).await.unwrap();
    assert_eq!(
        out,
        Flushed {
            sent: 2,
            retry: 1,
            failed: 1,
            dropped: 2
        }
    );

    let (status, attempts, _, sent_at, _) = row(&db, &sent).await;
    assert_eq!((status.as_str(), attempts, sent_at), ("sent", 2, true));
    assert_eq!(row(&db, &local).await.0, "sent");
    assert_eq!(row(&db, &fresh).await.0, "pending");
    let (status, _, error, ..) = row(&db, &foreign).await;
    assert_eq!(status, "dropped");
    assert!(
        error
            .unwrap()
            .starts_with("telegram:99 is not linked to you")
    );
    let (status, _, error, ..) = row(&db, &orphan).await;
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("dropped", Some("queued by a process that has ended"))
    );
    let (status, attempts, error, _, later) = row(&db, &retry).await;
    assert_eq!((status.as_str(), attempts, later), ("pending", 2, true));
    assert!(error.unwrap().contains("Internal Server Error"));
    let (status, attempts, ..) = row(&db, &last).await;
    assert_eq!((status.as_str(), attempts), ("failed", 7));
    let (title, body): (String, String) = sqlx::query_as(
        "SELECT title, body FROM notifications WHERE user_id = $1::uuid AND type = 'channel_delivery_failed'",
    )
    .bind(USER)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(title, "A message to telegram could not be delivered");
    assert!(
        body.starts_with("Tried 7 times over 0 minutes. Last error: "),
        "{body}"
    );
    assert!(body.ends_with("\n\ngive up"));

    let texts: Vec<Value> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "sendMessage")
        .map(|(_, b)| b.clone())
        .collect();
    assert!(texts.iter().any(|b| b["chat_id"] == 42
        && b["text"] == "hello there"
        && b["parse_mode"] == "Markdown"));
    assert!(!texts.iter().any(|b| b["chat_id"] == 99));

    // A row left `sending` by an earlier process goes back to `pending`.
    sqlx::query("UPDATE channel_deliveries SET status = 'sending', updated_at = now() - interval '10 minutes' WHERE id = $1::uuid")
        .bind(&retry)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(delivery::requeue_stale(&db).await.unwrap(), 1);
    assert_eq!(row(&db, &retry).await.0, "pending");

    registry::unregister("telegram");
    server.abort();
    drop(pg);
}

#[tokio::test]
async fn telegram_direct_messages_link_and_welcome() {
    let (pg, _url, db) = common::start_pg().await;
    let (base, calls, server) = fake_telegram().await;
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let t = Telegram::new(
        "TOKEN".into(),
        HashSet::default(),
        Some(base),
        Arc::downgrade(&state),
    );
    let msg = |text: &str| json!({ "message_id": 5, "chat": { "id": 500, "type": "private" }, "from": { "id": 500, "username": "neo" }, "text": text });

    Arc::clone(&t).handle(msg("hi")).await;
    Arc::clone(&t).handle(msg("/link")).await;
    Arc::clone(&t)
        .handle(
            json!({ "chat": { "id": -1, "type": "group" }, "from": { "id": 500 }, "text": "x" }),
        )
        .await;

    let sent: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, b)| m == "sendMessage" && b["chat_id"] == 500)
        .map(|(_, b)| b["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0], super::inbound::WELCOME);
    let (code, handle): (String, Option<String>) = sqlx::query_as(
        "SELECT code, external_handle FROM channel_link_codes WHERE channel_type = 'telegram' AND external_id = '500'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(handle.as_deref(), Some("neo"));
    assert_eq!(sent[1], super::inbound::link_reply(&code));
    server.abort();
    drop(pg);
}

/// `resolveTarget` for Teams: an owned identity goes to its stored 1:1
/// conversations (read back from `kv_store`), someone else's 1:1 or a known
/// group conversation is not allowed, an unseen one is unresolved.
#[tokio::test]
async fn teams_targets_resolve_through_stored_conversation_references() {
    let (pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'teams', 'aad-mine', now())",
    )
    .bind(USER)
    .execute(&db)
    .await
    .unwrap();
    let personal = |user: &str, conv: &str| json!({ "user": { "id": "29:x", "aadObjectId": user }, "conversation": { "id": conv, "conversationType": "personal" } });
    for (conv, reference) in [
        ("a:mine", personal("aad-mine", "a:mine")),
        ("a:theirs", personal("aad-theirs", "a:theirs")),
        (
            "19:group@thread.v2",
            json!({ "conversation": { "id": "19:group@thread.v2", "conversationType": "groupChat" } }),
        ),
    ] {
        sqlx::query("INSERT INTO kv_store (key, value) VALUES ($1, $2)")
            .bind(format!("teams:convref:{conv}"))
            .bind(reference.to_string())
            .execute(&db)
            .await
            .unwrap();
    }
    let check = |id: &'static str| delivery::allowed(&db, USER, "teams", id);
    assert_eq!(
        check("aad-mine").await.unwrap(),
        Ok(vec!["a:mine".to_owned()])
    );
    assert_eq!(
        check("a:mine").await.unwrap(),
        Ok(vec!["a:mine".to_owned()])
    );
    let reason = |r: Result<Vec<String>, (delivery::Reason, String)>| r.unwrap_err().0;
    assert_eq!(
        reason(check("a:theirs").await.unwrap()),
        delivery::Reason::NotAllowed
    );
    assert_eq!(
        reason(check("19:group@thread.v2").await.unwrap()),
        delivery::Reason::NotAllowed
    );
    assert_eq!(
        reason(check("a:unseen").await.unwrap()),
        delivery::Reason::Unresolved
    );
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'teams', 'aad-nochat', now())",
    )
    .bind(USER)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        reason(check("aad-nochat").await.unwrap()),
        delivery::Reason::Unresolved
    );
    drop(pg);
}

/// Group enrolment from inside a Telegram group, end to end: `join`
/// enrols and announces, a second `join` is a private refusal, a member
/// takes over from a deactivated owner (mode back to `mention`), the
/// supergroup move keeps the enrolment, and `leave` removes it — each step
/// seen at once by the cached lookup.
#[tokio::test]
async fn telegram_group_enrolment_takeover_move_and_leave() {
    use super::group_store;

    const OTHER: &str = "33333333-3333-4333-8333-333333333333";
    let (pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query(
        "INSERT INTO users (id, username, email) VALUES ($1::uuid, 'bob', 'b@example.test')",
    )
    .bind(OTHER)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'telegram', '43', now())",
    )
    .bind(OTHER)
    .execute(&db)
    .await
    .unwrap();
    let (base, calls, server) = fake_telegram().await;
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let t = Telegram::new(
        "TOKEN".into(),
        HashSet::default(),
        Some(base),
        Arc::downgrade(&state),
    );
    t.set_me(9000, "octi_bot");
    let say = |from: i64, chat: i64, id: i64, text: &str| {
        json!({
            "message_id": id, "chat": { "id": chat, "type": "supergroup", "title": "Crew" },
            "from": { "id": from, "first_name": "M" }, "text": format!("@octi_bot {text}"),
            "entities": [{ "type": "mention", "offset": 0, "length": 9 }]
        })
    };
    let texts = |chat: i64| -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, b)| m == "sendMessage" && b["chat_id"] == chat)
            .map(|(_, b)| b["text"].as_str().unwrap().to_owned())
            .collect()
    };
    let owner = || async {
        group_store::find(&db, "telegram", "-1001")
            .await
            .unwrap()
            .map(|g| (g.owner_user_id, g.mode, g.label))
    };

    Arc::clone(&t).handle(say(42, -1001, 1, "join")).await;
    assert_eq!(
        owner().await,
        Some((USER.into(), "mention".into(), Some("Crew".into())))
    );
    assert!(texts(-1001)[0].starts_with("Octipus joined this channel; *u* enrolled it."));
    Arc::clone(&t).handle(say(42, -1001, 2, "join")).await;
    assert_eq!(texts(42), [super::group::ALREADY_YOURS]);
    // Not addressed: silent.
    Arc::clone(&t)
        .handle(json!({ "message_id": 3, "chat": { "id": -1001, "type": "supergroup" }, "from": { "id": 42 }, "text": "hi all" }))
        .await;
    assert_eq!(texts(-1001).len(), 1);

    // An active owner keeps it; a deactivated one is taken over.
    Arc::clone(&t).handle(say(43, -1001, 4, "join")).await;
    assert_eq!(texts(43), [super::group::Hints::taken("u")]);
    sqlx::query("UPDATE group_channels SET mode = 'listen'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET is_active = false WHERE id = $1::uuid")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    Arc::clone(&t).handle(say(43, -1001, 5, "join")).await;
    assert_eq!(
        owner().await,
        Some((OTHER.into(), "mention".into(), Some("Crew".into())))
    );
    assert!(texts(-1001)[1].starts_with("*bob* took over this channel from *u* (deactivated)."));
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE resource_type = 'group_channel' AND action = 'settings_changed'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(audits, 2);

    // The supergroup move keeps the enrolment.
    Arc::clone(&t)
        .handle(json!({ "message_id": 6, "chat": { "id": -1001, "type": "group" }, "migrate_to_chat_id": -1002 }))
        .await;
    assert_eq!(owner().await, None);
    let moved = group_store::find(&db, "telegram", "-1002")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.owner_user_id, OTHER);

    // `leave` by the owner removes it, announced in the chat.
    Arc::clone(&t).handle(say(43, -1002, 7, "leave")).await;
    assert!(
        group_store::find(&db, "telegram", "-1002")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        texts(-1002),
        ["Octipus left this channel. I'll stay quiet here until someone types `@octi_bot join`."]
    );
    server.abort();
    drop(pg);
}

/// Soak on the database copy (item 2e2e9836): a vault-backed secret is never
/// read from the stored setting, as `loadRuntimeConfig` does; with the vault
/// unreadable it falls through to the environment. Other settings prefer the
/// stored value over the environment.
#[tokio::test]
async fn a_secret_channel_setting_never_comes_from_the_settings_table() {
    let (pg, _, db) = common::start_pg().await;
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category, is_secret) VALUES
           ('telegram.botToken', 'stored-token', 'string', 'channels', true),
           ('teams.appId', 'stored-app', 'string', 'channels', false)",
    )
    .execute(&db)
    .await
    .unwrap();
    let state = |env: &[(&str, &str)]| {
        Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_env(
                    env.iter()
                        .map(|(k, v)| ((*k).into(), (*v).into()))
                        .collect(),
                )
                .with_native(Native::new(db.clone(), Env::new())),
        )
    };
    let token = |s: Arc<AppState>| async move {
        super::credential(
            &s,
            "telegram.botToken",
            "TELEGRAM_BOT_TOKEN",
            Some("telegram_bot_token"),
        )
        .await
    };
    assert_eq!(token(state(&[])).await, None);
    assert_eq!(
        token(state(&[("TELEGRAM_BOT_TOKEN", "env-token")]))
            .await
            .as_deref(),
        Some("env-token")
    );
    let app = super::credential(
        &state(&[("TEAMS_APP_ID", "env-app")]),
        "teams.appId",
        "TEAMS_APP_ID",
        None,
    )
    .await;
    assert_eq!(app.as_deref(), Some("stored-app"));
    drop(pg);
}

/// KI #81: the cron owner's tick (`cron::state_tick`, cron.rs) runs the
/// channel listen tick: a group chat in listen mode with a question left
/// unanswered for 15 minutes gets one offer of help from the `background`
/// model through the Telegram adapter, threaded to the question, with the
/// listen handover appended; the slot is claimed (count 1), and a second
/// tick inside `min_minutes_between` posts nothing more.
#[tokio::test]
async fn cron_tick_runs_the_channel_listen_tick_through_the_adapter() {
    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query(
        "UPDATE model_config SET topics = ARRAY['background'], topic_roles = '{\"background\": \"primary\"}' WHERE name = 'group-test'",
    )
    .execute(&db)
    .await
    .unwrap();
    for (key, value, kind) in [
        ("groupChannels.unpromptedEnabled", "true", "boolean"),
        ("modules.enabled", "[\"channels\"]", "json"),
    ] {
        sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, 'test') ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value")
            .bind(key).bind(value).bind(kind).execute(&db).await.unwrap();
    }
    // Before the front boots: its settings snapshot is read then.
    let rig = rig(&db).await;
    let chat = "-100777";
    let group: String = sqlx::query_scalar(
        "INSERT INTO group_channels (channel_type, channel_id, label, owner_user_id, mode)
         VALUES ('telegram', $1, 'Ops', $2::uuid, 'listen') RETURNING id::text",
    )
    .bind(chat)
    .bind(USER)
    .fetch_one(&db)
    .await
    .unwrap();
    registry::register(Arc::clone(&rig.channel));
    let at = (chrono::Utc::now() - chrono::Duration::minutes(15))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    super::group::record(
        "telegram",
        chat,
        "501",
        super::group::Buffered {
            id: "501".into(),
            author: "bob".into(),
            author_id: Some("9001".into()),
            text: "Does anyone know why the staging DB is slow?".into(),
            at,
            addressed: false,
        },
    );
    crate::cron::state_tick(&rig.state).await;
    let sent = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let found: Vec<Value> = rig
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, b)| m == "sendMessage" && b["chat_id"].to_string().contains("100777"))
                .map(|(_, b)| b.clone())
                .collect();
            if !found.is_empty() {
                break found;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the cron tick posted nothing");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0]["text"],
        "Public answer Mention me to hand it to me."
    );
    assert_eq!(
        sent[0]["reply_to_message_id"].to_string().trim_matches('"'),
        "501"
    );
    let (count, mode): (i32, String) = sqlx::query_as(
        "SELECT unprompted_count::int4, mode FROM group_channels WHERE id = $1::uuid",
    )
    .bind(&group)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!((count, mode.as_str()), (1, "listen"));
    // A second tick inside the minimum gap posts nothing more.
    crate::cron::state_tick(&rig.state).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let posts = rig
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "sendMessage")
        .count();
    assert_eq!(posts, 1);
    registry::unregister("telegram");
    rig.serving.abort();
    rig.bot.abort();
    db.close().await;
    drop(pg);
}

/// KI #68 browser relay (`relayRoomMessage`): a member's post in the web room
/// of a bound thread goes out through the channel's adapter, then the room's
/// answer to it; nothing is relayed while the channels module is off.
#[tokio::test]
async fn browser_posts_in_a_bound_room_are_relayed_through_the_adapter() {
    use super::group_store::{Join, join, resolve_bridged_room};
    use crate::pipeline::auth::{Credential, Principal, User};

    const SPACE: &str = "33333333-3333-4333-8333-333333333334";
    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{USER}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{USER}', 'owner');
         INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let rig = rig(&db).await;
    let Join::Enrolled(mut group) = join(&db, "telegram", "-420044", Some("Crew"), USER)
        .await
        .unwrap()
    else {
        panic!("group was not enrolled");
    };
    sqlx::query("UPDATE group_channels SET workspace_id = $2::uuid WHERE id = $1::uuid")
        .bind(&group.id)
        .bind(SPACE)
        .execute(&db)
        .await
        .unwrap();
    group.workspace_id = Some(SPACE.into());
    let room = resolve_bridged_room(&db, &group, super::MAIN_THREAD, Some("Web"))
        .await
        .unwrap();
    registry::register(Arc::clone(&rig.channel));
    let principal = Principal {
        user: Some(User {
            id: USER.into(),
            username: "u".into(),
            is_admin: false,
            scopes: Vec::new(),
            credential: Credential::Session { user_agent: None },
            actor_user_id: None,
        }),
        workspace: None,
    };
    let posted = crate::routes::rooms::post(
        State(Arc::clone(&rig.state)),
        axum::Extension(principal),
        Path((SPACE.to_owned(), room.clone())),
        axum::body::Bytes::from(
            json!({ "content": "from the web Bridged question", "addressed": true }).to_string(),
        ),
    )
    .await
    .unwrap();
    assert!(
        posted.body()["messageId"].is_string(),
        "{:?}",
        posted.body()
    );
    let relayed = |sent: &[(String, Value)]| {
        sent.iter()
            .filter(|(method, body)| method == "sendMessage" && body["chat_id"] == -420_044)
            .map(|(_, body)| body["text"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
    loop {
        let texts = relayed(&rig.sent.lock().unwrap());
        if texts.len() >= 2 || tokio::time::Instant::now() > deadline {
            assert_eq!(
                texts,
                [
                    "*u* (in the web room): from the web Bridged question",
                    "Public answer"
                ]
            );
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// Review KI-C #6 (KI #68): an approval raised in a shared chat that is not
/// the user's own reaches it only while the user is talking there
/// (`attendChat`), and then without its details.
#[tokio::test]
async fn approvals_reach_an_attended_shared_chat_without_details_issue68() {
    use crate::approvals::Ask;
    use tokio_util::sync::CancellationToken;

    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
        .execute(&db)
        .await
        .unwrap();
    let rig = rig(&db).await;
    registry::register(Arc::clone(&rig.channel));
    let session = super::inbound::resolve_session(&db, USER, "telegram", "-100")
        .await
        .unwrap();
    let ask = |question: &'static str| {
        let state = Arc::clone(&rig.state);
        let session = session.clone();
        tokio::spawn(async move {
            let input = Ask {
                user: USER,
                session: &session,
                agent: "agent-68b",
                summary: "Read the private mailbox",
                question,
                options: None,
                kind: "gate",
            };
            state
                .approvals
                .ask(
                    &state,
                    input,
                    std::time::Duration::from_secs(5),
                    CancellationToken::new(),
                )
                .await
        })
    };
    let shared = |sent: &Calls| {
        sent.lock()
            .unwrap()
            .iter()
            .filter(|(m, b)| m == "sendMessage" && b["chat_id"] == -100)
            .map(|(_, b)| b["text"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };

    // Nobody is talking there: the approval waits in the web app.
    let unattended = ask("Open the inbox?");
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert!(shared(&rig.sent).is_empty(), "{:?}", shared(&rig.sent));
    unattended.abort();

    // The user is in that chat now: a prompt without the details.
    let attending = super::approvals::attend_chat(&session);
    let attended = ask("Forward the mail?");
    let mut posted = Vec::new();
    for _ in 0..100 {
        posted = shared(&rig.sent);
        if !posted.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert!(
        posted[0].contains("a step needs your approval"),
        "{posted:?}"
    );
    assert!(
        !posted[0].contains("Read the private mailbox") && !posted[0].contains("Forward the mail?"),
        "{posted:?}"
    );
    attended.abort();
    drop(attending);
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// KI #68 interaction and delivery callbacks: an approval raised in a
/// linked chat's session is posted there and a typed reply answers it; a
/// queued `approval` delivery is dropped once nobody waits for it
/// (`stillWanted`) and, sent on retry, is recorded so a reply in that chat
/// answers it (`onSent`); when the record cannot be made it is requeued,
/// not sent.
#[tokio::test]
async fn chat_approvals_are_answered_by_typed_replies_and_queued_prompts_follow_their_request() {
    use crate::approvals::Ask;
    use tokio_util::sync::CancellationToken;

    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
        .execute(&db)
        .await
        .unwrap();
    let rig = rig(&db).await;
    registry::register(Arc::clone(&rig.channel));
    let session = super::inbound::resolve_session(&db, USER, "telegram", "42")
        .await
        .unwrap();
    let ask = |question: &'static str| {
        let state = Arc::clone(&rig.state);
        let session = session.clone();
        tokio::spawn(async move {
            let input = Ask {
                user: USER,
                session: &session,
                agent: "agent-68",
                summary: "Deploy the release",
                question,
                options: None,
                kind: "gate",
            };
            state
                .approvals
                .ask(
                    &state,
                    input,
                    std::time::Duration::from_mins(1),
                    CancellationToken::new(),
                )
                .await
                .unwrap()
        })
    };
    let texts = |sent: &Calls| {
        sent.lock()
            .unwrap()
            .iter()
            .filter(|(m, b)| m == "sendMessage" && b["chat_id"] == 42)
            .map(|(_, b)| b["text"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    let wait_for = |needle: &'static str| {
        let sent = Arc::clone(&rig.sent);
        async move {
            for _ in 0..200 {
                if texts(&sent).iter().any(|t| t.contains(needle)) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("{needle:?} was not sent: {:?}", texts(&sent));
        }
    };
    let reply = |text: &'static str| {
        super::inbound::route(
            Arc::clone(&rig.state),
            Arc::clone(&rig.channel),
            super::inbound::Inbound {
                chat: "42".into(),
                user: USER.into(),
                text: text.into(),
                message_id: None,
                in_reply_to: None,
                attachments: Vec::new(),
            },
        )
    };

    // Posted with its details in the user's own chat; "yes" approves it.
    let first = ask("Ship it?");
    wait_for("Ship it?").await;
    assert!(
        texts(&rig.sent)
            .iter()
            .any(|t| t.contains("Approval Required") && t.contains("Deploy the release"))
    );
    // Recorded before it reached the platform, so the reply below, sent at
    // once, cannot land between the send and the record (KI #68).
    assert!(
        rig.sent.lock().unwrap().iter().any(|(_, b)| b["text"]
            .as_str()
            .is_some_and(|t| t.contains("Ship it?"))
            && b["recordedAtSend"] == true),
        "the prompt was sent before it was recorded"
    );
    reply("yes").await;
    let answer = first.await.unwrap();
    assert_eq!(answer["approved"], true, "{answer}");
    wait_for("Approved. Continuing...").await;
    let turns = rig.requested.lock().unwrap().len();
    assert_eq!(turns, 0, "the reply started no agent turn");

    // A secret is not given by a "yes" in the chat, but a "no" declines it.
    let secret = {
        let state = Arc::clone(&rig.state);
        let session = session.clone();
        tokio::spawn(async move {
            let args = json!({ "name": "weather-key", "reason": "For the forecast" });
            let args = args.as_object().unwrap();
            let who = [USER, &*session, "agent-68"];
            crate::secret_requests::request(&state, who, args, CancellationToken::new()).await
        })
    };
    wait_for("Reply **no** to decline").await;
    reply("yes").await;
    wait_for("Enter it in the Octipus web app, not here").await;
    assert!(!secret.is_finished());
    reply("no").await;
    let told = secret.await.unwrap().unwrap();
    assert!(told.contains("\"stored\":false"), "{told}");

    // A queued prompt whose request stopped waiting is dropped, not sent.
    let gone: String = sqlx::query_scalar(
        "INSERT INTO channel_deliveries (user_id, channel_type, channel_id, content, kind, meta, attempts, next_attempt_at)
         VALUES ($1::uuid, 'telegram', '42', 'stale prompt', 'approval', $2::jsonb, 1, now() - interval '1 second')
         RETURNING id::text",
    )
    .bind(USER)
    .bind(json!({ "requestId": answer["requestId"] }).to_string())
    .fetch_one(&db)
    .await
    .unwrap();
    // A prompt for a waiting request, sent on retry, is answerable there.
    let second = ask("Migrate the database?");
    wait_for("Migrate the database?").await;
    let pending: String = sqlx::query_scalar(
        "SELECT id::text FROM agent_approvals WHERE status = 'pending' AND question = 'Migrate the database?'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    // Forget the direct post: only the retried delivery records it now.
    super::approvals::forget_all();
    let queued: String = sqlx::query_scalar(
        "INSERT INTO channel_deliveries (user_id, channel_type, channel_id, content, kind, meta, attempts, next_attempt_at)
         VALUES ($1::uuid, 'telegram', '42', 'Approval Required: retried prompt', 'approval', $2::jsonb, 1, now() - interval '1 second')
         RETURNING id::text",
    )
    .bind(USER)
    .bind(json!({ "requestId": pending, "kind": "gate" }).to_string())
    .fetch_one(&db)
    .await
    .unwrap();
    // The record cannot be made (the waiting requests cannot be read): the
    // prompt is not sent unanswerable but requeued for the next retry (KI #68).
    sqlx::query("ALTER TABLE agent_approvals RENAME TO agent_approvals_away")
        .execute(&db)
        .await
        .unwrap();
    let out = delivery::flush(&db, false).await;
    sqlx::query("ALTER TABLE agent_approvals_away RENAME TO agent_approvals")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        out.unwrap(),
        Flushed {
            retry: 2,
            ..Flushed::default()
        }
    );
    assert!(
        !texts(&rig.sent)
            .iter()
            .any(|t| t.contains("retried prompt")),
        "the prompt was sent although it could not be recorded"
    );
    let (status, attempts, error, sent_at, _) = row(&db, &queued).await;
    assert_eq!((status.as_str(), attempts, sent_at), ("pending", 2, false));
    assert!(error.is_some());
    assert!(!super::approvals::any_posted());

    // Let only this delivery run. The view permits one statement to read
    // approvals from the pool. The previous retry used up that read to
    // check whether the request was waiting, then failed to record it.
    sqlx::query(
        "UPDATE channel_deliveries SET next_attempt_at = CASE WHEN id = $1::uuid
             THEN now() ELSE 'infinity'::timestamptz END
         WHERE id IN ($1::uuid, $2::uuid)",
    )
    .bind(&queued)
    .bind(&gone)
    .execute(&db)
    .await
    .unwrap();
    sqlx::raw_sql(
        "CREATE SEQUENCE test_approval_read AS integer MINVALUE 0 MAXVALUE 1 START WITH 1;
         ALTER TABLE agent_approvals RENAME TO agent_approvals_away;
         CREATE VIEW agent_approvals AS
            SELECT id, status FROM agent_approvals_away
            WHERE (SELECT nextval('test_approval_read')) = 1;",
    )
    .execute(&db)
    .await
    .unwrap();
    let out = delivery::flush(&db, false).await;
    sqlx::raw_sql(
        "ALTER VIEW agent_approvals RENAME TO test_approval_view;
         ALTER TABLE agent_approvals_away RENAME TO agent_approvals;",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        out.unwrap(),
        Flushed {
            sent: 1,
            ..Flushed::default()
        }
    );
    assert_eq!(row(&db, &queued).await.0, "sent");
    // The retry records its prompt before the platform sees it, so a reply
    // typed while the delivery is in flight answers it (KI #68).
    assert!(
        rig.sent.lock().unwrap().iter().any(|(_, b)| b["text"]
            .as_str()
            .is_some_and(|t| t.contains("retried prompt"))
            && b["recordedAtSend"] == true),
        "the retried prompt was sent before it was recorded"
    );
    reply("no").await;
    let answer = second.await.unwrap();
    assert_eq!(answer["approved"], false, "{answer}");
    wait_for("Declined.").await;

    sqlx::query("UPDATE channel_deliveries SET next_attempt_at = now() WHERE id = $1::uuid")
        .bind(&gone)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        delivery::flush(&db, false).await.unwrap(),
        Flushed {
            dropped: 1,
            ..Flushed::default()
        }
    );
    assert_eq!(row(&db, &gone).await.2.as_deref(), Some("no longer wanted"));
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// KI #68: an ASK-level permission request of a Telegram session is posted
/// in its chat and answered by a typed reply there; the waiting agent wakes
/// with the answer, and the confirmation names the tool. A CLI question
/// stays pending until it gets a valid answer or is declined. A prompt
/// that cannot be delivered is denied so the turn does not hang.
#[tokio::test]
async fn permission_prompts_are_answered_by_typed_replies_issue68() {
    use octipus_agent::permissions::{ApprovalRequest, PermissionManager};

    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
        .execute(&db)
        .await
        .unwrap();
    let rig = rig(&db).await;
    registry::register(Arc::clone(&rig.channel));
    super::permission_prompts::forget_all();
    let pm = rig.state.gateway_handler().map_or_else(
        || {
            let pm = PermissionManager::new(db.clone());
            super::permission_prompts::listen(&rig.state, &pm);
            pm
        },
        |d| Arc::clone(d.permissions()),
    );
    let texts = |chat: i64| {
        rig.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, b)| m == "sendMessage" && b["chat_id"] == chat)
            .map(|(_, b)| b["text"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    let wait_for = |chat: i64, needle: &'static str| {
        let sent = Arc::clone(&rig.sent);
        async move {
            for _ in 0..200 {
                let hit = sent.lock().unwrap().iter().any(|(m, b)| {
                    m == "sendMessage"
                        && b["chat_id"] == chat
                        && b["text"].as_str().is_some_and(|t| t.contains(needle))
                });
                if hit {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("{needle:?} was not sent to {chat}");
        }
    };
    let reply = |text: &'static str| {
        super::inbound::route(
            Arc::clone(&rig.state),
            Arc::clone(&rig.channel),
            super::inbound::Inbound {
                chat: "42".into(),
                user: USER.into(),
                text: text.into(),
                message_id: None,
                in_reply_to: None,
                attachments: Vec::new(),
            },
        )
    };
    let request = |session: String, command: &str| ApprovalRequest {
        user_id: USER.into(),
        agent_id: "agent-68".into(),
        tool_id: "shell".into(),
        action: "execute".into(),
        tool_name: Some("shell".into()),
        args: json!({ "command": command }),
        session_id: Some(session),
        ..ApprovalRequest::default()
    };
    let session = super::inbound::resolve_session(&db, USER, "telegram", "42")
        .await
        .unwrap();

    // Posted with its details; "yes" approves it and wakes the agent.
    let id = pm
        .request_approval(request(session.clone(), "ls -la"))
        .await
        .unwrap();
    wait_for(42, "Command: ls -la").await;
    assert!(texts(42).iter().any(|t| t.starts_with(
        "🔒 Permission required in the workspace “Default”: the agent wants to use \"shell\"."
    )));
    reply("yes").await;
    let (approved, _) = pm
        .wait_for_approval(&id, None, None, Some(std::time::Duration::from_secs(5)))
        .await;
    assert!(approved, "the typed yes did not approve the request");
    wait_for(42, "Permission granted for \"shell\". Continuing...").await;
    assert_eq!(
        rig.requested.lock().unwrap().len(),
        0,
        "the reply started a turn"
    );

    let question = pm
        .request_approval(ApprovalRequest {
            tool_id: octipus_agent::swarm::CLI_QUESTION_TOOL.into(),
            tool_name: Some("ask".into()),
            args: json!({ "questions": [{ "question": "Which database?" }] }),
            ..request(session.clone(), "")
        })
        .await
        .unwrap();
    wait_for(42, "Which database?").await;
    let state = &rig.state;
    let try_reply = |chat: &'static str, text: &'static str, has_attachments| async move {
        super::permission_prompts::try_resolve_prompt_reply(
            state,
            &super::approvals::Reply {
                user: USER,
                kind: "telegram",
                chat,
                thread: None,
                text,
                has_attachments,
            },
        )
        .await
        .unwrap()
    };
    assert!(!try_reply("43", "no", false).await);
    assert!(!try_reply("42", "no", true).await);
    assert!(!try_reply("42", "maybe", false).await);
    reply("yes").await;
    wait_for(42, "\"yes\" alone does not answer them").await;
    let status: String =
        sqlx::query_scalar("SELECT status FROM permission_requests WHERE id = $1::uuid")
            .bind(&question)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    reply("no").await;
    wait_for(42, "Permission denied for \"ask\".").await;
    let status: String =
        sqlx::query_scalar("SELECT status FROM permission_requests WHERE id = $1::uuid")
            .bind(&question)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(status, "denied");

    // Resolution from the web app removes the prompt from the chat too.
    let id = pm
        .request_approval(request(session.clone(), "rm -rf build"))
        .await
        .unwrap();
    wait_for(42, "Command: rm -rf build").await;
    assert!(pm.deny(&id, USER, None).await.unwrap());
    assert!(!try_reply("42", "no", false).await);

    // An undeliverable prompt is denied, not left to stall.
    let failing = super::inbound::resolve_session(&db, USER, "telegram", "77")
        .await
        .unwrap();
    let id = pm
        .request_approval(request(failing, "make deploy"))
        .await
        .unwrap();
    let (approved, resolution) = pm
        .wait_for_approval(&id, None, None, Some(std::time::Duration::from_secs(5)))
        .await;
    assert!(!approved);
    let status: String =
        sqlx::query_scalar("SELECT status FROM permission_requests WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(status, "denied", "{resolution:?}");
    super::permission_prompts::forget_all();
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// The user's own chat says which workspace a permission request is from; a
/// group chat, which others read, does not.
#[tokio::test]
async fn a_permission_prompt_names_its_workspace_only_in_the_users_own_chat() {
    use octipus_agent::permissions::{ApprovalRequest, PermissionManager};

    const PLACE: &str = "44444444-4444-4444-8444-444444444444";
    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test');
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES ('{PLACE}', '{USER}', 'garden', E'Gar\nden', 'g', 'personal');
         INSERT INTO group_channels (id, channel_type, channel_id, label, owner_user_id) VALUES ('{PLACE}', 'telegram', '-100', 'Group', '{USER}');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let rig = rig(&db).await;
    registry::register(Arc::clone(&rig.channel));
    super::permission_prompts::forget_all();
    let pm = rig.state.gateway_handler().map_or_else(
        || {
            let pm = PermissionManager::new(db.clone());
            super::permission_prompts::listen(&rig.state, &pm);
            pm
        },
        |d| Arc::clone(d.permissions()),
    );
    // The text posted in `chat` for one request, however long it takes.
    let ask = async |chat: i64, group: bool, tool: &str, args: Value| {
        let session = super::inbound::resolve_session(&db, USER, "telegram", &chat.to_string())
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET workspace_id = $2::uuid, group_channel_id = CASE WHEN $3 THEN $2::uuid END WHERE id = $1::uuid")
            .bind(&session)
            .bind(PLACE)
            .bind(group)
            .execute(&db)
            .await
            .unwrap();
        let id = pm
            .request_approval(ApprovalRequest {
                user_id: USER.into(),
                agent_id: "agent".into(),
                tool_id: tool.into(),
                action: "execute".into(),
                tool_name: Some("shell".into()),
                args,
                session_id: Some(session),
                ..ApprovalRequest::default()
            })
            .await
            .unwrap();
        let text = loop {
            let posted = {
                let mut sent = rig.sent.lock().unwrap();
                sent.iter()
                    .position(|(m, b)| m == "sendMessage" && b["chat_id"] == chat)
                    .map(|at| sent.remove(at).1)
            };
            if let Some(posted) = posted {
                break posted["text"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert!(pm.deny(&id, USER, None).await.unwrap());
        text
    };
    let command = json!({ "command": "ls" });
    let own = ask(42, false, "shell", command.clone()).await;
    assert!(
        own.starts_with("🔒 Permission required in the workspace “Gar den”: the agent wants to use \"shell\".\nCommand: ls"),
        "{own}"
    );
    let question = json!({ "questions": [{ "question": "Which one?" }] });
    let tool = octipus_agent::swarm::CLI_QUESTION_TOOL;
    let own = ask(42, false, tool, question).await;
    assert!(
        own.starts_with(
            "❓ The agent in the workspace “Gar den” has a question for you:\n• Which one?"
        ),
        "{own}"
    );
    let shared = ask(-100, true, "shell", command).await;
    assert!(
        shared.contains("I could not show you the details privately"),
        "{shared}"
    );
    assert!(
        !shared.contains("Gar") && !shared.contains("workspace"),
        "{shared}"
    );
    super::permission_prompts::forget_all();
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// KI #68 review: permission details go only to a chat that is still the
/// user's verified own (not after the binding is revoked or moved to
/// another user), and a reply is bound to the prompts that were newest when
/// it came in: a prompt posted later is never answered by it, and one
/// resolved meanwhile is reported as stale. Both prompt kinds are pending.
#[tokio::test]
async fn permission_prompts_need_a_current_binding_and_replies_stay_bound_issue68() {
    use crate::approvals::{Ask, Decision, Responder};
    use octipus_agent::permissions::{ApprovalRequest, PermissionManager};
    use tokio_util::sync::CancellationToken;

    const OTHER: &str = "33333333-3333-4333-8333-333333333333";
    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, email) VALUES ($1::uuid, 'other', 'o@example.test')",
    )
    .bind(OTHER)
    .execute(&db)
    .await
    .unwrap();
    let rig = rig(&db).await;
    registry::register(Arc::clone(&rig.channel));
    super::permission_prompts::forget_all();
    let pm = rig.state.gateway_handler().map_or_else(
        || {
            let pm = PermissionManager::new(db.clone());
            super::permission_prompts::listen(&rig.state, &pm);
            pm
        },
        |d| Arc::clone(d.permissions()),
    );
    let sent_with = |needle: &str| {
        rig.sent.lock().unwrap().iter().any(|(m, b)| {
            m == "sendMessage"
                && b["chat_id"] == 42
                && b["text"].as_str().is_some_and(|t| t.contains(needle))
        })
    };
    let wait_for = |needle: &'static str| async move {
        for _ in 0..200 {
            if sent_with(needle) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{needle:?} was not sent to 42");
    };
    let status = |id: String| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM permission_requests WHERE id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    let session = super::inbound::resolve_session(&db, USER, "telegram", "42")
        .await
        .unwrap();
    let request = |command: &str| ApprovalRequest {
        user_id: USER.into(),
        agent_id: "agent-68".into(),
        tool_id: "shell".into(),
        action: "execute".into(),
        tool_name: Some("shell".into()),
        args: json!({ "command": command }),
        session_id: Some(session.clone()),
        ..ApprovalRequest::default()
    };
    let reply = |text: &'static str| super::approvals::Reply {
        user: USER,
        kind: "telegram",
        chat: "42",
        thread: None,
        text,
        has_attachments: false,
    };
    let state = &rig.state;

    // Both kinds pending: an older permission prompt and a newer approval.
    let first = pm.request_approval(request("ls first")).await.unwrap();
    wait_for("Command: ls first").await;
    let before_approval = super::approvals::seen();
    let ask = |question: &'static str| {
        let state = Arc::clone(&rig.state);
        let session = session.clone();
        tokio::spawn(async move {
            let input = Ask {
                user: USER,
                session: &session,
                agent: "agent-68",
                summary: "Deploy the release",
                question,
                options: None,
                kind: "gate",
            };
            state
                .approvals
                .ask(
                    &state,
                    input,
                    std::time::Duration::from_mins(1),
                    CancellationToken::new(),
                )
                .await
                .unwrap()
        })
    };
    let approval = ask("Ship it?");
    wait_for("Ship it?").await;
    // A reply that came in before the approval was recorded never picks it,
    // though the choice is made after the database reads.
    let early = reply("no");
    assert!(
        super::approvals::newest_shown(state, &early, before_approval)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !super::approvals::try_resolve(state, &early, None, before_approval)
            .await
            .unwrap()
    );
    // The reply comes in now; both prompts are chosen at this point.
    let r = reply("no");
    let seen = super::approvals::seen();
    let shown = super::approvals::newest_shown(state, &r, seen)
        .await
        .unwrap();
    let chosen = super::permission_prompts::newest(&r);
    assert!(shown.is_some() && chosen.is_some());
    // A newer permission prompt arrives while the reply is handled, and the
    // chosen one is resolved in the web app.
    let later = pm.request_approval(request("rm -rf later")).await.unwrap();
    wait_for("Command: rm -rf later").await;
    assert!(pm.approve(&first, USER, None).await.unwrap());
    // The approval answer goes to the approval shown, not to the new prompt.
    assert!(
        super::approvals::try_resolve(state, &r, shown, seen)
            .await
            .unwrap()
    );
    let answer = approval.await.unwrap();
    assert_eq!(answer["approved"], false, "{answer}");
    assert_eq!(status(later.clone()).await, "pending");
    // The chosen permission prompt was resolved meanwhile: stale, the new
    // prompt is untouched; with nothing chosen the reply is not consumed.
    assert!(
        super::permission_prompts::try_resolve(&r, chosen)
            .await
            .unwrap()
    );
    wait_for("was already answered elsewhere or has expired").await;
    assert_eq!(status(later.clone()).await, "pending");
    assert!(
        !super::permission_prompts::try_resolve(&r, None)
            .await
            .unwrap()
    );
    assert!(
        !super::approvals::try_resolve(state, &reply("yes"), None, seen)
            .await
            .unwrap()
    );
    assert_eq!(status(later.clone()).await, "pending");
    assert!(pm.deny(&later, USER, None).await.unwrap());

    // Close two posted approvals through the web decision path. The earlier
    // reply can acknowledge the first closure only. A later reply still
    // gets its own late notice, even though neither request is pending.
    let close = |question: &'static str| async move {
        let approval = ask(question);
        wait_for(question).await;
        let id: String = sqlx::query_scalar(
            "SELECT id::text FROM agent_approvals WHERE question = $1 AND status = 'pending'",
        )
        .bind(question)
        .fetch_one(state.db().unwrap())
        .await
        .unwrap();
        let decision = state
            .approvals
            .decide(state, &id, Responder::Owner(USER), false, None)
            .await
            .unwrap();
        assert!(matches!(decision, Decision::Resolved(_)));
        assert_eq!(approval.await.unwrap()["approved"], false);
    };
    close("Close first in the web app?").await;
    let seen_first = super::approvals::seen();
    close("Close second in the web app?").await;
    let seen_second = super::approvals::seen();
    let late = reply("yes");
    assert!(
        super::approvals::try_resolve(state, &late, None, seen_first)
            .await
            .unwrap()
    );
    assert!(
        !super::approvals::try_resolve(state, &late, None, seen_first)
            .await
            .unwrap()
    );
    assert!(
        super::approvals::try_resolve(state, &late, None, seen_second)
            .await
            .unwrap()
    );

    // Revoked: the session keeps chat 42, but it is no longer the user's.
    sqlx::query("DELETE FROM channel_identities WHERE user_id = $1::uuid AND external_id = '42'")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    let revoked = pm
        .request_approval(request("cat revoked-secret"))
        .await
        .unwrap();
    // Reassigned: chat 42 now belongs to another user.
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'telegram', '42', now())",
    )
    .bind(OTHER)
    .execute(&db)
    .await
    .unwrap();
    let moved = pm
        .request_approval(request("cat moved-secret"))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!sent_with("revoked-secret") && !sent_with("moved-secret"));
    assert!(!sent_with(
        "Permission required: the agent wants to use \"shell\".\nCommand: cat"
    ));
    // Left to the web app, not denied.
    assert_eq!(status(revoked.clone()).await, "pending");
    assert_eq!(status(moved.clone()).await, "pending");
    assert!(super::permission_prompts::newest(&reply("yes")).is_none());
    for id in [revoked, moved] {
        assert!(pm.deny(&id, USER, None).await.unwrap());
    }
    super::permission_prompts::forget_all();
    super::approvals::forget_all();
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// KI #68 review: a reply in the owner's private chat answers the forwarded
/// background approval it came in for, even when a direct approval is
/// recorded in that chat while the reply is handled. The bucket is chosen
/// from prompts recorded by the reply's cutoff, for open approvals and for
/// late notices alike.
#[tokio::test]
async fn forwarded_approvals_keep_their_bucket_at_the_reply_cutoff_issue68() {
    use crate::approvals::{Ask, Decision, Responder};
    use tokio_util::sync::CancellationToken;

    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
        .execute(&db)
        .await
        .unwrap();
    let rig = rig(&db).await;
    registry::register(Arc::clone(&rig.channel));
    super::approvals::forget_all();
    let sent_with = |needle: &str| {
        rig.sent.lock().unwrap().iter().any(|(m, b)| {
            m == "sendMessage"
                && b["chat_id"] == 42
                && b["text"].as_str().is_some_and(|t| t.contains(needle))
        })
    };
    let wait_for = |needle: &'static str| async move {
        for _ in 0..200 {
            if sent_with(needle) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{needle:?} was not sent to 42");
    };
    let direct = super::inbound::resolve_session(&db, USER, "telegram", "42")
        .await
        .unwrap();
    let ws = crate::pipeline::workspace::ensure_personal_default(&db, USER)
        .await
        .unwrap();
    let background: String = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title, status)
         VALUES ($1::uuid, $2::uuid, 'heartbeat', 'heartbeat', 'heartbeat', 'active') RETURNING id::text",
    )
    .bind(USER)
    .bind(&ws)
    .fetch_one(&db)
    .await
    .unwrap();
    let state = &rig.state;
    let ask = |session: String, question: &'static str| {
        let state = Arc::clone(&rig.state);
        tokio::spawn(async move {
            let input = Ask {
                user: USER,
                session: &session,
                agent: "agent-68",
                summary: "Deploy the release",
                question,
                options: None,
                kind: "gate",
            };
            state
                .approvals
                .ask(
                    &state,
                    input,
                    std::time::Duration::from_mins(1),
                    CancellationToken::new(),
                )
                .await
                .unwrap()
        })
    };
    let id_of = |question: &'static str| async move {
        sqlx::query_scalar::<_, String>("SELECT id::text FROM agent_approvals WHERE question = $1")
            .bind(question)
            .fetch_one(state.db().unwrap())
            .await
            .unwrap()
    };
    let deny = |question: &'static str| async move {
        let id = id_of(question).await;
        let decision = state
            .approvals
            .decide(state, &id, Responder::Owner(USER), false, None)
            .await
            .unwrap();
        assert!(matches!(decision, Decision::Resolved(_)), "{question}");
    };
    let reply = super::approvals::Reply {
        user: USER,
        kind: "telegram",
        chat: "42",
        thread: None,
        text: "yes",
        has_attachments: false,
    };

    // Open: the forwarded approval is waiting when the reply comes in; a
    // direct one is recorded in the same chat while the reply is handled.
    let forwarded = ask(background.clone(), "Background deploy?");
    wait_for("Background deploy?").await;
    let seen = super::approvals::seen();
    let late_direct = ask(direct.clone(), "Direct deploy?");
    wait_for("Direct deploy?").await;
    let shown = super::approvals::newest_shown(state, &reply, seen)
        .await
        .unwrap();
    assert!(shown.is_some(), "the forwarded approval was not chosen");
    assert!(
        super::approvals::try_resolve(state, &reply, shown, seen)
            .await
            .unwrap()
    );
    assert_eq!(forwarded.await.unwrap()["approved"], true);
    let status = |question: &'static str| async move {
        sqlx::query_scalar::<_, String>("SELECT status FROM agent_approvals WHERE question = $1")
            .bind(question)
            .fetch_one(state.db().unwrap())
            .await
            .unwrap()
    };
    assert_eq!(status("Direct deploy?").await, "pending");
    deny("Direct deploy?").await;
    assert_eq!(late_direct.await.unwrap()["approved"], false);
    super::approvals::forget_all();

    // Late notice: the forwarded approval was closed in the web app before
    // the reply came in; a direct one is recorded after it.
    let forwarded = ask(background, "Background restart?");
    wait_for("Background restart?").await;
    deny("Background restart?").await;
    assert_eq!(forwarded.await.unwrap()["approved"], false);
    let seen = super::approvals::seen();
    let late_direct = ask(direct, "Direct restart?");
    wait_for("Direct restart?").await;
    assert!(
        super::approvals::try_resolve(state, &reply, None, seen)
            .await
            .unwrap(),
        "the forwarded approval's late notice was not given"
    );
    assert_eq!(status("Direct restart?").await, "pending");
    deny("Direct restart?").await;
    assert_eq!(late_direct.await.unwrap()["approved"], false);
    super::approvals::forget_all();
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// Runs `hook` as its schedule would, and waits until `count` messages of the
/// Bot API have gone out.
async fn run_routine(db: &PgPool, rig: &Rig, hook: &str, count: usize) {
    let fire = crate::schedule_fire::Fire {
        trigger_type: "schedule",
        manual_test: true,
    };
    let ran = crate::schedule_fire::trigger_by_id(
        db,
        &Env::new(),
        hook,
        fire,
        Some(hook),
        &json!({ "schedule": {} }),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let (_, result) = ran.expect("the routine ran");
    assert!(result.success, "{:?}", result.error);
    // The message goes out on its own task, and its id is stored after that.
    for _ in 0..200 {
        let kept: i64 =
            sqlx::query_scalar("SELECT count(*) FROM kv_store WHERE key LIKE 'chat:continues:%'")
                .fetch_one(db)
                .await
                .unwrap();
        if sent_messages(rig).len() >= count && kept >= i64::try_from(count).unwrap() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("fewer than {count} messages: {:?}", sent_messages(rig));
}

/// The `sendMessage` bodies so far.
fn sent_messages(rig: &Rig) -> Vec<Value> {
    rig.sent
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "sendMessage")
        .map(|(_, body)| body.clone())
        .collect()
}

#[tokio::test]
async fn a_reply_to_a_routines_message_carries_its_conversation_on() {
    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
        .execute(&db)
        .await
        .unwrap();
    let rig = rig(&db).await;
    registry::register(Arc::clone(&rig.channel));
    sqlx::query("DELETE FROM channel_identities WHERE external_id = '77'")
        .execute(&db)
        .await
        .unwrap();
    crate::pipeline::workspace::ensure_personal_default(&db, USER)
        .await
        .unwrap();
    let hook: String = sqlx::query_scalar(
        "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config)
         VALUES ($1::uuid, 'Morning brief', 'schedule', '{}', 'spawn_agent',
                 '{\"agentPrompt\": \"Write the morning brief\", \"notifyOwner\": true, \"orchestrated\": true}')
         RETURNING id::text",
    )
    .bind(USER)
    .fetch_one(&db)
    .await
    .unwrap();
    run_routine(&db, &rig, &hook, 1).await;
    let routine: String =
        sqlx::query_scalar("SELECT id::text FROM sessions WHERE channel_type = 'hook'")
            .fetch_one(&db)
            .await
            .unwrap();
    // The fake Bot API numbers a message by how many calls it has had.
    let number = |needle: &str| {
        let calls = rig.sent.lock().unwrap();
        calls
            .iter()
            .position(|(_, b)| b["text"].as_str().is_some_and(|t| t.contains(needle)))
            .map(|i| (1001 + i).to_string())
    };
    let result =
        number("Reply to this message to continue").expect("the result explains how to reply");
    assert_eq!(
        super::continues::session(&db, "telegram", USER, "other-chat", &result)
            .await
            .unwrap(),
        None
    );
    let say = |text: &str, id: &str, in_reply_to: Option<String>| {
        super::inbound::route(
            Arc::clone(&rig.state),
            Arc::clone(&rig.channel),
            super::inbound::Inbound {
                chat: "42".into(),
                user: USER.into(),
                text: text.into(),
                message_id: Some(id.into()),
                in_reply_to,
                attachments: Vec::new(),
            },
        )
    };
    let asked = |session: String| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT content FROM messages WHERE session_id = $1::uuid AND role = 'user'
                  ORDER BY created_at",
            )
            .bind(session)
            .fetch_all(&db)
            .await
            .unwrap()
        }
    };

    say("And the weather?", "5", Some(result)).await;
    let questions = asked(routine.clone()).await;
    assert_eq!(
        questions.last().unwrap(),
        "And the weather?",
        "{questions:?}"
    );
    // The model saw the routine's own question before it.
    let last = rig.requested.lock().unwrap().last().unwrap().to_string();
    assert!(last.contains("Write the morning brief"), "{last}");
    let answer = sent_messages(&rig).last().unwrap().clone();
    assert_eq!(answer["reply_to_message_id"], 5, "{answer}");

    // A reply to that answer stays in the routine's conversation.
    let calls = rig.sent.lock().unwrap().len();
    say("And tomorrow?", "6", Some((1000 + calls).to_string())).await;
    assert_eq!(
        asked(routine.clone()).await.last().unwrap(),
        "And tomorrow?"
    );

    // A message that is no reply, and a reply to an unknown one, are the chat's own.
    say("Hello", "7", None).await;
    say("Hello again", "8", Some("999999".into())).await;
    assert_eq!(
        asked(routine.clone()).await.last().unwrap(),
        "And tomorrow?"
    );
    let chat = super::inbound::resolve_session(&db, USER, "telegram", "42")
        .await
        .unwrap();
    assert_eq!(asked(chat).await, ["Hello", "Hello again"]);

    routine_messages_the_user_itself(&db, &rig, &routine).await;
    routine_asks_where_the_user_talks_from(&db, &rig, &routine).await;

    let supervisor: String = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, workspace_id, title, channel_type, channel_id, context)
         SELECT user_id, workspace_id, 'Companion', 'webchat', 'test-controller',
                '{\"companionSupervisor\": {\"modelName\": \"group-test\"}}'
           FROM sessions WHERE id = $1::uuid RETURNING id::text",
    )
    .bind(&routine)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, supervisor_session_id, model_name)
         SELECT user_id, workspace_id, true, 'coordinate', id, 'group-test' FROM sessions WHERE id = $1::uuid",
    )
    .bind(&supervisor)
    .execute(&db)
    .await
    .unwrap();
    say("What work do I have?", "51", None).await;
    assert_eq!(asked(supervisor.clone()).await, ["What work do I have?"]);
    let result = number("Reply to this message to continue").unwrap();
    say("Continue this report", "52", Some(result)).await;
    assert_eq!(
        asked(supervisor).await.last().unwrap(),
        "Continue this report"
    );
    assert_eq!(
        asked(routine.clone()).await.last().unwrap(),
        "And tomorrow?"
    );
    let request = rig.requested.lock().unwrap().last().unwrap().to_string();
    assert!(
        request.contains(&format!(
            "direct reply to a notification from session {routine}"
        )),
        "{request}"
    );

    sqlx::query("UPDATE sessions SET protection_level = 3 WHERE id = $1::uuid")
        .bind(&routine)
        .execute(&db)
        .await
        .unwrap();
    say(
        "Use the protected session",
        "53",
        number("Reply to this message to continue"),
    )
    .await;
    assert_eq!(
        asked(routine.clone()).await.last().unwrap(),
        "Use the protected session"
    );

    registry::unregister("telegram");
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// A routine's session has no chat: a permission it asks for while the user
/// carries it on from one is asked there, and a typed "yes" grants it.
async fn routine_asks_where_the_user_talks_from(db: &PgPool, rig: &Rig, routine: &str) {
    use octipus_agent::permissions::{ApprovalRequest, PermissionManager};

    super::permission_prompts::forget_all();
    let pm = rig.state.gateway_handler().map_or_else(
        || {
            let pm = PermissionManager::new(db.clone());
            super::permission_prompts::listen(&rig.state, &pm);
            pm
        },
        |d| Arc::clone(d.permissions()),
    );
    let ask = |command: &str| {
        pm.request_approval(ApprovalRequest {
            user_id: USER.into(),
            agent_id: "agent-routine".into(),
            tool_id: "shell".into(),
            action: "execute".into(),
            tool_name: Some("shell".into()),
            args: json!({ "command": command }),
            session_id: Some(routine.to_owned()),
            ..ApprovalRequest::default()
        })
    };
    let prompted = |needle: &str| {
        sent_messages(rig)
            .iter()
            .any(|m| m["text"].as_str().is_some_and(|t| t.contains(needle)))
    };
    // On its own, a routine's session reaches no chat.
    ask("echo alone").await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!prompted("echo alone"));

    let attending = super::approvals::attend_chat_from(routine, "telegram", "42");
    ask("echo together").await.unwrap();
    for _ in 0..200 {
        if prompted("echo together") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(prompted("echo together"), "{:?}", sent_messages(rig));
    let turns = rig.requested.lock().unwrap().len();
    super::inbound::route(
        Arc::clone(&rig.state),
        Arc::clone(&rig.channel),
        super::inbound::Inbound {
            chat: "42".into(),
            user: USER.into(),
            text: "yes".into(),
            message_id: Some("9".into()),
            in_reply_to: None,
            attachments: Vec::new(),
        },
    )
    .await;
    assert_eq!(
        rig.requested.lock().unwrap().len(),
        turns,
        "the answer started no turn"
    );
    drop(attending);
    assert_eq!(super::approvals::talking_from(routine), None);
}

/// What a routine sends with `send_to_user` can be replied to as well; what
/// an ordinary chat sends cannot.
async fn routine_messages_the_user_itself(db: &PgPool, rig: &Rig, routine: &str) {
    use octipus_tools::messaging::MessagingHost as _;

    let host = crate::turn_tools::ApiMessaging {
        state: Arc::downgrade(&rig.state),
        db: db.clone(),
    };
    let chat = super::inbound::resolve_session(db, USER, "telegram", "42")
        .await
        .unwrap();
    for (session, continues) in [(routine, Some(routine)), (chat.as_str(), None)] {
        host.send(USER, "telegram", "42", "Disk is nearly full", Some(session))
            .await
            .unwrap();
        // The fake Bot API numbers a message by how many calls it has had.
        let id = (1000 + rig.sent.lock().unwrap().len()).to_string();
        let known = super::continues::session(db, "telegram", USER, "42", &id)
            .await
            .unwrap();
        assert_eq!(
            known,
            continues.map(|session| super::continues::ReplyTarget::Active(session.to_owned()))
        );
    }
    // A group an admin approved numbers its messages on its own: one of them
    // must not claim that number in the user's chat with the bot.
    sqlx::query(
        "INSERT INTO notification_destinations (channel_type, channel_id, label)
         VALUES ('telegram', '-100', 'Team')",
    )
    .execute(db)
    .await
    .unwrap();
    host.send(
        USER,
        "telegram",
        "-100",
        "Disk is nearly full",
        Some(routine),
    )
    .await
    .unwrap();
    let id = (1000 + rig.sent.lock().unwrap().len()).to_string();
    let known = super::continues::session(db, "telegram", USER, "42", &id)
        .await
        .unwrap();
    assert_eq!(known, None);
}

/// A stand-in Slack: the Web API calls the adapter makes, recorded, and its
/// Socket Mode socket, fed from the returned sender.
async fn fake_slack() -> (
    String,
    Calls,
    tokio::sync::mpsc::UnboundedSender<Value>,
    tokio::task::JoinHandle<()>,
) {
    use axum::extract::ws::{Message, WebSocketUpgrade};

    let sent: Calls = Arc::default();
    let (events, queued) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let queued = Arc::new(tokio::sync::Mutex::new(queued));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let recorded = Arc::clone(&sent);
    let app = axum::Router::new()
        .route(
            "/socket",
            axum::routing::get(move |up: WebSocketUpgrade| {
                let queued = Arc::clone(&queued);
                async move {
                    up.on_upgrade(move |mut socket| async move {
                        let mut queued = queued.lock().await;
                        loop {
                            tokio::select! {
                                Some(event) = queued.recv() => {
                                    let text = Message::text(event.to_string());
                                    if socket.send(text).await.is_err() {
                                        break;
                                    }
                                }
                                ack = socket.recv() => if ack.is_none() { break },
                            }
                        }
                    })
                }
            }),
        )
        .route(
            "/{method}",
            post(move |Path(method): Path<String>, body: axum::body::Bytes| {
                let recorded = Arc::clone(&recorded);
                async move {
                    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    recorded.lock().unwrap().push((method, body));
                    Json(json!({ "ok": true, "ts": "9.0", "user_id": "UBOT",
                            "url": format!("ws://{address}/socket") }))
                }
            }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), sent, events, task)
}

/// A conversation in a Slack direct message, end to end: the message comes in
/// over the socket, the permission request of that session is posted in the
/// same direct message with its details, and the typed "yes" approves it.
#[tokio::test]
async fn a_slack_direct_message_gets_its_permission_requests() {
    use super::registry::Channel as _;
    use octipus_agent::permissions::{ApprovalRequest, PermissionManager};

    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'slack', 'U1', now())",
    )
    .bind(USER)
    .execute(&db)
    .await
    .unwrap();
    let rig = rig(&db).await;
    let (base, sent, events, slack_server) = fake_slack().await;
    let slack = super::slack::Slack::new(
        "xoxb".into(),
        "xapp".into(),
        Some(base),
        Arc::downgrade(&rig.state),
    );
    registry::register(slack.clone());
    let running = tokio::spawn(Arc::clone(&slack).run());
    super::permission_prompts::forget_all();
    let pm = rig.state.gateway_handler().map_or_else(
        || {
            let pm = PermissionManager::new(db.clone());
            super::permission_prompts::listen(&rig.state, &pm);
            pm
        },
        |d| Arc::clone(d.permissions()),
    );
    let posted = |chat: &'static str, needle: &'static str| {
        let sent = Arc::clone(&sent);
        async move {
            for _ in 0..200 {
                let hit = sent.lock().unwrap().iter().any(|(method, body)| {
                    method == "chat.postMessage"
                        && body["channel"] == chat
                        && body.to_string().contains(needle)
                });
                if hit {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!(
                "{needle:?} was not posted in {chat}: {:?}",
                sent.lock().unwrap()
            );
        }
    };
    let say = |chat: &str, user: &str, text: &str| {
        events
            .send(
                json!({ "envelope_id": text, "type": "events_api", "payload": { "event": {
                "type": "message", "channel_type": "im", "channel": chat,
                "user": user, "text": text, "ts": "1.0" } } }),
            )
            .unwrap();
    };

    say("D1", "U1", "hello");
    posted("D1", "Public answer").await;
    // The direct message is the user's own now, and nobody else's.
    assert!(delivery::owns_chat(&db, USER, "slack", "D1").await.unwrap());
    let other = "33333333-3333-4333-8333-333333333333";
    assert!(
        !delivery::owns_chat(&db, other, "slack", "D1")
            .await
            .unwrap()
    );
    assert!(
        delivery::allowed(&db, USER, "slack", "D1")
            .await
            .unwrap()
            .is_ok()
    );

    let session = super::inbound::resolve_session(&db, USER, "slack", "D1")
        .await
        .unwrap();
    let id = pm
        .request_approval(ApprovalRequest {
            user_id: USER.into(),
            agent_id: "agent-slack".into(),
            tool_id: "shell".into(),
            action: "execute".into(),
            tool_name: Some("shell".into()),
            args: json!({ "command": "ls -la" }),
            session_id: Some(session),
            ..ApprovalRequest::default()
        })
        .await
        .unwrap();
    posted("D1", "Command: ls -la").await;
    say("D1", "U1", "yes");
    let (approved, _) = pm
        .wait_for_approval(&id, None, None, Some(std::time::Duration::from_secs(5)))
        .await;
    assert!(approved, "the typed yes did not approve the request");
    posted("D1", "Permission granted for").await;

    // `/steer` makes up a message event, and can be typed between two people:
    // it does not say whose direct message a chat is.
    events
        .send(
            json!({ "envelope_id": "steer", "type": "slash_commands", "payload": {
            "command": "/steer", "channel_name": "directmessage", "channel_id": "D2",
            "user_id": "U1", "text": "faster" } }),
        )
        .unwrap();
    posted("D2", "").await;
    assert!(!delivery::owns_chat(&db, USER, "slack", "D2").await.unwrap());

    super::permission_prompts::forget_all();
    slack.stop();
    running.abort();
    slack_server.abort();
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}

/// The same over Slack, where a reply is a thread: the answer goes into it,
/// and what the run asks is asked in that direct message.
#[tokio::test]
async fn a_slack_thread_on_a_routines_message_carries_it_on() {
    use super::registry::Channel as _;
    use crate::approvals::Ask;
    use tokio_util::sync::CancellationToken;

    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'slack', 'U1', now())",
    )
    .bind(USER)
    .execute(&db)
    .await
    .unwrap();
    let rig = rig(&db).await;
    let (base, sent, events, slack_server) = fake_slack().await;
    let slack = super::slack::Slack::new(
        "xoxb".into(),
        "xapp".into(),
        Some(base),
        Arc::downgrade(&rig.state),
    );
    registry::register(slack.clone());
    let running = tokio::spawn(Arc::clone(&slack).run());
    let routine = "55555555-5555-4555-8555-555555555555";
    sqlx::query(
        "INSERT INTO sessions (id, user_id, channel_type, channel_id, title)
         VALUES ($1::uuid, $2::uuid, 'hook', $1, 'Routine: Morning brief')",
    )
    .bind(routine)
    .bind(USER)
    .execute(&db)
    .await
    .unwrap();
    // The stand-in numbers every message "9.0".
    delivery::deliver_from(
        &db,
        USER,
        "slack",
        "U1",
        &super::registry::Outbound::text("Disk is nearly full"),
        routine,
    )
    .await
    .unwrap();

    events
        .send(
            json!({ "envelope_id": "reply", "type": "events_api", "payload": { "event": {
            "type": "message", "channel_type": "im", "channel": "D1", "user": "U1",
            "text": "Which disk?", "ts": "10.0", "thread_ts": "9.0" } } }),
        )
        .unwrap();
    let posted = |needle: &'static str| {
        let sent = Arc::clone(&sent);
        async move {
            for _ in 0..200 {
                let hit = sent.lock().unwrap().iter().find_map(|(method, body)| {
                    (method == "chat.postMessage"
                        && body["channel"] == "D1"
                        && body.to_string().contains(needle))
                    .then(|| body.clone())
                });
                if let Some(body) = hit {
                    return body;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("{needle:?} was not posted: {:?}", sent.lock().unwrap());
        }
    };
    let answer = posted("Public answer").await;
    assert_eq!(answer["thread_ts"], "9.0", "{answer}");
    let asked: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM messages WHERE session_id = $1::uuid AND role = 'user'",
    )
    .bind(routine)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(asked, ["Which disk?"]);

    let attending = super::approvals::attend_chat_from(routine, "slack", "D1");
    let state = Arc::clone(&rig.state);
    let question = tokio::spawn(async move {
        let input = Ask {
            user: USER,
            session: routine,
            agent: "agent-routine",
            summary: "Clean up",
            question: "Delete the old logs?",
            options: None,
            kind: "gate",
        };
        state
            .approvals
            .ask(
                &state,
                input,
                std::time::Duration::from_secs(20),
                CancellationToken::new(),
            )
            .await
            .unwrap()
    });
    posted("Delete the old logs?").await;
    events
        .send(
            json!({ "envelope_id": "yes", "type": "events_api", "payload": { "event": {
            "type": "message", "channel_type": "im", "channel": "D1", "user": "U1",
            "text": "yes", "ts": "11.0" } } }),
        )
        .unwrap();
    let decided = question.await.unwrap();
    assert_eq!(decided["approved"], true, "{decided}");
    drop(attending);

    slack.stop();
    running.abort();
    slack_server.abort();
    rig.serving.abort();
    rig.bot.abort();
    drop(pg);
}
