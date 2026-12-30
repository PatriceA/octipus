//! Known issues #51 / #52 on a real Postgres (Docker, label
//! `octipus-rust-test=1`): an owner prompt raised by the backend is listed by
//! the endpoint the mobile client polls, pushed to the paired phone (a fake
//! Appwrite Messaging server records the push) and answered over the API.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use octipus_agent::classifier::Classification;
use octipus_agent::hub::Hub;
use octipus_agent::pipeline_walk::{Ask, PipelineEffects, Verdict};
use octipus_agent::root_turn::TurnOutcome;
use octipus_agent::service::{MessageResult, TurnCancelled};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::gateway::{Gateway, GatewayConfig, PgBackend};
use crate::pipeline::{Credential, Native, Principal, User, Workspace};
use crate::routes::{chat, vault};

const OWNER: &str = "51515151-5151-4515-8515-000000000001";
const WS: &str = "51515151-5151-4515-8515-000000000002";
const SESSION: &str = "51515151-5151-4515-8515-000000000003";
const TOKEN: &str = "fcm-device-token-of-the-owner-phone-0001";
const MASTER: &str = "test-only-master-key-0123456789abcdef";

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

fn principal() -> Principal {
    Principal {
        user: Some(User {
            id: OWNER.into(),
            username: "owner".into(),
            is_admin: false,
            scopes: vec![],
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: Some(Workspace::Personal { id: WS.into() }),
    }
}

/// A fake Appwrite: every request's path and JSON body is recorded, answered 201.
async fn fake_appwrite() -> (String, Seen, tokio::task::JoinHandle<()>) {
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
        let log = Arc::clone(&log);
        async move {
            let v = serde_json::from_slice(&body).unwrap_or(Value::Null);
            log.lock().unwrap().push((uri.path().to_owned(), v));
            (axum::http::StatusCode::CREATED, "{}")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), seen, task)
}

async fn setup(db: &PgPool, endpoint: &str) -> Arc<AppState> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r"INSERT INTO users (id, username, preferences) VALUES ('{OWNER}', 'owner', '{{}}');
           INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind)
             VALUES ('{WS}', '{OWNER}', '{OWNER}', 'default', 'Default', 'default', true, 'personal');
           INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
             VALUES ('{SESSION}', '{OWNER}', '{WS}', 'mobile', 'phone');
           INSERT INTO push_tokens (user_id, token, platform) VALUES ('{OWNER}', '{TOKEN}', 'android');"
    )))
    .execute(db)
    .await
    .unwrap();
    let native = Native::new(
        db.clone(),
        [("MASTER_KEY".to_owned(), MASTER.to_owned())].into(),
    );
    let keys = native.vault_keys().await.unwrap();
    let cfg = json!({"endpoint":endpoint,"projectId":"p","providerId":"fcm","apiKey":"k"});
    vault::store(
        db,
        &keys,
        vault::Owner {
            user: "system",
            scope: "system",
            workspace: None,
        },
        "appwrite_push",
        &cfg.to_string(),
        "api_key",
        None,
        [None, None, None],
        vault::Expiry::Unset,
    )
    .await
    .unwrap()
    .unwrap();
    Arc::new(AppState::new(None, None).unwrap().with_native(native))
}

/// The pending list the mobile client polls, until it holds one prompt.
async fn poll_pending(state: &Arc<AppState>) -> Value {
    for _ in 0..500 {
        let reply = chat::pending(State(Arc::clone(state)), Extension(principal()))
            .await
            .unwrap();
        let list = reply.body()["approvals"].clone();
        if list.as_array().is_some_and(|a| !a.is_empty()) {
            return list;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no pending approval appeared");
}

/// The push the fake Appwrite received, waiting for the spawned send.
async fn pushed(seen: &Seen) -> Value {
    for _ in 0..500 {
        if let Some((_, body)) = seen
            .lock()
            .unwrap()
            .iter()
            .find(|(path, _)| path == "/messaging/messages/push")
        {
            return body.clone();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no push reached Appwrite");
}

#[tokio::test]
async fn a_qa_escalation_is_pushed_listed_and_answered_over_the_api_issue51() {
    let (pg, _url, db) = common::start_pg().await;
    let (endpoint, seen, server) = fake_appwrite().await;
    let state = setup(&db, &endpoint).await;
    let pipeline: String = sqlx::query_scalar(
        "INSERT INTO pipelines (root_agent_id, session_id, user_id, workspace_id, title, type, status)
         VALUES ('root', $1::uuid, $2::uuid, $3::uuid, 'Port', 'test', 'running') RETURNING id::text",
    )
    .bind(SESSION)
    .bind(OWNER)
    .bind(WS)
    .fetch_one(&db)
    .await
    .unwrap();
    let manager = crate::agent_host::pipeline_effects::manager(&state, db.clone());

    // The walker's real escalation after QA retries ran out.
    let asking = {
        let (manager, pipeline) = (Arc::clone(&manager), pipeline.clone());
        tokio::spawn(async move {
            let verdict = Verdict {
                issues: vec!["criterion 2 unmet".into()],
                feedback: "missing test".into(),
                ..Verdict::default()
            };
            let ask = Ask::QaEscalation {
                node: "QA Validation".into(),
                attempts: 3,
                verdict,
                best_attempt: String::new(),
            };
            manager.effects().ask(&pipeline, ask).await
        })
    };

    // Listed for the mobile client with both actionable options.
    let list = poll_pending(&state).await;
    let prompt = &list[0];
    assert_eq!(prompt["kind"], "gate");
    assert_eq!(
        prompt["options"],
        json!([
            "Continue Anyway",
            octipus_agent::pipeline_walk::QA_REWORK,
            "Abort Pipeline"
        ])
    );
    let request = prompt["requestId"].as_str().unwrap().to_owned();

    // Pushed to the paired phone, deep-linked to the request.
    let push = pushed(&seen).await;
    assert_eq!(push["title"], "Approval Required");
    assert_eq!(
        push["targets"],
        json!([&crate::routes::devices::target_id(TOKEN)])
    );
    assert_eq!(push["data"]["requestId"], request.as_str());
    assert_eq!(push["data"]["kind"], "approval");
    // Both say where: the phone may have another workspace open.
    for told in [&push["data"], prompt] {
        assert_eq!(told["workspaceId"], WS, "{told}");
        assert_eq!(told["workspaceName"], "Default", "{told}");
    }
    assert!(
        push["body"]
            .as_str()
            .unwrap()
            .contains("QA validation failed after 3 attempts"),
        "{push}"
    );

    // Answered over the mobile decision endpoint.
    let body = json!({"requestId":request,"approved":true,"response":"Abort Pipeline"});
    let reply = chat::approve(
        State(Arc::clone(&state)),
        Extension(principal()),
        Bytes::from(body.to_string()),
    )
    .await
    .unwrap();
    assert_eq!(reply.body(), &json!({"resolved":true}));
    let answer = tokio::time::timeout(Duration::from_secs(10), asking)
        .await
        .unwrap()
        .unwrap();
    assert!(answer.approved);
    assert_eq!(answer.response.as_deref(), Some("Abort Pipeline"));
    let status: String =
        sqlx::query_scalar("SELECT status FROM agent_approvals WHERE id = $1::uuid")
            .bind(&request)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(status, "approved");

    server.abort();
    db.close().await;
    drop(pg);
}

/// The owner of a session in a space they left still gets the request, without
/// the name of the space.
#[tokio::test]
async fn a_request_from_a_space_the_user_left_does_not_name_it() {
    const SPACE: &str = "51515151-5151-4515-8515-000000000004";
    let (pg, _url, db) = common::start_pg().await;
    let (endpoint, seen, server) = fake_appwrite().await;
    let state = setup(&db, &endpoint).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'left', 'Left behind', 'left', 'shared');
         UPDATE sessions SET workspace_id = '{SPACE}' WHERE id = '{SESSION}'"
    )))
    .execute(&db)
    .await
    .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let asking = {
        let (state, cancel) = (Arc::clone(&state), cancel.clone());
        tokio::spawn(async move {
            let ask = crate::approvals::Ask {
                user: OWNER,
                session: SESSION,
                agent: "root",
                summary: "Go on",
                question: "Go on?",
                options: None,
                kind: "gate",
            };
            state
                .approvals
                .ask(&state, ask, Duration::from_secs(30), cancel)
                .await
        })
    };
    let list = poll_pending(&state).await;
    let push = pushed(&seen).await;
    assert_eq!(push["data"]["sessionId"], SESSION);
    for told in [&list[0], &push] {
        assert!(!told.to_string().contains("Left behind"), "{told}");
        assert!(!told.to_string().contains(SPACE), "{told}");
    }
    cancel.cancel();
    let _ = asking.await.unwrap();
    server.abort();
    db.close().await;
    drop(pg);
}

/// As `a_permission_request_does_not_wait_for_the_name_of_its_workspace` of
/// octipus-agent: with `workspaces` locked, or unreadable, the approval goes
/// out without the name.
#[tokio::test]
async fn an_approval_does_not_wait_for_the_name_of_its_workspace() {
    let (pg, _url, db) = common::start_pg().await;
    let (endpoint, seen, server) = fake_appwrite().await;
    let state = setup(&db, &endpoint).await;
    // The name that the push for one approval has. With a `lock`, that is held
    // until the approval is there to be answered, however long it takes.
    let ask = async |lock: Option<sqlx::Transaction<'_, sqlx::Postgres>>| {
        let cancel = tokio_util::sync::CancellationToken::new();
        let asking = {
            let (state, cancel) = (Arc::clone(&state), cancel.clone());
            tokio::spawn(async move {
                let ask = crate::approvals::Ask {
                    user: OWNER,
                    session: SESSION,
                    agent: "root",
                    summary: "Go on",
                    question: "Go on?",
                    options: None,
                    kind: "gate",
                };
                state
                    .approvals
                    .ask(&state, ask, Duration::from_hours(1), cancel)
                    .await
            })
        };
        if let Some(lock) = lock {
            while sqlx::query_scalar::<_, i64>("SELECT count(*) FROM agent_approvals")
                .fetch_one(&db)
                .await
                .unwrap()
                == 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            lock.rollback().await.unwrap();
        }
        let push = loop {
            let push = {
                let mut seen = seen.lock().unwrap();
                seen.iter()
                    .position(|(path, _)| path == "/messaging/messages/push")
                    .map(|at| seen.remove(at).1)
            };
            if let Some(push) = push {
                break push;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        cancel.cancel();
        let _ = asking.await.unwrap();
        assert_eq!(push["data"]["sessionId"], SESSION);
        push["data"]["workspaceName"].clone()
    };
    let mut lock = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE workspaces IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    assert_eq!(ask(Some(lock)).await, Value::Null);
    assert_eq!(ask(None).await, "Default");
    sqlx::query("ALTER TABLE workspaces RENAME COLUMN name TO gone")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(ask(None).await, Value::Null);
    server.abort();
    db.close().await;
    drop(pg);
}

#[tokio::test]
async fn an_agent_question_is_polled_then_answered_with_a_bare_1_issue52() {
    let (pg, _url, db) = common::start_pg().await;
    let (endpoint, seen, server) = fake_appwrite().await;
    let state = setup(&db, &endpoint).await;

    // The agent's `request_user_approval` with options (asked as a gate).
    let asking = {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let ask = crate::approvals::Ask {
                user: OWNER,
                session: SESSION,
                agent: "root",
                summary: "Database choice",
                question: "Which database?",
                options: Some(vec!["Postgres".into(), "SQLite".into()]),
                kind: "gate",
            };
            let cancel = tokio_util::sync::CancellationToken::new();
            state
                .approvals
                .ask(&state, ask, Duration::from_secs(30), cancel)
                .await
        })
    };

    // Exposed on the endpoint the mobile client polls.
    let list = poll_pending(&state).await;
    assert_eq!(list[0]["question"], "Which database?");
    assert_eq!(list[0]["options"], json!(["Postgres", "SQLite"]));
    let request = list[0]["requestId"].as_str().unwrap().to_owned();
    // A client without buttons gets the numbered text fallback.
    let push = pushed(&seen).await;
    assert!(
        push["body"]
            .as_str()
            .unwrap()
            .ends_with("1. Postgres\n2. SQLite\nReply with the number."),
        "{push}"
    );

    // A plain chat reply "1" in that session resolves it end to end.
    let body = json!({"message":"1","sessionId":SESSION});
    let res = chat::chat(
        State(Arc::clone(&state)),
        Extension(principal()),
        axum::http::HeaderMap::new(),
        Bytes::from(body.to_string()),
    )
    .await
    .unwrap();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let reply: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["response"], "Answered: Postgres");
    assert_eq!(reply["resolvedApproval"], request.as_str());
    let answer = tokio::time::timeout(Duration::from_secs(10), asking)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(answer["approved"], true);
    assert_eq!(answer["response"], "Postgres");
    let left = chat::pending(State(Arc::clone(&state)), Extension(principal()))
        .await
        .unwrap();
    assert_eq!(left.body()["approvals"], json!([]));

    server.abort();
    db.close().await;
    drop(pg);
}

/// The end of a chat turn as [`crate::reply_push::turn_ended`] is told it.
fn turn_end(outcome: Option<TurnOutcome>, control: bool) -> MessageResult {
    MessageResult {
        response: "The secret answer".into(),
        session_id: Some(SESSION.into()),
        agent_id: None,
        outcome,
        classification: Classification::fixed("task", 1.0),
        latency_ms: None,
        limit: None,
        not_started: false,
        unstored: false,
        spoken: false,
        media: vec![],
        apps: vec![],
        internal: false,
        message_id: None,
        control,
    }
}

/// The heading, body and data of every push so far, once there are `n`.
async fn pushes(seen: &Seen, n: usize) -> Vec<Value> {
    for _ in 0..500 {
        let all: Vec<Value> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == "/messaging/messages/push")
            .map(|(_, body)| json!([body["title"], body["body"], body["data"]]))
            .collect();
        if all.len() >= n {
            return all;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("fewer than {n} pushes reached Appwrite");
}

#[tokio::test]
async fn the_end_of_a_turn_is_pushed_unless_its_chat_is_on_a_screen() {
    let (pg, _url, db) = common::start_pg().await;
    let (endpoint, seen, server) = fake_appwrite().await;
    let state = setup(&db, &endpoint).await;
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let time = Arc::clone(&clock);
    let gateway = Gateway::new(
        Hub::new(10),
        Arc::new(PgBackend::new(&state)),
        GatewayConfig {
            clock: Arc::new(move || time.load(Ordering::SeqCst)),
            ..GatewayConfig::default()
        },
    );
    assert!(state.gateway.set(Arc::clone(&gateway)).is_ok());
    let (tx, _frames) = tokio::sync::mpsc::unbounded_channel();
    let phone = gateway.open_federated(tx, OWNER, "phone", "phone").unwrap();
    let ping = |viewing: Option<&str>| {
        let mut frame = json!({"type": "ping"});
        if let Some(session) = viewing {
            frame["viewing"] = session.into();
        }
        let (gateway, phone) = (Arc::clone(&gateway), phone.clone());
        async move { gateway.handle_message(&phone, &frame.to_string()).await }
    };
    let ended = |end| crate::reply_push::turn_ended(&state, OWNER, SESSION, &end);
    let answered = || Ok(turn_end(Some(TurnOutcome::Success), false));

    // None of these is told: a command, a stopped turn, one dropped from the
    // queue, and an answer that is on the screen.
    ended(Ok(turn_end(None, true)));
    ended(Ok(turn_end(Some(TurnOutcome::Cancelled), false)));
    ended(Err(TurnCancelled {
        session_id: SESSION.into(),
        reason: "stopped".into(),
    }));
    ping(Some(SESSION)).await;
    ended(answered());

    // Another chat is open; then the app was left, or vanished unsaid.
    sqlx::query("UPDATE sessions SET title = 'Trip to Lisbon'")
        .execute(&db)
        .await
        .unwrap();
    ping(Some(WS)).await;
    ended(answered());
    let first = pushes(&seen, 1).await;
    assert_eq!(
        first,
        [json!(["Octipus answered", "Trip to Lisbon",
            {"kind": "reply", "type": "chat_reply", "sessionId": SESSION, "workspaceId": WS}])]
    );
    ping(Some(SESSION)).await;
    ping(None).await;
    ended(Ok(turn_end(Some(TurnOutcome::Failed), false)));
    let second = pushes(&seen, 2).await;
    assert_eq!(second[1][0], "Octipus could not finish");

    // The title of a chat that has read confidential content stays here.
    sqlx::query("UPDATE sessions SET protection_level = 3")
        .execute(&db)
        .await
        .unwrap();
    ping(Some(SESSION)).await;
    clock.fetch_add(80_000, Ordering::SeqCst);
    ended(answered());
    let third = pushes(&seen, 3).await;
    assert_eq!(third.len(), 3);
    assert_eq!(third[2][1], "Open the chat to read it.");
    assert!(!json!(third).to_string().contains("secret answer"));

    server.abort();
    db.close().await;
    drop(pg);
}
