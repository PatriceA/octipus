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
/// is left out, and the chat says so once until it has been back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // the turns of one conversation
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
    usage(&app, json!({"skillId": "everywhere", "mode": "always"})).await;
    exec(
        &pool,
        &format!("DELETE FROM skill_selections WHERE skill_id = 'everywhere' AND scope = '{CHAT}'"),
    )
    .await;
    let told = async || -> Vec<String> {
        sqlx::query_scalar(
            "SELECT content FROM messages WHERE role = 'system' AND metadata->>'missingSkill' = 'here'",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    for message in ["GONE-RUN", "AGAIN-RUN"] {
        let (status, body) = chat(&app, message).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let gone = asked(&fake, message);
        assert!(
            gone.contains("TEXT-ALWAYS") && !gone.contains("TEXT-SESSION"),
            "{gone}"
        );
    }
    let said = told().await;
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0]
            .starts_with("The skill \"here\" is switched on for this chat but is not available."),
        "{said:?}"
    );
    exec(
        &pool,
        &format!("INSERT INTO skills (id, name, description, content, user_id) VALUES ('here', 'Here', 'd', 'TEXT-SESSION', '{ALICE}')"),
    )
    .await;
    chat(&app, "BACK-RUN").await;
    assert!(asked(&fake, "BACK-RUN").contains("TEXT-SESSION"));
    exec(&pool, "DELETE FROM skills WHERE id = 'here'").await;
    chat(&app, "ONCE-MORE-RUN").await;
    assert_eq!(told().await.len(), 2);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A mounted skill whose folder is gone: its user gets one notification,
/// whichever chat runs without it, and each chat one line. Both come again
/// when it is gone the next time, also if no agent ran in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_mounted_skill_is_told_once_until_it_has_been_back() {
    const ID: &str = "external:agents-user:careful:SKILL";
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "UPDATE users SET is_admin = true WHERE id = '{ALICE}';
             UPDATE kv_store SET value = replace(value::text, '\"isAdmin\":false', '\"isAdmin\":true');"
        ),
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join(".agents/skills/careful");
    let mount = || {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("SKILL.md"),
            "---\nname: Careful\ndescription: d\n---\nTEXT-MOUNTED\n",
        )
        .unwrap();
    };
    let start = || {
        let mut env = env();
        env.insert("HOME".into(), home.path().to_str().unwrap().into());
        router(Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_native(Native::new(pool.clone(), env)),
        ))
    };
    let reload = async |app: &Router| {
        let (status, said) = request(app, "POST", "/api/skills/reload-mounted", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{said}");
    };
    // The notifications, the lines of the first chat and those of all chats.
    let told = async || -> (i64, i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM notifications WHERE type = 'skill_unavailable' AND user_id::text = $1 AND metadata->>'skillId' = $2),
                    count(*) FILTER (WHERE session_id::text = $3), count(*) FROM messages WHERE metadata->>'missingSkill' = $2",
        )
        .bind(ALICE)
        .bind(ID)
        .bind(CHAT)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    mount();
    let mut app = start();
    usage(&app, json!({"skillId": ID, "mode": "always"})).await;
    chat(&app, "THERE-RUN").await;
    assert!(asked(&fake, "THERE-RUN").contains("TEXT-MOUNTED"));
    assert_eq!(told().await, (0, 0, 0));

    std::fs::remove_dir_all(&folder).unwrap();
    reload(&app).await;
    for message in ["FIRST-RUN", "SECOND-RUN"] {
        let (status, body) = chat(&app, message).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!asked(&fake, message).contains("TEXT-MOUNTED"));
    }
    assert_eq!(told().await, (1, 1, 1));
    let (status, body) = new_chat(&app, json!({"message": "OTHER-RUN"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(told().await, (1, 1, 2));

    // Back and gone again, by a reload and by a restart; nobody used it.
    for (n, restart) in [(2, false), (3, true)] {
        mount();
        if restart {
            app = start();
            request(&app, "GET", "/api/skills", Value::Null).await;
        } else {
            reload(&app).await;
        }
        std::fs::remove_dir_all(&folder).unwrap();
        reload(&app).await;
        chat(&app, &format!("GONE-RUN-{n}")).await;
        assert_eq!(told().await, (n, n, n + 1), "restart: {restart}");
    }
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

/// Who loses a skill of an organization, by any of the ways, loses the
/// choices of it and is told once, by name. Who keeps it keeps them. Who lost
/// it long ago, as Eve, hears nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_loses_a_skill_loses_its_choices_and_is_told_once() {
    const BOB: &str = "22222222-2222-4222-8222-222222222222";
    const DAN: &str = "22222222-2222-4222-8222-222222222223";
    const EVE: &str = "22222222-2222-4222-8222-222222222224";
    const ORG: &str = "33333333-0000-4000-8000-000000000001";
    const OTHER_ORG: &str = "33333333-0000-4000-8000-000000000002";
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        &format!(
            "UPDATE users SET is_admin = true WHERE id = '{ALICE}';
             UPDATE kv_store SET value = replace(value::text, '\"isAdmin\":false', '\"isAdmin\":true');
             INSERT INTO users (id, username) VALUES ('{BOB}', 'bob'), ('{DAN}', 'dan'), ('{EVE}', 'eve');
             INSERT INTO organizations (id, name, slug) VALUES ('{ORG}', 'Org', 'org'), ('{OTHER_ORG}', 'Other', 'other');
             INSERT INTO org_members (org_id, user_id, role) VALUES
               ('{ORG}', '{BOB}', 'member'), ('{ORG}', '{DAN}', 'member'), ('{OTHER_ORG}', '{DAN}', 'member');
             INSERT INTO skills (id, name, description, user_id, org_id)
               SELECT id, initcap(id), 'd', '{ALICE}', '{ORG}' FROM unnest(ARRAY['unshared', 'moved', 'left', 'deleted']) id;
             INSERT INTO skill_selections (user_id, skill_id, mode)
               SELECT u, s, 'always' FROM unnest(ARRAY['{ALICE}', '{BOB}', '{DAN}']) u, unnest(ARRAY['unshared', 'moved', 'left', 'deleted']) s;
             INSERT INTO skill_selections (user_id, skill_id, scope, mode) VALUES
               ('{BOB}', 'unshared', '{CHAT}', 'session'), ('{BOB}', 'moved', '{CHAT}', 'automatic'), ('{EVE}', 'unshared', '', 'always');"
        ),
    )
    .await;
    let app = router(whole(&pool));
    let ask = async |method: &str, path: String, body: Value| {
        let (status, said) = request(&app, method, &path, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {said}");
    };
    // Who still has which, and everything people were told.
    let now = async || -> (Vec<String>, Vec<String>) {
        let left = sqlx::query_scalar(
            "SELECT DISTINCT u.username || ' ' || c.skill_id FROM skill_selections c JOIN users u ON u.id::text = c.user_id ORDER BY 1",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let told = sqlx::query_scalar(
            "SELECT u.username || ': ' || n.title FROM notifications n JOIN users u ON u.id = n.user_id WHERE n.type = 'skill_unavailable' ORDER BY 1",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        (left, told)
    };
    let told = |who: &str, name: &str| {
        format!("{who}: The skill \"{name}\" is no longer available to you")
    };
    let keep = |gone: &[&str]| -> Vec<String> {
        ["alice", "bob", "dan"]
            .iter()
            .flat_map(|who| {
                ["deleted", "left", "moved", "unshared"].map(|skill| format!("{who} {skill}"))
            })
            .filter(|row| !gone.contains(&&**row))
            .collect()
    };

    ask(
        "DELETE",
        format!("/api/admin/orgs/{ORG}/skills/unshared"),
        Value::Null,
    )
    .await;
    let mut gone = vec!["bob unshared", "dan unshared"];
    let mut heard = vec![told("bob", "Unshared"), told("dan", "Unshared")];
    assert_eq!(now().await, (keep(&gone), heard.clone()));

    // Dan is in the organization it goes to as well.
    ask(
        "POST",
        format!("/api/admin/orgs/{OTHER_ORG}/skills"),
        json!({"skillId": "moved"}),
    )
    .await;
    gone.push("bob moved");
    heard.push(told("bob", "Moved"));
    heard.sort();
    assert_eq!(now().await, (keep(&gone), heard.clone()));

    ask(
        "DELETE",
        format!("/api/admin/orgs/{ORG}/members/{DAN}"),
        Value::Null,
    )
    .await;
    gone.extend(["dan left", "dan deleted"]);
    heard.extend([told("dan", "Left"), told("dan", "Deleted")]);
    heard.sort();
    assert_eq!(now().await, (keep(&gone), heard.clone()));

    // Who deletes it knows.
    ask("DELETE", "/api/skills/deleted".into(), Value::Null).await;
    gone.extend(["alice deleted", "bob deleted"]);
    heard.push(told("bob", "Deleted"));
    heard.sort();
    assert_eq!(now().await, (keep(&gone), heard));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// What others read has none of the asker's own choices, in a room as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_room_does_not_get_the_selected_skills_of_who_asks() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skills (id, name, description, content, user_id) VALUES
               ('everywhere', 'Everywhere', 'd', 'TEXT-ALWAYS', '{ALICE}');
             INSERT INTO skill_selections (user_id, skill_id, mode) VALUES
               ('{ALICE}', 'everywhere', 'always'), ('{ALICE}', 'gone', 'always');"
        ),
    )
    .await;
    let app = router(whole(&pool));
    let (status, space) = request(&app, "POST", "/api/spaces", json!({"name": "Team"})).await;
    assert_eq!(status, StatusCode::CREATED, "{space}");
    let rooms = format!("/api/spaces/{}/rooms", space["id"].as_str().unwrap());
    let (_, list) = request(&app, "GET", &rooms, Value::Null).await;
    let room = list["rooms"][0]["id"].as_str().unwrap();
    let body = json!({"content": "ROOM-RUN", "addressed": true});
    let (status, posted) = request(&app, "POST", &format!("{rooms}/{room}/messages"), body).await;
    assert_eq!(status, StatusCode::CREATED, "{posted}");
    sent(&fake, "ROOM-RUN").await;
    let prompt = json!(*fake.chats.lock().unwrap()).to_string();
    assert!(
        !prompt.contains(HEADING) && !prompt.contains("TEXT-ALWAYS"),
        "{prompt}"
    );
    // Nor does the room hear that one of them is missing.
    let said: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE metadata ? 'missingSkill'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(said, 0);
    let (status, body) = new_chat(&app, json!({"message": "OWN-RUN", "sessionId": CHAT})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(asked(&fake, "OWN-RUN").contains("TEXT-ALWAYS"));
    drop(fake);
    pool.close().await;
    drop(pg);
}
