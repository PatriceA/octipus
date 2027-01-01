//! `POST /api/sessions/{id}/branch`: a new chat from a message of another.
use super::chat_qa::{FakeProvider, model_row};
use super::replace::{Chat, asked};
use super::*;

async fn branch(app: &Router, session: &str, message: &str, user: &str) -> (StatusCode, Value) {
    let uri = format!("/api/sessions/{session}/branch");
    send(app, "POST", &uri, user, json!({ "messageId": message })).await
}

/// The stored session, with its protection columns.
async fn stored(pool: &PgPool, id: &str) -> Value {
    let row: String = sqlx::query_scalar(
        "SELECT (to_jsonb(s) - 'updated_at')::text FROM sessions s WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&row).unwrap()
}

/// `(id, session_id)` rows of the message with this content.
async fn message(pool: &PgPool, session: &str, content: &str) -> String {
    sqlx::query_scalar("SELECT id::text FROM messages WHERE session_id = $1::uuid AND content = $2")
        .bind(session)
        .bind(content)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one conversation, branched twice
async fn a_branch_goes_on_from_its_message_and_leaves_the_original_alone() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    model_row(&pool, &fake, "other-model", "cloud", false).await;
    let mut chat = Chat::open(&pool).await;
    // A cleared part is in no branch, and gives the chat a generation.
    chat.say("cleared-question", json!({})).await;
    chat.say("/clear", json!({})).await;
    chat.say("/model other-model", json!({})).await;
    let (_, first_reply) = chat.say("alpha-question", json!({})).await;
    chat.say("bravo-question", json!({})).await;
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET title = 'Trip', protection_level = 3, flow_label = '{{\"private\": \"mail\"}}',
                    context = context || '{{\"projectPath\": \"/srv/p\", \"cliSessions\": {{\"x\": 1}}, \"activeCommand\": \"y\"}}'
              WHERE id = '{CHAT}'"
        ),
    )
    .await;
    let before = (stored(&pool, CHAT).await, chat.shown().await);

    let answer = message(&pool, CHAT, &first_reply).await;
    let (status, new) = branch(&chat.app, CHAT, &answer, "alice").await;
    assert_eq!(status, StatusCode::OK, "{new}");
    assert_eq!(new["title"], "Trip (branch)");
    assert_eq!(new["workspaceId"], WS_A);
    assert_eq!(new["status"], "active");
    let id = new["id"].as_str().unwrap().to_owned();
    let row = stored(&pool, &id).await;
    // What guards the content comes with it; what belongs to runs does not.
    assert_eq!(row["protection_level"], 3);
    assert_eq!(row["flow_label"], json!({"private": "mail"}));
    assert_eq!(
        row["context"],
        json!({"projectPath": "/srv/p", "modelChoice": "other-model",
            "modelLane": {"generation": "", "lane": "everyday"}})
    );
    // The project was only to be copied: it does not exist here.
    for session in [CHAT, &id] {
        exec(&pool, &format!("UPDATE sessions SET context = context - 'projectPath', protection_level = NULL, flow_label = NULL WHERE id = '{session}'")).await;
    }

    let row = |role: &str, text: &str| (role.to_owned(), text.to_owned());
    let copied = [
        row("user", "alpha-question"),
        row("assistant", &first_reply),
    ];
    chat.session.clone_from(&id);
    assert!(
        chat.shown().await.ends_with(&copied),
        "{:?}",
        chat.shown().await
    );
    let (_, reply) = chat.say("charlie-question", json!({})).await;
    let prompt = asked(&fake, "charlie-question");
    assert_eq!(prompt.matches("alpha-question").count(), 1, "{prompt}");
    assert!(
        prompt.contains(first_reply.split('\n').next().unwrap()),
        "{prompt}"
    );
    for gone in ["bravo-question", "cleared-question"] {
        assert!(!prompt.contains(gone), "{gone} in {prompt}");
    }
    let model = |text: &str| {
        fake.calls()
            .iter()
            .rev()
            .find(|c| c["messages"].to_string().contains(text))
            .map(|c| c["model"].clone())
    };
    assert_eq!(model("charlie-question"), model("bravo-question"));

    // The original has not changed, and goes on without the branch.
    chat.session = CHAT.to_owned();
    assert_eq!(chat.shown().await, before.1);
    let mut original = stored(&pool, CHAT).await;
    let mut unchanged = before.0;
    for v in [&mut original, &mut unchanged] {
        let v = v.as_object_mut().unwrap();
        for key in ["protection_level", "flow_label", "context"] {
            v.remove(key);
        }
    }
    assert_eq!(original, unchanged);
    chat.say("delta-question", json!({})).await;
    let prompt = asked(&fake, "delta-question");
    assert!(prompt.contains("bravo-question"), "{prompt}");
    assert!(!prompt.contains("charlie-question"), "{prompt}");

    // A branch of the branch, from its last message; its messages are its own.
    let (status, second) =
        branch(&chat.app, &id, &message(&pool, &id, &reply).await, "alice").await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["title"], "Trip (branch)");
    second["id"].as_str().unwrap().clone_into(&mut chat.session);
    chat.say("echo-question", json!({})).await;
    let prompt = asked(&fake, "echo-question");
    for once in ["alpha-question", "charlie-question"] {
        assert_eq!(prompt.matches(once).count(), 1, "{once} in {prompt}");
    }
}

#[tokio::test]
async fn a_chat_stays_on_its_first_model_until_the_user_changes_it() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "talk-model", "cloud", true).await;
    model_row(&pool, &fake, "code-model", "cloud", false).await;
    let bind = async |model: &str, roles: &str| {
        exec(
            &pool,
            &format!("UPDATE model_config SET topic_roles = '{roles}' WHERE name = '{model}'"),
        )
        .await;
    };
    bind("talk-model", r#"{"everyday": "primary"}"#).await;
    bind("code-model", r#"{"build": "primary"}"#).await;
    let used = |text: &str| {
        let calls = fake.calls();
        let call = calls.iter().rev().find(|c| {
            let messages = c["messages"].as_array().unwrap();
            messages.last().unwrap().to_string().contains(text)
        });
        call.unwrap()["model"].as_str().unwrap().to_owned()
    };
    let mut chat = Chat::open(&pool).await;
    let (_, reply) = chat.say("good morning", json!({})).await;
    let talk = used("good morning");
    // A coding message would go to the other model in a new chat.
    chat.say("fix src/alpha.rs", json!({})).await;
    assert_eq!(used("src/alpha.rs"), talk);

    // So does a branch.
    let from = message(&pool, CHAT, &reply).await;
    let (status, new) = branch(&chat.app, CHAT, &from, "alice").await;
    assert_eq!(status, StatusCode::OK, "{new}");
    new["id"].as_str().unwrap().clone_into(&mut chat.session);
    chat.say("fix src/bravo.rs", json!({})).await;
    assert_eq!(used("src/bravo.rs"), talk);
    chat.session = CHAT.to_owned();

    // The user's own changes apply at once.
    chat.say("/model code-model", json!({})).await;
    chat.say("fix src/charlie.rs", json!({})).await;
    let code = used("src/charlie.rs");
    assert_ne!(code, talk);
    // Also after a restart, and in a branch made then.
    chat = Chat::open(&pool).await;
    chat.say("fix src/restart.rs", json!({})).await;
    assert_eq!(used("src/restart.rs"), code);
    let (_, new) = branch(&chat.app, CHAT, &from, "alice").await;
    new["id"].as_str().unwrap().clone_into(&mut chat.session);
    chat.say("good night", json!({})).await;
    assert_eq!(used("good night"), code);
    chat.session = CHAT.to_owned();
    chat.say("/model clear", json!({})).await;
    chat.say("fix src/delta.rs", json!({})).await;
    assert_eq!(used("src/delta.rs"), talk);
    chat.say("/clear", json!({})).await;
    chat.say("fix src/echo.rs", json!({})).await;
    assert_eq!(used("src/echo.rs"), code, "a new conversation");
    chat.say("good evening", json!({})).await;
    assert_eq!(used("good evening"), code);
    bind("code-model", "{}").await;
    bind(
        "talk-model",
        r#"{"everyday": "primary", "build": "primary"}"#,
    )
    .await;
    chat.say("fix src/foxtrot.rs", json!({})).await;
    assert_eq!(used("src/foxtrot.rs"), talk, "the lane was bound anew");
}

#[tokio::test]
async fn a_branch_keeps_a_summary_of_its_own_part_only() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    let mut chat = Chat::open(&pool).await;
    let (first, _) = chat.say("alpha-question", json!({})).await;
    let (_, reply) = chat.say("bravo-question", json!({})).await;
    chat.say("charlie-question", json!({})).await;
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET native_conversation = NULL, context = coalesce(context, '{{}}'::jsonb) || jsonb_build_object(
                'checkpoint', jsonb_build_object('entryId', 'e1', 'generation',
                    coalesce(context->>'conversationGeneration', context->>'clearedAt', ''),
                    'summary', 'SUMMARY-TEXT', 'through', (SELECT jsonb_build_object('id', m.id, 'createdAt', m.created_at)
                        FROM messages m WHERE m.id = '{first}')))
              WHERE id = '{CHAT}'"
        ),
    )
    .await;
    // The summary ends within the branch: it stands for the first question.
    let last = message(&pool, CHAT, &reply).await;
    let (status, new) = branch(&chat.app, CHAT, &last, "alice").await;
    assert_eq!(status, StatusCode::OK, "{new}");
    new["id"].as_str().unwrap().clone_into(&mut chat.session);
    chat.say("delta-question", json!({})).await;
    let prompt = asked(&fake, "delta-question");
    assert!(
        prompt.contains("SUMMARY-TEXT") && prompt.contains("bravo-question"),
        "{prompt}"
    );
    assert!(!prompt.contains("alpha-question"), "{prompt}");

    // It reaches past the message: the branch reads the message itself.
    exec(&pool, &format!(
        "UPDATE sessions SET context = jsonb_set(context, '{{checkpoint,through}}',
             (SELECT jsonb_build_object('id', m.id, 'createdAt', m.created_at) FROM messages m WHERE m.id = '{last}'))
          WHERE id = '{CHAT}'"
    )).await;
    let (status, new) = branch(&chat.app, CHAT, &first, "alice").await;
    assert_eq!(status, StatusCode::OK, "{new}");
    new["id"].as_str().unwrap().clone_into(&mut chat.session);
    chat.say("echo-question", json!({})).await;
    let prompt = asked(&fake, "echo-question");
    assert!(!prompt.contains("SUMMARY-TEXT"), "{prompt}");
    assert!(
        prompt.contains("alpha-question") && !prompt.contains("bravo-question"),
        "{prompt}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // the rows, then each refusal
async fn interactive_answers_come_with_a_branch_and_refusals_say_why() {
    const BLOCK: &str = "eeeeeeee-0000-4000-8000-000000000001";
    const M: &str = "dddddddd-0000-4000-8000-00000000000";
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["sessions"]);
    exec(&pool, &format!(
        "INSERT INTO inline_ui_blocks (id, session_id, run_id, title, html, scripts) VALUES
           ('{BLOCK}', '{CHAT}', 'r1', 'Loan', '<b>loan</b>', false);
         UPDATE sessions SET title = 'New Chat', context = '{{\"clearedAt\": \"2026-01-01T10:00:00.000Z\"}}' WHERE id = '{CHAT}';
         INSERT INTO messages (id, session_id, role, content, metadata, created_at) VALUES
           ('{M}0', '{CHAT}', 'user', 'old', '{{}}', '2026-01-01T09:00:00Z'),
           ('{M}1', '{CHAT}', 'user', 'loan?', '{{\"attachments\": [{{\"source\": \"user\", \"path\": \"a/n.txt\"}}]}}', '2026-01-01T11:00:00Z'),
           ('{M}2', '{CHAT}', 'assistant', '[[octi-ui:{BLOCK}|Loan]]', '{{\"skillNudge\": {{\"state\": \"offered\"}}}}', '2026-01-01T11:00:00Z'),
           ('{M}3', '{CHAT}', 'assistant', 'hidden', '{{\"visibility\": \"internal\"}}', '2026-01-01T11:00:00Z'),
           ('{M}4', '{CHAT}', 'user', '5%', '{{\"inlineUiAction\": {{\"blockId\": \"{BLOCK}\"}}}}', '2026-01-01T11:00:00Z');"
    )).await;

    let (status, new) = branch(&app, CHAT, &format!("{M}4"), "alice").await;
    assert_eq!(status, StatusCode::OK, "{new}");
    // The next turn names it, as it would have the original.
    assert_eq!(new["title"], "New Chat");
    let id = new["id"].as_str().unwrap();
    let (_, body) = call(
        &app,
        "GET",
        &format!("/api/sessions/{id}/messages"),
        Some("alice"),
    )
    .await;
    let rows = body["messages"].as_array().unwrap();
    let contents: Vec<&str> = rows
        .iter()
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(rows.len(), 3, "{contents:?}");
    assert_eq!((contents[0], contents[2]), ("loan?", "5%"));
    assert_eq!(rows[0]["metadata"]["attachments"][0]["path"], "a/n.txt");
    assert_eq!(rows[1]["metadata"], json!({}));
    let block = rows[2]["metadata"]["inlineUiAction"]["blockId"]
        .as_str()
        .unwrap();
    assert_ne!(block, BLOCK);
    assert_eq!(contents[1], format!("[[octi-ui:{block}|Loan]]"));
    let uri = format!("/api/sessions/{id}/inline-ui/{block}");
    let (status, body) = call(&app, "GET", &uri, Some("alice")).await;
    assert_eq!(
        (status, &body["block"]["html"]),
        (StatusCode::OK, &json!("<b>loan</b>"))
    );

    let count = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = count().await;
    for (message, user, status, why) in [
        (
            format!("{M}0"),
            "alice",
            StatusCode::CONFLICT,
            "before the conversation was cleared",
        ),
        (
            format!("{M}3"),
            "alice",
            StatusCode::CONFLICT,
            "no longer in the chat",
        ),
        (
            "nonsense".to_owned(),
            "alice",
            StatusCode::CONFLICT,
            "no longer in the chat",
        ),
        (format!("{M}1"), "bob", StatusCode::NOT_FOUND, "not found"),
        // An admin may read the chat, not make one of another user's.
        (format!("{M}1"), "admin", StatusCode::NOT_FOUND, "not found"),
    ] {
        let (got, body) = branch(&app, CHAT, &message, user).await;
        assert_eq!(got, status, "{message} {user}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains(why),
            "{message} {user}: {body}"
        );
    }
    exec(&pool, &format!(
        "UPDATE sessions SET context = context || '{{\"companionSupervisor\": true}}' WHERE id = '{CHAT}'"
    )).await;
    let (status, body) = branch(&app, CHAT, &format!("{M}1"), "alice").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let uri = format!("/api/sessions/{CHAT}/branch");
    let (status, _) = send(&app, "POST", &uri, "alice", json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(count().await, before);
}

#[tokio::test]
async fn restart_a_protected_companion_without_a_local_model() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "general-model", "cloud", true).await;
    model_row(&pool, &fake, "bound-model", "cloud", false).await;
    super::chat_qa::setting(&pool, "modules.enabled", r#"["protection"]"#, "json").await;
    let app = app(&pool, &["gateway", "agents", "chat", "sessions"]);
    exec(&pool, &format!(r#"
        INSERT INTO companion_settings (user_id,workspace_id,supervisor_session_id,enabled,model_name,autonomy)
          VALUES ('{ALICE}','{WS_A}','{CHAT}',true,'bound-model','coordinate');
        UPDATE sessions SET protection_level=4,pinned=true,flow_label='{{"private":"mail"}}',
          title='protected-sentinel',context='{{"companionSupervisor":{{"modelName":"bound-model"}},"cliSessions":{{"x":"protected-sentinel"}}}}'
          WHERE id='{CHAT}';
        INSERT INTO messages(session_id,role,content) VALUES ('{CHAT}','user','protected-sentinel');
    "#)).await;
    let uri = format!("/api/sessions/{CHAT}/restart");
    let say = |session: &str, message: &str| {
        send(
            &app,
            "POST",
            "/api/chat",
            "alice",
            json!({"message":message,"sessionId":session}),
        )
    };
    let (_, refused) = say(CHAT, "protected-sentinel").await;
    assert!(
        fake.calls().is_empty() && refused.to_string().contains("local model"),
        "{refused}"
    );
    let body = json!({"companion":true,"deletePrevious":false,"modelName":"general-model"});
    let (_, page) = call(
        &app,
        "GET",
        &format!("/api/sessions/{CHAT}/messages?page=true"),
        Some("alice"),
    )
    .await;
    assert_eq!(page["protectionLevel"], 4);
    for who in ["admin", "bob"] {
        assert_eq!(
            send(&app, "POST", &uri, who, body.clone()).await.0,
            StatusCode::NOT_FOUND
        );
    }
    exec(&pool,&format!("INSERT INTO companion_wakes(settings_id,session_id,status,event_seqs,lease_token,lease_until)
        SELECT id,'{CHAT}','running','[]',gen_random_uuid(),now() FROM companion_settings WHERE user_id='{ALICE}'")).await;
    assert_eq!(
        send(&app, "POST", &uri, "alice", body.clone()).await.0,
        StatusCode::CONFLICT
    );
    exec(&pool, "UPDATE companion_wakes SET status='completed'").await;
    let post = || send(&app, "POST", &uri, "alice", body.clone());
    let (a, b) = tokio::join!(post(), post());
    let (ok, stale) = if a.0 == StatusCode::OK {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(ok.0, StatusCode::OK, "{ok:?}");
    assert_eq!(stale.0, StatusCode::CONFLICT);
    let fresh = ok.1;
    assert_eq!(
        fresh["context"],
        json!({"companionSupervisor":{"modelName":"bound-model"}})
    );
    assert_eq!(fresh["pinned"], true);
    assert!(!fresh.to_string().contains("protected-sentinel"));
    assert_eq!(stored(&pool, CHAT).await["protection_level"], 4);
    let (_, previous) = say(CHAT, "do not dispatch").await;
    assert!(
        previous.to_string().contains("previous Companion") && fake.calls().is_empty(),
        "{previous}"
    );
    let current: String = sqlx::query_scalar(
        "SELECT supervisor_session_id::text FROM companion_settings WHERE user_id=$1::uuid",
    )
    .bind(ALICE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(fresh["id"], current);
    let (status, response) = say(&current, "fresh-coordination").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let prompt = asked(&fake, "fresh-coordination");
    assert!(!prompt.contains("protected-sentinel"));
    let calls = fake.calls();
    assert!(calls.iter().any(|c| c["model"] == "bound-model"
        && c.to_string().contains("companion__start_thread")
        && c.to_string().contains("You are Companion")));
}

#[tokio::test]
async fn restart_deletes_only_on_explicit_owner_choice() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["sessions"]);
    exec(
        &pool,
        &format!("UPDATE sessions SET protection_level=4 WHERE id='{CHAT}'"),
    )
    .await;
    let uri = format!("/api/sessions/{CHAT}/restart");
    let wrong = json!({"companion":true,"deletePrevious":true});
    assert_eq!(
        send(&app, "POST", &uri, "alice", wrong).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(stored(&pool, CHAT).await["protection_level"], 4);
    let (status, new) = send(
        &app,
        "POST",
        &uri,
        "alice",
        json!({"companion":false,"deletePrevious":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{new}");
    assert_eq!(new["context"], json!({}));
    assert_ne!(new["id"], CHAT);
    assert_eq!(
        call(&app, "GET", &format!("/api/sessions/{CHAT}"), Some("alice"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}
