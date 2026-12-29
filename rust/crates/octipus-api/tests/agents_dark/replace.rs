//! Edit and resend: a `chat.send` with `replaces` over the gateway socket.
use super::chat_qa::{FakeProvider, GatewaySocket, gateway_frame, model_row, sent_text, setting};
use super::*;
use futures_util::SinkExt;
use tokio_tungstenite::tungstenite::Message;

/// The app behind a real socket, with Alice signed in and in `session`.
pub(super) struct Chat {
    pub(super) app: Router,
    pub(super) session: String,
    ws: GatewaySocket,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Chat {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Chat {
    pub(super) async fn open(pool: &PgPool) -> Self {
        Self::open_with(pool, Env::default()).await
    }

    pub(super) async fn open_with(pool: &PgPool, env: Env) -> Self {
        let app = app_with(pool, &["agents", "chat", "gateway", "sessions"], env);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = app
            .clone()
            .into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
            .await
            .unwrap();
        let mut chat = Self {
            app,
            session: CHAT.to_owned(),
            ws,
            server,
        };
        chat.frame(json!({"type": "auth", "method": "session_token", "credentials": {"token": "alice"}, "clientType": "webchat"})).await;
        gateway_frame(&mut chat.ws, |v| v["type"] == "auth_ok").await;
        chat.frame(json!({"type": "subscribe", "patterns": ["*"]}))
            .await;
        chat
    }

    pub(super) async fn frame(&mut self, frame: Value) {
        self.ws
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    /// Stops the conversation and returns what the server says it stopped.
    pub(super) async fn stop(&mut self) -> Value {
        self.frame(json!({"type": "session.stop", "sessionId": self.session}))
            .await;
        gateway_frame(&mut self.ws, |v| v["event"]["type"] == "session.stopped").await["event"]
            ["payload"]
            .clone()
    }

    /// The server's answer to a `chat.queue.*` or `chat.steer.restart` frame.
    pub(super) async fn queue_result(&mut self) -> Value {
        gateway_frame(&mut self.ws, |v| v["type"] == "chat.queue.result").await
    }

    /// The next frame this test looks at: a delivery or a `chat.*` event of
    /// the turn, as `(kind, payload)`.
    pub(super) async fn next(&mut self) -> (String, Value) {
        let f = gateway_frame(&mut self.ws, |v| {
            v["type"] == "chat.delivery"
                || ["chat.rewound", "chat.sent", "chat.response"]
                    .iter()
                    .any(|k| v["event"]["type"] == *k)
        })
        .await;
        if f["type"] == "chat.delivery" {
            return ("chat.delivery".into(), f);
        }
        assert_eq!(f["event"]["sessionId"], self.session, "{f}");
        let kind = f["event"]["type"].as_str().unwrap().to_owned();
        (kind, f["event"]["payload"].clone())
    }

    /// Sends `text` (with `more`) and returns its stored row's id and its
    /// answer, once the turn is over.
    pub(super) async fn say(&mut self, text: &str, more: Value) -> (String, String) {
        let mut send = json!({"type": "chat.send", "sessionId": self.session, "content": text, "turnId": text});
        send.as_object_mut()
            .unwrap()
            .extend(more.as_object().cloned().unwrap_or_default());
        self.frame(send).await;
        let mut id = String::new();
        loop {
            let (kind, p) = self.next().await;
            if kind == "chat.sent" && p["turnId"] == text {
                p["messageId"].as_str().unwrap().clone_into(&mut id);
            }
            if kind == "chat.response" && p["turnId"] == text {
                return (id, p["response"]["response"].as_str().unwrap().to_owned());
            }
        }
    }

    /// The chat as a reload shows it: each message's role and content.
    pub(super) async fn shown(&self) -> Vec<(String, String)> {
        let uri = format!("/api/sessions/{}/messages", self.session);
        let (status, body) = call(&self.app, "GET", &uri, Some("alice")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = |v: &Value| v.as_str().unwrap().to_owned();
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (text(&m["role"]), text(&m["content"])))
            .collect()
    }
}

/// What the model was sent for the message `text`.
pub(super) fn asked(fake: &FakeProvider, text: &str) -> String {
    let calls = fake.calls();
    let call = calls
        .iter()
        .rev()
        .find(|c| {
            c["messages"]
                .as_array()
                .unwrap()
                .last()
                .is_some_and(|m| m["role"] == "user" && m["content"].to_string().contains(text))
        })
        .unwrap_or_else(|| panic!("no call for {text}"));
    sent_text(call)
}

async fn context(pool: &PgPool) -> Value {
    let text: String = sqlx::query_scalar(
        "SELECT (coalesce(context, '{}'::jsonb) || jsonb_build_object('native', native_conversation))::text
           FROM sessions WHERE id = $1::uuid",
    )
    .bind(CHAT)
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one conversation, edited twice
async fn an_edited_message_takes_the_place_of_what_followed_it() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    let mut chat = Chat::open(&pool).await;

    let (first, first_reply) = chat.say("alpha-question", json!({})).await;
    let (second, second_reply) = chat.say("bravo-question", json!({})).await;
    chat.say("charlie-question", json!({})).await;
    assert!(asked(&fake, "charlie-question").contains("bravo-question"));
    let generation = context(&pool).await["conversationGeneration"].clone();

    // The frames come in this order: accepted, the old part gone, the new row.
    let edit = "delta-question";
    chat.frame(json!({"type": "chat.send", "sessionId": CHAT, "content": edit, "turnId": edit, "replaces": second})).await;
    let (kind, delivery) = chat.next().await;
    assert_eq!(kind, "chat.delivery");
    assert_eq!(
        delivery,
        json!({"type": "chat.delivery", "sessionId": CHAT, "mode": "restart", "outcome": "queued", "ahead": 0, "turnId": edit})
    );
    let (kind, rewound) = chat.next().await;
    assert_eq!(kind, "chat.rewound");
    assert_eq!(rewound, json!({"messageId": second, "turnId": edit}));
    let (kind, sent) = chat.next().await;
    assert_eq!(
        (kind.as_str(), &sent["turnId"]),
        ("chat.sent", &json!(edit))
    );
    let (kind, answer) = chat.next().await;
    assert_eq!(kind, "chat.response");
    let edited_reply = answer["response"]["response"].as_str().unwrap().to_owned();

    // The model saw the part before the edited message, and only that.
    let prompt = asked(&fake, edit);
    assert!(
        prompt.contains("alpha-question")
            && prompt.contains(first_reply.split('\n').next().unwrap()),
        "{prompt}"
    );
    for gone in [
        "bravo-question",
        "charlie-question",
        second_reply.split('\n').next().unwrap(),
    ] {
        assert!(!prompt.contains(gone), "{gone} in {prompt}");
    }
    let row = |role: &str, text: &str| (role.to_owned(), text.to_owned());
    assert_eq!(
        chat.shown().await,
        [
            row("user", "alpha-question"),
            row("assistant", &first_reply),
            row("user", edit),
            row("assistant", &edited_reply),
        ]
    );
    // Hidden, not deleted, and still the same conversation.
    let hidden: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE session_id = $1::uuid AND metadata ? 'replacedAt'
            AND metadata->>'visibility' = 'internal'",
    )
    .bind(CHAT)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(hidden, 4);
    let now = context(&pool).await;
    assert_eq!(now["conversationGeneration"], generation);
    let kept: Vec<&str> = now["native"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["sourceMessageId"].as_str().unwrap())
        .collect();
    assert_eq!(kept, [first.as_str(), sent["messageId"].as_str().unwrap()]);

    // The turn after it goes on from the edit, and the first message can be
    // edited too: nothing is left before it.
    chat.say("echo-question", json!({})).await;
    let prompt = asked(&fake, "echo-question");
    assert!(
        prompt.contains(edit) && !prompt.contains("bravo-question"),
        "{prompt}"
    );
    assert_eq!(prompt.matches("alpha-question").count(), 1, "{prompt}");
    let (_, reply) = chat
        .say("foxtrot-question", json!({"replaces": first}))
        .await;
    let prompt = asked(&fake, "foxtrot-question");
    for gone in ["alpha-question", edit, "echo-question"] {
        assert!(!prompt.contains(gone), "{gone} in {prompt}");
    }
    assert_eq!(
        chat.shown().await,
        [row("user", "foxtrot-question"), row("assistant", &reply)]
    );
}

#[tokio::test]
async fn a_message_that_cannot_be_replaced_is_refused_and_changes_nothing() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    let mut chat = Chat::open(&pool).await;
    let (old, _) = chat.say("alpha-question", json!({})).await;
    chat.say("/clear", json!({})).await;
    let (own, _) = chat.say("bravo-question", json!({})).await;
    let id = async |filter: &str| -> String {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id::text FROM messages WHERE {filter} ORDER BY created_at DESC LIMIT 1"
        )))
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    exec(&pool, &format!(
        "INSERT INTO messages (session_id, role, content) VALUES ('{SPACE_CHAT}', 'user', 'elsewhere');
         INSERT INTO messages (session_id, role, content, metadata) VALUES
           ('{CHAT}', 'user', 'woken', '{{\"trigger\": \"monitor\"}}'),
           ('{CHAT}', 'user', 'private', '{{\"visibility\": \"internal\"}}');"
    )).await;
    let answer = id(&format!("session_id = '{CHAT}' AND role = 'assistant'")).await;
    let (elsewhere, woken, private) = (
        id("content = 'elsewhere'").await,
        id("content = 'woken'").await,
        id("content = 'private'").await,
    );
    // A turn's agent is saved after its reply, and that writes `activeAgentId`
    // and `currentTopic` into the context compared below.
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM agents WHERE session_id = $1::uuid AND status <> 'running'",
        )
        .bind(CHAT)
        .fetch_one(&pool)
        .await
        .unwrap()
            < 2
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("both turns are saved");
    let before = (chat.shown().await, context(&pool).await, fake.calls().len());
    for (target, text, why) in [
        (old.as_str(), "x", "before this conversation was cleared"),
        (&answer, "x", "Only a message you wrote"),
        (&woken, "x", "Only a message you wrote"),
        (&private, "x", "no longer in this chat"),
        (&elsewhere, "x", "no longer in this chat"),
        (
            "99999999-9999-4999-8999-999999999999",
            "x",
            "no longer in this chat",
        ),
        (&own, "/status", "A command cannot take the place"),
    ] {
        chat.frame(
            json!({"type": "chat.send", "sessionId": CHAT, "content": text, "replaces": target}),
        )
        .await;
        let (kind, f) = chat.next().await;
        assert_eq!(
            (kind.as_str(), &f["outcome"]),
            ("chat.delivery", &json!("refused")),
            "{f}"
        );
        assert!(f["reason"].as_str().unwrap().contains(why), "{f}");
    }
    assert_eq!(
        (chat.shown().await, context(&pool).await, fake.calls().len()),
        before
    );
}

#[tokio::test]
async fn editing_the_message_being_answered_stops_its_turn() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    let mut chat = Chat::open(&pool).await;
    chat.say("alpha-question", json!({})).await;
    chat.frame(
        json!({"type": "chat.send", "sessionId": CHAT, "content": "bravo HANG", "turnId": "t1"}),
    )
    .await;
    assert_eq!(chat.next().await.0, "chat.delivery");
    let (kind, sent) = chat.next().await;
    assert_eq!(kind, "chat.sent");
    for _ in 0..100 {
        if fake
            .calls()
            .iter()
            .any(|c| sent_text(c).contains("bravo HANG"))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let (_, reply) = chat
        .say("charlie-question", json!({"replaces": sent["messageId"]}))
        .await;
    assert!(reply.starts_with("reply-"), "{reply}");
    assert!(!asked(&fake, "charlie-question").contains("bravo"));
    let shown: Vec<String> = chat.shown().await.into_iter().map(|m| m.1).collect();
    assert_eq!(shown.len(), 4, "{shown:?}");
    assert_eq!(
        (shown[0].as_str(), shown[2].as_str(), &shown[3]),
        ("alpha-question", "charlie-question", &reply)
    );
}

/// A summary that covers the edited message holds what is replaced; one from
/// before it still stands.
#[tokio::test]
async fn a_summary_survives_only_when_it_ends_before_the_edited_message() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    let mut chat = Chat::open(&pool).await;
    chat.say("alpha-question", json!({})).await;
    let (second, _) = chat.say("bravo-question", json!({})).await;
    let (third, _) = chat.say("charlie-question", json!({})).await;
    let summarize = async |through: &str| {
        // What a pass leaves, but for the native snapshot it rotates.
        sqlx::query(
            "UPDATE sessions s SET native_conversation = NULL, context = coalesce(context, '{}'::jsonb) || jsonb_build_object(
                'checkpoint', jsonb_build_object('entryId', 'e1', 'generation',
                    coalesce(context->>'conversationGeneration', context->>'clearedAt', ''),
                    'summary', 'SUMMARY-TEXT', 'through', (SELECT jsonb_build_object('id', m.id, 'createdAt', m.created_at)
                        FROM messages m WHERE m.id = $2::uuid)))
              WHERE id = $1::uuid",
        )
        .bind(CHAT)
        .bind(through)
        .execute(&pool)
        .await
        .unwrap();
    };

    summarize(&second).await;
    let (edited, _) = chat.say("delta-question", json!({"replaces": third})).await;
    let prompt = asked(&fake, "delta-question");
    assert!(prompt.contains("SUMMARY-TEXT"), "{prompt}");
    assert!(
        !prompt.contains("alpha-question") && !prompt.contains("charlie-question"),
        "{prompt}"
    );

    summarize(&edited).await;
    chat.say("echo-question", json!({"replaces": second})).await;
    let prompt = asked(&fake, "echo-question");
    assert!(!prompt.contains("SUMMARY-TEXT"), "{prompt}");
    assert!(
        prompt.contains("alpha-question") && !prompt.contains("bravo-question"),
        "{prompt}"
    );
}

/// Files sent over the gateway reach the model, and stay with an edited
/// message without being classified again.
#[tokio::test]
async fn files_come_with_a_gateway_message_and_its_edit() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("notes.txt"), "attached-content-5521").unwrap();
    std::fs::write(files.join("new.txt"), "attached-content-7788").unwrap();
    let path = root.path().to_string_lossy();
    setting(&pool, "workspace.rootPath", &path, "string").await;
    setting(&pool, "modules.enabled", r#"["protection"]"#, "json").await;
    let mut chat = Chat::open(&pool).await;

    let (first, _) = chat
        .say(
            "alpha-question",
            json!({"fileRefs": [{"path": "notes.txt", "protectionLevel": 2}]}),
        )
        .await;
    assert!(asked(&fake, "alpha-question").contains("attached-content-5521"));
    let (second, _) = chat
        .say(
            "bravo-question",
            json!({"replaces": first, "fileRefs": [{"path": "notes.txt"}]}),
        )
        .await;
    assert!(asked(&fake, "bravo-question").contains("attached-content-5521"));
    let stored: String = sqlx::query_scalar(
        "SELECT metadata->'attachments'->0->>'path' FROM messages WHERE id = $1::uuid",
    )
    .bind(&second)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, "notes.txt");
    // Another file still has to be classified.
    let calls = fake.calls().len();
    let (_, refused) = chat
        .say(
            "charlie-question",
            json!({"replaces": second, "fileRefs": [{"path": "new.txt"}]}),
        )
        .await;
    assert!(refused.contains("have not been classified"), "{refused}");
    assert_eq!(fake.calls().len(), calls);
}

/// A `claude` that keeps what it was started with. Its input stays open for
/// guidance, so it reads the one line of the prompt.
const CLAUDE: &str = r#"#!/bin/sh
dir=$(dirname "$0")
n=$(ls "$dir" | grep -c '^run-')
{ printf '%s\n' "$@"; head -n 1; } > "$dir/run-$n"
echo '{"type":"system","subtype":"init","session_id":"11111111-1111-4111-8111-111111111111"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done"}'
"#;

/// A CLI keeps its own conversation, which cannot be cut: after an edit it
/// starts a new one, told what is left of this one.
#[tokio::test]
async fn a_cli_model_starts_a_new_conversation_after_an_edit() {
    use std::os::unix::fs::PermissionsExt;
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let bin = tempfile::tempdir().unwrap();
    let claude = bin.path().join("claude");
    std::fs::write(&claude, CLAUDE).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let binary = claude.to_string_lossy();
    setting(&pool, "cliModels.claudeCode.binaryPath", &binary, "string").await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_string_lossy();
    setting(&pool, "workspace.rootPath", &path, "string").await;
    exec(
        &pool,
        "INSERT INTO model_config (name, provider, model_id, is_enabled, is_default, supports_tools)
         VALUES ('claude-cli', 'cli', 'cli/claude', true, true, true)",
    )
    .await;
    let mut chat = Chat::open(&pool).await;
    chat.say("alpha-question", json!({})).await;
    let (second, _) = chat.say("bravo-question", json!({})).await;
    chat.say("charlie-question", json!({"replaces": second}))
        .await;
    let run = |n: usize| std::fs::read_to_string(bin.path().join(format!("run-{n}"))).unwrap();
    assert!(run(1).contains("--resume"), "{}", run(1));
    let edited = run(2);
    assert!(!edited.contains("--resume"), "{edited}");
    assert!(
        edited.contains("alpha-question") && edited.contains("charlie-question"),
        "{edited}"
    );
    assert!(!edited.contains("bravo-question"), "{edited}");
}
