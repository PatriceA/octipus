//! Where a channel message goes with Companion on: which conversation takes
//! it, where its approvals are asked, and where the answer comes back.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::super::inbound::{Inbound, route};
use super::super::registry::{self, Channel, Outbound};
use super::{ReplyGate, Rig, USER, common, rig_with_reply_gate, seed};
use crate::approvals::Ask;

const MAIL: &str = "u@example.test";

/// A channel that only records what it is asked to send.
struct Recorder {
    kind: &'static str,
    sent: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl Channel for Recorder {
    fn kind(&self) -> &'static str {
        self.kind
    }
    fn name(&self) -> &'static str {
        "Recorder"
    }
    fn connected(&self) -> bool {
        true
    }
    async fn webhook(&self, _: &HeaderMap, _: Bytes) -> Response {
        StatusCode::NOT_FOUND.into_response()
    }
    async fn send(&self, chat: &str, msg: &Outbound) -> Result<String, String> {
        let mut sent = self.sent.lock().unwrap();
        sent.push((chat.to_owned(), msg.content.clone()));
        Ok(format!("<sent-{}@{}>", sent.len(), self.kind))
    }
}

struct World {
    db: PgPool,
    rig: Rig,
    /// A routine's session, in the user's default workspace.
    routine: String,
    supervisor: String,
    pg: common::Pg,
}

impl World {
    async fn start(autonomy: &str) -> Self {
        Self::start_with(autonomy, None).await
    }

    /// The model holds its first answer to a message containing "Bridged
    /// question" until the returned gate is released: the turn is running.
    async fn gated(autonomy: &str) -> (Self, ReplyGate) {
        let gate = ReplyGate::default();
        (Self::start_with(autonomy, Some(gate.clone())).await, gate)
    }

    async fn start_with(autonomy: &str, gate: Option<ReplyGate>) -> Self {
        let (pg, _, db) = common::start_pg().await;
        seed(&db).await;
        sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
            .execute(&db)
            .await
            .unwrap();
        let rig = rig_with_reply_gate(&db, gate).await;
        registry::register(Arc::clone(&rig.channel));
        let ws = crate::pipeline::workspace::ensure_personal_default(&db, USER)
            .await
            .unwrap();
        let session = async |kind: &str, context: Value| -> String {
            sqlx::query_scalar(
                "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title, context)
                 VALUES ($1::uuid, $2::uuid, $3, gen_random_uuid()::text, $3, $4::jsonb) RETURNING id::text",
            )
            .bind(USER)
            .bind(&ws)
            .bind(kind)
            .bind(context.to_string())
            .fetch_one(&db)
            .await
            .unwrap()
        };
        let routine = session("hook", json!({})).await;
        let supervisor = session(
            "webchat",
            json!({ "companionSupervisor": { "modelName": "group-test" } }),
        )
        .await;
        sqlx::query(
            "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, supervisor_session_id, model_name)
             VALUES ($1::uuid, $2::uuid, true, $3, $4::uuid, 'group-test')",
        )
        .bind(USER)
        .bind(&ws)
        .bind(autonomy)
        .bind(&supervisor)
        .execute(&db)
        .await
        .unwrap();
        Self {
            db,
            rig,
            routine,
            supervisor,
            pg,
        }
    }

    async fn say(
        &self,
        channel: Arc<dyn Channel>,
        chat: &str,
        text: &str,
        in_reply_to: Option<&str>,
    ) {
        route(
            Arc::clone(&self.rig.state),
            channel,
            Inbound {
                chat: chat.into(),
                user: USER.into(),
                text: text.into(),
                message_id: None,
                in_reply_to: in_reply_to.map(str::to_owned),
                attachments: Vec::new(),
            },
        )
        .await;
    }

    async fn asked(&self, session: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT content FROM messages WHERE session_id = $1::uuid AND role = 'user'
              ORDER BY created_at",
        )
        .bind(session)
        .fetch_all(&self.db)
        .await
        .unwrap()
    }

    /// Asks a gate approval of `session` and leaves it waiting.
    fn ask(&self, session: &str, question: &str) -> tokio::task::JoinHandle<()> {
        let state = Arc::clone(&self.rig.state);
        let (session, question) = (session.to_owned(), question.to_owned());
        tokio::spawn(async move {
            let input = Ask {
                user: USER,
                session: &session,
                agent: "agent-807",
                summary: "Deploy the release",
                question: &question,
                options: None,
                kind: "gate",
            };
            let _ = state
                .approvals
                .ask(
                    &state,
                    input,
                    std::time::Duration::from_secs(20),
                    CancellationToken::new(),
                )
                .await;
        })
    }

    /// Whether the fake Telegram got a message with `needle` in time.
    async fn telegram_got(&self, needle: &str) -> Option<usize> {
        for _ in 0..100 {
            let at = self.rig.sent.lock().unwrap().iter().position(|(m, b)| {
                m == "sendMessage" && b["text"].as_str().is_some_and(|t| t.contains(needle))
            });
            if at.is_some() {
                return at;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        None
    }

    /// A goal of the routine's workspace that the routine works on.
    async fn linked_goal(&self) -> String {
        let goal: String = sqlx::query_scalar(
            "INSERT INTO companion_goals (user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state)
             SELECT user_id, workspace_id, gen_random_uuid(), 'Brief', 'Brief', 'Brief', '[\"done\"]', 'active'
               FROM sessions WHERE id = $1::uuid RETURNING id::text",
        )
        .bind(&self.routine)
        .fetch_one(&self.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO companion_session_links (goal_id, session_id, purpose) VALUES ($1::uuid, $2::uuid, 'work')",
        )
        .bind(&goal)
        .bind(&self.routine)
        .execute(&self.db)
        .await
        .unwrap();
        goal
    }

    /// Queues Companion's work for the routine: the owner's reply from
    /// Telegram chat 42, handed on.
    async fn delegate(&self, message: &str) {
        let goal = self.linked_goal().await;
        let basis = json!({
            "source": "owner_message", "quote": "rerun the brief",
            "replyTo": { "session": self.routine, "channel": "telegram", "chat": "42" },
        });
        sqlx::query(
            "INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, basis)
             VALUES ($1::uuid, gen_random_uuid(), $2::uuid, 'message_session', $3, $4::jsonb)",
        )
        .bind(&goal)
        .bind(&self.routine)
        .bind(message)
        .bind(basis.to_string())
        .execute(&self.db)
        .await
        .unwrap();
    }

    /// The Telegram messages so far that ask for an approval: chat and text.
    async fn approval_posts(&self) -> Vec<(String, String)> {
        for _ in 0..100 {
            let posts: Vec<(String, String)> = self
                .rig
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(method, _)| method == "sendMessage")
                .filter_map(|(_, body)| {
                    let text = body["text"].as_str()?;
                    text.to_lowercase().contains("approval").then(|| {
                        let chat = body["chat_id"].to_string().replace('"', "");
                        (chat, text.to_owned())
                    })
                })
                .collect();
            if !posts.is_empty() {
                // Time for a second destination to be posted to.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                return posts;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Vec::new()
    }

    fn stop(self) {
        registry::unregister("telegram");
        registry::unregister("email");
        self.rig.serving.abort();
        self.rig.bot.abort();
        drop(self.pg);
    }
}

/// The user's mail address, linked, with one accepted mail in `thread`.
async fn link_mail(db: &PgPool, thread: &str) -> Arc<Recorder> {
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'email', $2, now())",
    )
    .bind(USER)
    .bind(MAIL)
    .execute(db)
    .await
    .unwrap();
    let account: String = sqlx::query_scalar(
        "INSERT INTO mail_accounts (user_id, label, address, protocol, incoming)
         VALUES ($1::uuid, 'bot', 'bot@octipus.test', 'imap', '{}') RETURNING id::text",
    )
    .bind(USER)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO email_channel_messages (account_id, direction, status, address, user_id, thread_key)
         VALUES ($1::uuid, 'in', 'accepted', $2, $3::uuid, $4)",
    )
    .bind(account)
    .bind(MAIL)
    .bind(USER)
    .bind(thread)
    .execute(db)
    .await
    .unwrap();
    let mail = Arc::new(Recorder {
        kind: "email",
        sent: Mutex::default(),
    });
    registry::register(mail.clone());
    mail
}

/// An email turn is restricted and its text is not the owner typing: it never
/// reaches Companion, and a reply continues the session it answers.
#[tokio::test]
async fn mail_never_reaches_companion() {
    let world = World::start("coordinate").await;
    let mail = link_mail(&world.db, "thread-1").await;

    world
        .say(mail.clone(), "thread-1", "A new request by mail", None)
        .await;
    assert!(world.asked(&world.supervisor).await.is_empty());
    let own = super::super::inbound::resolve_session(&world.db, USER, "email", "thread-1")
        .await
        .unwrap();
    assert_eq!(world.asked(&own).await, ["A new request by mail"]);

    super::super::continues::remember(
        &world.db,
        "email",
        USER,
        MAIL,
        &["<result@email>".into()],
        &world.routine,
    )
    .await
    .unwrap();
    world
        .say(
            mail.clone(),
            "thread-1",
            "And by mail, what is next?",
            Some("<result@email>"),
        )
        .await;
    assert!(world.asked(&world.supervisor).await.is_empty());
    assert_eq!(
        world.asked(&world.routine).await,
        ["And by mail, what is next?"]
    );
    world.stop();
}

/// Companion's conversation is a web chat: an approval raised while it
/// answers a chat message is asked in that chat.
#[tokio::test]
async fn an_approval_of_companions_turn_is_asked_where_the_user_talks() {
    let world = World::start("coordinate").await;
    let attending = super::super::approvals::attend_chat_from(&world.supervisor, "telegram", "42");
    let waiting = world.ask(&world.supervisor, "Ship it from Companion?");
    assert!(
        world
            .telegram_got("Ship it from Companion?")
            .await
            .is_some(),
        "the approval did not reach the chat"
    );
    drop(attending);
    waiting.abort();
    world.stop();
}

/// No approval prompt is ever mailed: not of a background run, not of a mail
/// conversation.
#[tokio::test]
async fn approvals_are_never_mailed() {
    let world = World::start("coordinate").await;
    let mail = link_mail(&world.db, "thread-2").await;

    let background = world.ask(&world.routine, "Run the nightly deploy?");
    assert!(
        world
            .telegram_got("Run the nightly deploy?")
            .await
            .is_some(),
        "the owner's chats get a background approval"
    );

    let own = super::super::inbound::resolve_session(&world.db, USER, "email", "thread-2")
        .await
        .unwrap();
    let attending = super::super::approvals::attend_chat(&own);
    let by_mail = world.ask(&own, "Forward the report?");
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert!(
        mail.sent.lock().unwrap().is_empty(),
        "{:?}",
        mail.sent.lock().unwrap()
    );
    drop(attending);
    background.abort();
    by_mail.abort();
    world.stop();
}

/// In observation mode Companion cannot act, so a reply goes to the session
/// it answers. A new message is still Companion's.
#[tokio::test]
async fn an_observing_companion_takes_no_replies() {
    let world = World::start("observe").await;
    super::super::continues::remember(
        &world.db,
        "telegram",
        USER,
        "42",
        &["900".into()],
        &world.routine,
    )
    .await
    .unwrap();
    world
        .say(world.rig.channel.clone(), "42", "Rerun it", Some("900"))
        .await;
    assert_eq!(world.asked(&world.routine).await, ["Rerun it"]);
    assert!(world.asked(&world.supervisor).await.is_empty());
    world
        .say(world.rig.channel.clone(), "42", "What is open?", None)
        .await;
    assert_eq!(world.asked(&world.supervisor).await, ["What is open?"]);
    world.stop();
}

/// The owner's row in Companion's conversation says when it was sent and,
/// for a reply, which session it answers and from where.
#[tokio::test]
async fn companions_row_records_what_the_owner_answered() {
    let world = World::start("coordinate").await;
    super::super::continues::remember(
        &world.db,
        "telegram",
        USER,
        "42",
        &["900".into()],
        &world.routine,
    )
    .await
    .unwrap();
    let before = chrono::Utc::now() - chrono::Duration::milliseconds(2);
    world
        .say(
            world.rig.channel.clone(),
            "42",
            "Start the plan",
            Some("900"),
        )
        .await;
    let meta: String = sqlx::query_scalar(
        "SELECT metadata::text FROM messages WHERE session_id = $1::uuid AND role = 'user'",
    )
    .bind(&world.supervisor)
    .fetch_one(&world.db)
    .await
    .unwrap();
    let meta: Value = serde_json::from_str(&meta).unwrap();
    assert_eq!(
        meta["replyTo"],
        json!({ "session": world.routine, "channel": "telegram", "chat": "42" }),
        "{meta}"
    );
    let sent = chrono::DateTime::parse_from_rfc3339(meta["sentAt"].as_str().unwrap()).unwrap();
    assert!(sent >= before && sent <= chrono::Utc::now(), "{meta}");
    world.stop();
}

/// The tool call a real Companion turn makes: the reply it was started with
/// is its own message, so the queued work keeps where the answer goes.
#[tokio::test]
async fn companions_own_turn_hands_the_reply_origin_on() {
    use crate::turn_tools::{AgentRef, Turn, executor};

    let (world, gate) = World::gated("coordinate").await;
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category)
         VALUES ('permissions.rules', '{\"allow\": [\"companion(*)\"]}', 'json', 'test')",
    )
    .execute(&world.db)
    .await
    .unwrap();
    let goal = world.linked_goal().await;
    super::super::continues::remember(
        &world.db,
        "telegram",
        USER,
        "42",
        &["900".into()],
        &world.routine,
    )
    .await
    .unwrap();
    let replying = tokio::spawn(route(
        Arc::clone(&world.rig.state),
        world.rig.channel.clone(),
        Inbound {
            chat: "42".into(),
            user: USER.into(),
            text: "Rerun it (Bridged question)".into(),
            message_id: None,
            in_reply_to: Some("900".into()),
            attachments: Vec::new(),
        },
    ));
    tokio::time::timeout(std::time::Duration::from_secs(20), gate.0.notified())
        .await
        .expect("Companion's turn did not reach the model");
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id::text FROM sessions WHERE id = $1::uuid")
            .bind(&world.supervisor)
            .fetch_one(&world.db)
            .await
            .unwrap();
    let turn = Turn {
        agent: AgentRef::RootOf(world.supervisor.clone()),
        user_id: USER.into(),
        session_id: world.supervisor.clone(),
        workspace_id: Some(workspace),
        role: "general".into(),
        root: true,
        topic: Some("general".into()),
        model_name: None,
        funding: Some("own".into()),
        trigger: "user".into(),
        asked: crate::turn_tools::Asked::Nobody,
        companion_revision: None,
    };
    let tool = executor(&world.rig.state, turn).await.unwrap();
    let out = tool(
        "companion__message_session",
        json!({ "id": goal,
            "input": { "requestKey": "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
                "sessionId": world.routine, "message": "Rerun it" },
            "basis": { "source": "owner_message", "quote": "Rerun it" } }),
    )
    .expect("served")
    .await;
    let kept: Option<String> =
        sqlx::query_scalar("SELECT (basis->'replyTo')::text FROM companion_actions")
            .fetch_optional(&world.db)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("nothing queued: {out:?}"));
    assert_eq!(
        kept.map(|k| serde_json::from_str::<Value>(&k).unwrap()),
        Some(json!({ "session": world.routine, "channel": "telegram", "chat": "42" })),
        "{out:?}"
    );
    gate.1.notify_one();
    replying.await.unwrap();
    world.stop();
}

/// A reply Companion hands to its session: that session's answer comes back
/// to the chat the reply came from, and can be replied to.
#[tokio::test]
async fn a_delegated_replys_answer_reaches_the_chat() {
    let world = World::start("coordinate").await;
    world.delegate("Rerun the brief").await;
    crate::companion_dispatch::tick(&world.rig.state)
        .await
        .unwrap();
    let at = world.telegram_got("Public answer").await;
    let action: (String, Option<String>) =
        sqlx::query_as("SELECT status, result FROM companion_actions")
            .fetch_one(&world.db)
            .await
            .unwrap();
    let at = at.unwrap_or_else(|| panic!("the answer did not reach the chat: {action:?}"));
    // The fake Bot API numbers a message by how many calls it has had.
    let id = (1001 + at).to_string();
    let mut known = None;
    for _ in 0..100 {
        known = super::super::continues::session(&world.db, "telegram", USER, "42", &id)
            .await
            .unwrap();
        if known.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        known,
        Some(super::super::continues::ReplyTarget::Active(
            world.routine.clone()
        ))
    );
    world.stop();
}

/// While Companion's handed-on reply runs, the session's approvals are asked
/// in the chat the reply came from, and only there.
#[tokio::test]
async fn approvals_of_a_delegated_turn_are_asked_in_the_replys_chat() {
    let (world, gate) = World::gated("coordinate").await;
    world.delegate("Rerun the brief (Bridged question)").await;
    crate::companion_dispatch::tick(&world.rig.state)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), gate.0.notified())
        .await
        .expect("the delegated turn did not reach the model");
    let waiting = world.ask(&world.routine, "Send the rerun brief?");
    let posts = world.approval_posts().await;
    let chats: Vec<&str> = posts.iter().map(|(chat, _)| chat.as_str()).collect();
    assert_eq!(chats, ["42"], "{posts:?}");
    gate.1.notify_one();
    waiting.abort();
    world.stop();
}

/// A chat unlinked after the reply is no longer the owner's: the handed-on
/// turn does not attend it, and nothing is posted there.
#[tokio::test]
async fn a_chat_unlinked_since_the_reply_is_not_asked() {
    let (world, gate) = World::gated("coordinate").await;
    world.delegate("Rerun the brief (Bridged question)").await;
    sqlx::query(
        "DELETE FROM channel_identities WHERE channel_type = 'telegram' AND external_id = '42'",
    )
    .execute(&world.db)
    .await
    .unwrap();
    crate::companion_dispatch::tick(&world.rig.state)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), gate.0.notified())
        .await
        .expect("the delegated turn did not reach the model");
    let waiting = world.ask(&world.routine, "Send the rerun brief?");
    let posts = world.approval_posts().await;
    let chats: Vec<&str> = posts.iter().map(|(chat, _)| chat.as_str()).collect();
    // The owner's other chat gets it, as for any background run.
    assert_eq!(chats, ["77"], "{posts:?}");
    gate.1.notify_one();
    waiting.abort();
    world.stop();
}

/// A reply is looked up before anything answers it; a prompt posted during
/// that lookup was not on screen when the user wrote, and stays open.
#[tokio::test]
async fn a_prompt_posted_while_a_reply_is_looked_up_is_not_answered_by_it() {
    use octipus_agent::permissions::{ApprovalRequest, PermissionManager};

    let world = World::start("observe").await;
    super::super::permission_prompts::forget_all();
    let pm = world.rig.state.gateway_handler().map_or_else(
        || {
            let pm = PermissionManager::new(world.db.clone());
            super::super::permission_prompts::listen(&world.rig.state, &pm);
            pm
        },
        |d| Arc::clone(d.permissions()),
    );
    let chat = super::super::inbound::resolve_session(&world.db, USER, "telegram", "42")
        .await
        .unwrap();
    // The reply's session lookup reads this table: hold it there.
    let mut held = world.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE kv_store IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let (state, channel) = (Arc::clone(&world.rig.state), world.rig.channel.clone());
    let replying = tokio::spawn(route(
        state,
        channel,
        Inbound {
            chat: "42".into(),
            user: USER.into(),
            text: "yes".into(),
            message_id: None,
            in_reply_to: Some("31337".into()),
            attachments: Vec::new(),
        },
    ));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!replying.is_finished());
    let request = pm
        .request_approval(ApprovalRequest {
            user_id: USER.into(),
            agent_id: "agent-807".into(),
            tool_id: "shell".into(),
            action: "execute".into(),
            tool_name: Some("shell".into()),
            args: json!({ "command": "echo later" }),
            session_id: Some(chat),
            ..ApprovalRequest::default()
        })
        .await
        .unwrap();
    assert!(world.telegram_got("echo later").await.is_some());
    held.rollback().await.unwrap();
    replying.await.unwrap();
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM permission_requests WHERE id::text = $1")
            .bind(&request)
            .fetch_one(&world.db)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    pm.deny(&request, USER, None).await.unwrap();
    super::super::permission_prompts::forget_all();
    world.stop();
}
