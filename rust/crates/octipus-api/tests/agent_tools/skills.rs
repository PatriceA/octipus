//! The skills an agent gets: those the user switched on, in full.
use super::project_folder::{FakeClaude, Folders};
use super::workspace_project::{asked, new_chat, whole};
use super::*;

const NEW: &str = "cccccccc-0000-4000-8000-0000000000aa";
const HEADING: &str = "# User-selected skills";

async fn usage(app: &Router, change: Value) {
    let (status, body) = request(app, "PATCH", "/api/skills/usage", change).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The first request that contains `marker`, once it was made.
async fn sent(fake: &Fake, marker: &str) {
    for _ in 0..200 {
        if json!(*fake.chats.lock().unwrap())
            .to_string()
            .contains(marker)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no request with {marker}");
}

/// "Always" reaches every agent of every chat, "this session" those of one,
/// and "automatic" in a chat switches the default off there. One that is gone
/// stops the turn with its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agents_of_a_conversation_get_the_skills_switched_on_for_it() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "content": "CHILD-DONE"}),
        json!({"when": "SPAWN-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD look"})),
        ]}),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    role_tools(&pool, "coding", &json!(["filesystem"])).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skills (id, name, description, content, user_id) VALUES
               ('everywhere', 'Everywhere', 'd', 'TEXT-ALWAYS <!-- module:none -->', '{ALICE}'),
               ('here', 'Here', 'd', 'TEXT-SESSION', '{ALICE}'),
               ('unused', 'Unused', 'd', 'TEXT-UNUSED', '{ALICE}');"
        ),
    )
    .await;
    let app = router(whole(&pool));
    usage(&app, json!({"skillId": "everywhere", "mode": "always"})).await;
    usage(
        &app,
        json!({"skillId": "here", "mode": "session", "sessionId": CHAT}),
    )
    .await;

    let (status, body) = chat(&app, "SPAWN-RUN delegate it").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    settled_child(&pool, "coding").await;
    let (_, body) = request(
        &app,
        "POST",
        "/api/agents",
        json!({"sessionId": CHAT, "model": "chat-model", "message": "WORKER-RUN", "systemPrompt": "You work."}),
    )
    .await;
    assert!(body["id"].is_string(), "{body}");
    sent(&fake, "WORKER-RUN").await;
    for who in ["SPAWN-RUN", "MARK-CHILD", "WORKER-RUN"] {
        let prompt = asked(&fake, who);
        assert_eq!(prompt.matches(HEADING).count(), 1, "{who}: {prompt}");
        for text in ["TEXT-ALWAYS <!-- module:none -->", "TEXT-SESSION"] {
            assert!(prompt.contains(text), "{who}: {prompt}");
        }
        assert!(!prompt.contains("TEXT-UNUSED"), "{who}: {prompt}");
    }

    let (status, body) = new_chat(&app, json!({"message": "FRESH-RUN"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let fresh = asked(&fake, "FRESH-RUN");
    assert!(
        fresh.contains("TEXT-ALWAYS") && !fresh.contains("TEXT-SESSION"),
        "{fresh}"
    );
    usage(
        &app,
        json!({"skillId": "everywhere", "mode": "automatic", "sessionId": CHAT}),
    )
    .await;
    chat(&app, "OFF-RUN").await;
    let off = asked(&fake, "OFF-RUN");
    assert!(
        off.contains("TEXT-SESSION") && !off.contains("TEXT-ALWAYS"),
        "{off}"
    );

    exec(&pool, "DELETE FROM skills WHERE id = 'here'").await;
    let (_, body) = chat(&app, "GONE-RUN").await;
    assert!(
        body.to_string().contains("\\\"here\\\" is not available"),
        "{body}"
    );
    assert!(
        !json!(*fake.chats.lock().unwrap())
            .to_string()
            .contains("GONE-RUN")
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A vendor CLI gets them on its command line; what others read has none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vendor_cli_gets_selected_skills_and_a_room_does_not() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skills (id, name, description, content, user_id) VALUES ('everywhere', 'Everywhere', 'd', 'TEXT-ALWAYS', '{ALICE}');
             INSERT INTO skill_selections (user_id, skill_id, mode) VALUES ('{ALICE}', 'everywhere', 'always');
             INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('{NEW}', 'shared', 'Team', 'team', 'team');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{NEW}', '{ALICE}', 'editor');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind) VALUES ('{NEW}', '{ALICE}', '{NEW}', 'webchat', 'n', 'chat');"
        ),
    )
    .await;
    let app = router(whole(&pool));
    new_chat(&app, json!({"message": "SPACE-RUN", "sessionId": NEW})).await;
    let shared = json!(*fake.chats.lock().unwrap()).to_string();
    assert!(!shared.contains("TEXT-ALWAYS"), "{shared}");
    let claude = FakeClaude::new(&pool).await;
    exec(
        &pool,
        "UPDATE model_config SET provider = 'cli', model_id = 'cli/claude', endpoint = NULL WHERE name = 'chat-model'",
    )
    .await;
    // The row of the model is kept for a while.
    let app = router(whole(&pool));
    let (status, body) = chat(&app, "one").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        claude.started()[0].contains("TEXT-ALWAYS"),
        "{:?}",
        claude.started()
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}
