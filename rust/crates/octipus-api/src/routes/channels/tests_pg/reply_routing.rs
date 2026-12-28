//! Where a channel message goes with Companion on: which conversation takes
//! it, where its approvals are asked, and where the answer comes back.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::super::inbound::{Inbound, route};
use super::super::registry::{self, Channel, Outbound};
use super::{Rig, USER, common, rig, seed};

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
        let (pg, _, db) = common::start_pg().await;
        seed(&db).await;
        sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"channels\"]', 'json', 'test')")
            .execute(&db)
            .await
            .unwrap();
        let rig = rig(&db).await;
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
