//! A skill of one workspace is there for the conversations, agents and
//! requests of that workspace and for no others. "a" is a skill of A, "b" of
//! B, "9" applies to everything, "sys" is a shipped one and "7" is Bob's.
use super::project_folder::{FakeClaude, Folders};
use super::workspace_project::{asked, new_chat, system, whole};
use super::*;

const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS_BOB: &str = "22222222-0000-4000-8000-00000000000b";
const WS_B: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const CHAT_B: &str = "cccccccc-0000-4000-8000-00000000000b";

async fn places(pool: &PgPool) {
    exec(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{BOB}', 'bob', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS_B}', '{ALICE}', 'b', 'B', 'b', false, 'personal'),
               ('{WS_BOB}', '{BOB}', 'default', 'Default', 'default', true, 'personal'),
               ('{SPACE}', NULL, 's', 'S', 's', false, 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind) VALUES
               ('{CHAT_B}', '{ALICE}', '{WS_B}', 'webchat', 'cb', 'chat');
             INSERT INTO skills (id, name, description, content, user_id, workspace_id, is_system) VALUES
               ('skill-a', 'Lantern a', 'how a', 'TEXT-a', '{ALICE}', '{WS_A}', false),
               ('skill-b', 'Lantern b', 'how b', 'TEXT-b', '{ALICE}', '{WS_B}', false),
               ('skill-9', 'Lantern 9', 'how 9', 'TEXT-9', '{ALICE}', NULL, false),
               ('skill-7', 'Lantern 7', 'how 7', 'TEXT-7', '{BOB}', NULL, false),
               ('skill-sys', 'Lantern sys', 'how sys', 'TEXT-sys', NULL, NULL, true);"
        ),
    )
    .await;
}

/// Which of the skills `text` holds, each with `before` in front.
fn named(text: &str, before: &str) -> Vec<&'static str> {
    ["a", "b", "9", "7", "sys"]
        .into_iter()
        .filter(|key| text.contains(&format!("{before}{key}")))
        .collect()
}

async fn get(app: &Router, ws: &str, path: &str) -> (StatusCode, String) {
    let (status, body) = request_in(app, ws, "GET", path, Value::Null).await;
    (status, body.to_string())
}

async fn ok(app: &Router, ws: &str, method: &str, path: &str, body: Value) -> Value {
    let (status, body) = request_in(app, ws, method, path, body).await;
    assert!(status.is_success(), "{method} {path}: {status} {body}");
    body
}

/// The stored choices, as `skill scope mode`.
async fn choices(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT skill_id || ' ' || CASE scope WHEN '' THEN 'everywhere' ELSE scope END || ' ' || mode FROM skill_selections ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// What the calls of a turn in the chat `chat` of `ws` answered. The last
/// request has them all; an earlier turn may be in the first.
async fn answers(app: &Router, fake: &Fake, ws: &str, chat: &str) -> HashMap<String, String> {
    fake.chats.lock().unwrap().clear();
    let body = json!({"message": "TOOLS-RUN", "sessionId": chat});
    ok(app, ws, "POST", "/api/chat", body).await;
    let chats = fake.chats.lock().unwrap();
    chats
        .iter()
        .map(tool_results)
        .rfind(|r| !r.is_empty())
        .expect("the tools were called")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_skill_tools_reach_only_the_skills_of_the_conversation() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let mut calls = vec![call("list", "list_skills", &json!({}))];
    for key in ["a", "b", "9", "7", "sys"] {
        let id = format!("skill-{key}");
        calls.push(call(key, "get_skill", &json!({"skill_id": id})));
    }
    let reads = json!({"when": "TOOLS-RUN", "content": "", "tool_calls": calls});
    let mut calls = Vec::new();
    let foreign = [
        ("get_skill", json!({})),
        ("read_skill_resource", json!({"path": "."})),
        ("run_skill_script", json!({"script": "scripts/x.py"})),
        ("update_skill", json!({"content": "taken"})),
    ];
    for (name, more) in &foreign {
        for id in ["skill-a", "no-such"] {
            let mut args = more.clone();
            args["skill_id"] = json!(id);
            calls.push(call(&format!("{name}-{id}"), name, &args));
        }
    }
    let moved = json!({"skill_id": "skill-b", "content": "x", "workspaceId": null});
    calls.push(call("move", "update_skill", &moved));
    let writes = json!({"when": "TOOLS-RUN", "content": "", "tool_calls": calls});
    let fake = Fake::start(vec![reads.clone(), reads, writes]).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    let app = router(whole(&pool));
    for (chat, ws, seen) in [
        (CHAT, WS_A, ["a", "9", "sys"]),
        (CHAT_B, WS_B, ["b", "9", "sys"]),
    ] {
        let said = answers(&app, &fake, ws, chat).await;
        assert_eq!(named(&said["list"], "skill-"), seen, "{said:?}");
        for key in ["a", "b", "9", "7", "sys"] {
            assert_eq!(
                said[key].contains(&format!("TEXT-{key}")),
                seen.contains(&key),
                "{key}: {said:?}"
            );
        }
    }
    // One of another workspace answers as a missing one, and stays as it is.
    let said = answers(&app, &fake, WS_B, CHAT_B).await;
    for (name, _) in &foreign {
        let (there, gone) = (
            &said[&format!("{name}-skill-a")],
            &said[&format!("{name}-no-such")],
        );
        assert_eq!(there.replace("skill-a", "no-such"), *gone, "{name}");
    }
    // Where a skill applies is not the agent's to choose.
    assert!(said["move"].contains("the user's choice"), "{said:?}");
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM skills WHERE id IN ('skill-a', 'skill-b') ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(kept, ["TEXT-a", "TEXT-b"]);
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one seed, every route
async fn a_request_reaches_only_the_skills_of_its_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    exec(
        &pool,
        "INSERT INTO skill_topic_assignments (skill_id, topic) VALUES ('skill-a', 'coding'), ('skill-b', 'coding'), ('skill-9', 'coding')",
    )
    .await;
    let app = router(whole(&pool));
    for (path, own_only) in [
        ("/api/skills?x=1", false),
        ("/api/skills/usage?x=1", false),
        ("/api/skills/export?x=1", true),
        ("/api/skills/topics?x=1", true),
    ] {
        for (ws, key) in [(WS_A, "a"), (WS_B, "b")] {
            let mut seen = vec![key, "9"];
            if !own_only {
                seen.push("sys");
            }
            let (_, body) = get(&app, ws, path).await;
            assert_eq!(named(&body, "Lantern "), seen, "{path}: {body}");
        }
        let (_, body) = get(&app, WS_B, &format!("{path}&allWorkspaces=true")).await;
        assert_eq!(named(&body, "Lantern ")[..3], ["a", "b", "9"], "{path}");
        assert!(!body.contains("Lantern 7"), "{path}: {body}");
    }
    let (_, found) = get(&app, WS_B, "/api/search?q=lantern").await;
    assert_eq!(named(&found, "Lantern "), ["b", "9", "sys"], "{found}");
    let (_, body) = request_in(
        &app,
        WS_B,
        "GET",
        "/api/skills?allWorkspaces=true",
        Value::Null,
    )
    .await;
    for (id, ws, can_move) in [
        ("skill-a", json!(WS_A), true),
        ("skill-9", Value::Null, true),
        ("skill-sys", Value::Null, false),
    ] {
        let skills = body["skills"].as_array().unwrap();
        let skill = skills.iter().find(|s| s["id"] == id).unwrap();
        assert_eq!(
            (&skill["workspaceId"], &skill["canMove"]),
            (&ws, &json!(can_move)),
            "{id}"
        );
    }

    // By its id it is not there, unless all workspaces are asked for.
    for (method, path, body) in [
        ("GET", "/api/skills/skill-a", Value::Null),
        ("GET", "/api/skills/skill-a/export", Value::Null),
        ("PATCH", "/api/skills/skill-a", json!({"content": "taken"})),
        ("DELETE", "/api/skills/skill-a", Value::Null),
    ] {
        let (status, said) = request_in(&app, WS_B, method, path, body.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {said}");
        if method != "DELETE" {
            let every = format!("{path}?allWorkspaces=true");
            ok(&app, WS_B, method, &every, body).await;
        }
    }
    let bundle = "/api/skills/exchange/export?ids=skill-a";
    let (status, _) = get(&app, WS_B, bundle).await;
    assert_ne!(status, StatusCode::OK);
    ok(
        &app,
        WS_B,
        "GET",
        &format!("{bundle}&allWorkspaces=true"),
        Value::Null,
    )
    .await;
    let packed =
        json!({"name": "pack", "version": "1.0.0", "description": "d", "skills": ["skill-a"]});
    let (status, body) = request_in(&app, WS_B, "POST", "/api/agent-packages/export", packed).await;
    assert_ne!(status, StatusCode::OK, "{body}");

    // `/skills` goes by the chat, also when another workspace is selected.
    for (chat, ws, seen) in [
        (CHAT, WS_B, ["a", "9", "sys"]),
        (CHAT_B, WS_B, ["b", "9", "sys"]),
    ] {
        let say = async |message: &str| {
            let body = json!({"message": message, "sessionId": chat});
            let selected = if chat == CHAT { WS_A } else { ws };
            let (_, body) = request_in(&app, selected, "POST", "/api/chat", body).await;
            body.to_string()
        };
        let listed = say("/skills").await;
        assert_eq!(named(&listed, "skill-"), seen, "{listed}");
        let other = if chat == CHAT { "b" } else { "a" };
        let refused = say(&format!("/skills Lantern {other} always")).await;
        assert!(refused.contains("Skill not found"), "{refused}");
    }
    assert!(choices(&pool).await.is_empty());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Where a skill applies: chosen by its owner among their own workspaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one skill's way through the places
async fn the_owner_chooses_where_a_skill_applies() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    let org = "33333333-0000-4000-8000-000000000001";
    exec(
        &pool,
        &format!(
            "INSERT INTO organizations (id, name, slug) VALUES ('{org}', 'Org', 'org');
             INSERT INTO skills (id, name, description, user_id, org_id) VALUES ('of-org', 'Shared', 'd', '{ALICE}', '{org}');
             INSERT INTO skill_proposals (last_exemplar_at, user_id, fingerprint, name, description, draft_prompt_template, kind, status, promoted_skill_id, workspace_id)
               VALUES (now(), '{ALICE}', 'f', 'Lantern a', 'd', 'x', 'skill', 'promoted', 'skill-a', '{WS_A}');
             INSERT INTO skill_selections (user_id, skill_id, scope, mode, workspace_id) VALUES
               ('{ALICE}', 'skill-9', 'workspace:{WS_A}', 'always', '{WS_A}'), ('{ALICE}', 'skill-9', 'workspace:{WS_B}', 'always', '{WS_B}'),
               ('{ALICE}', 'skill-9', '{CHAT}', 'session', NULL), ('{ALICE}', 'skill-9', '{CHAT_B}', 'session', NULL);"
        ),
    )
    .await;
    let app = router(whole(&pool));
    let made = json!({"name": "New", "description": "d", "content": "c", "workspaceId": WS_B});
    assert_eq!(
        ok(&app, WS_A, "POST", "/api/skills", made).await["workspaceId"],
        WS_B
    );
    let made = json!({"name": "General", "description": "d", "content": "c"});
    let made = ok(&app, WS_A, "POST", "/api/skills", made).await;
    assert_eq!(
        made["workspaceId"],
        Value::Null,
        "the selected one is not assumed"
    );
    for (ws, status) in [
        (json!(WS_BOB), StatusCode::NOT_FOUND),
        (json!(SPACE), StatusCode::NOT_FOUND),
        (json!("x"), StatusCode::UNPROCESSABLE_ENTITY),
        (json!(1), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let body = json!({"name": "N", "description": "d", "workspaceId": ws});
        let (made, said) = request(&app, "POST", "/api/skills", body).await;
        assert_eq!(made, status, "{said}");
        let (moved, said) = request(
            &app,
            "PATCH",
            "/api/skills/skill-9",
            json!({"workspaceId": ws}),
        )
        .await;
        assert_eq!(moved, status, "{said}");
    }
    for (id, ws, status) in [
        ("skill-sys", json!(WS_A), StatusCode::FORBIDDEN),
        ("skill-7", Value::Null, StatusCode::FORBIDDEN),
        ("of-org", json!(WS_A), StatusCode::CONFLICT),
    ] {
        let path = format!("/api/skills/{id}?allWorkspaces=true");
        let (moved, said) = request(&app, "PATCH", &path, json!({"workspaceId": ws})).await;
        assert_eq!(moved, status, "{id}: {said}");
    }

    // The move is no edit: the text stays open to learned patches. Choices
    // made elsewhere go.
    let moved = ok(
        &app,
        WS_A,
        "PATCH",
        "/api/skills/skill-9",
        json!({"workspaceId": WS_A}),
    )
    .await;
    assert_eq!(
        (&moved["workspaceId"], &moved["ownerEditedAt"]),
        (&json!(WS_A), &Value::Null)
    );
    assert_eq!(
        choices(&pool).await,
        [
            format!("skill-9 {CHAT} session"),
            format!("skill-9 workspace:{WS_A} always")
        ]
    );
    assert_eq!(
        get(&app, WS_B, "/api/skills/skill-9").await.0,
        StatusCode::NOT_FOUND
    );
    // What says where a skill was learned is where the skill is.
    ok(
        &app,
        WS_A,
        "PATCH",
        "/api/skills/skill-a",
        json!({"workspaceId": null}),
    )
    .await;
    let followed: Option<String> =
        sqlx::query_scalar("SELECT workspace_id::text FROM skill_proposals")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(followed, None);
    ok(&app, WS_B, "GET", "/api/skills/skill-a", Value::Null).await;
    // So is a change to it that waits for approval.
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_proposals (last_exemplar_at, user_id, fingerprint, name, description, draft_prompt_template, kind, status, target_skill_id, workspace_id)
               VALUES (now(), '{ALICE}', 'p', 'Lantern a', 'd', 'x', 'patch', 'pending', 'skill-a', NULL)"
        ),
    )
    .await;
    for place in [json!(WS_B), Value::Null] {
        let body = json!({ "workspaceId": place });
        ok(
            &app,
            WS_A,
            "PATCH",
            "/api/skills/skill-a?allWorkspaces=true",
            body,
        )
        .await;
        let at: Vec<Option<String>> =
            sqlx::query_scalar("SELECT workspace_id::text FROM skill_proposals")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(at, vec![place.as_str().map(str::to_owned); 2]);
    }

    // Only a skill for everything becomes an organization's.
    exec(&pool, &format!("UPDATE users SET is_admin = true WHERE id = '{ALICE}'; UPDATE kv_store SET value = replace(value::text, '\"isAdmin\":false', '\"isAdmin\":true')")).await;
    let app = router(whole(&pool));
    let share = async |id: &str| {
        let uri = format!("/api/admin/orgs/{org}/skills");
        request(&app, "POST", &uri, json!({"skillId": id})).await.0
    };
    assert_eq!(share("skill-b").await, StatusCode::CONFLICT);
    assert_eq!(share("skill-a").await, StatusCode::OK);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// "Always" for one workspace, for every chat and in a chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one skill, set in every way there is
async fn always_can_be_set_for_one_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    let app = router(whole(&pool));
    let set = async |body: Value| request_in(&app, WS_A, "PATCH", "/api/skills/usage", body).await;
    let mode = async |ws: &str, session: &str| {
        let query = if session.is_empty() {
            String::new()
        } else {
            format!("?sessionId={session}")
        };
        let body = ok(
            &app,
            ws,
            "GET",
            &format!("/api/skills/usage{query}"),
            Value::Null,
        )
        .await;
        let skills = body["skills"].as_array().unwrap();
        skills.iter().find(|s| s["id"] == "skill-sys").unwrap()["mode"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let here =
        |ws: &str, mode: &str| json!({"skillId": "skill-sys", "mode": mode, "workspaceId": ws});
    assert_eq!(set(here(WS_A, "always")).await.0, StatusCode::OK);
    assert_eq!(
        (mode(WS_A, "").await, mode(WS_B, "").await),
        ("always".into(), "automatic".into())
    );
    assert_eq!(
        (mode(WS_A, CHAT).await, mode(WS_B, CHAT_B).await),
        ("always".into(), "automatic".into())
    );
    // The answer says which workspace counts; a chat may be in none.
    let loose = "cccccccc-0000-4000-8000-00000000000c";
    exec(
        &pool,
        &format!("INSERT INTO sessions (id, user_id, channel_type, channel_id, kind) VALUES ('{loose}', '{ALICE}', 'webchat', 'cl', 'chat')"),
    )
    .await;
    for (query, ws) in [
        (String::new(), json!(WS_A)),
        (format!("?sessionId={CHAT}"), json!(WS_A)),
        (format!("?sessionId={loose}"), Value::Null),
    ] {
        let path = format!("/api/skills/usage{query}");
        let said = ok(&app, WS_A, "GET", &path, Value::Null).await;
        assert_eq!(said["workspaceId"], ws, "{path}");
    }
    set(here(WS_B, "always")).await;
    set(here(WS_A, "automatic")).await;
    assert_eq!(
        choices(&pool).await,
        [format!("skill-sys workspace:{WS_B} always")]
    );

    // For every chat takes its place, and the other way round.
    set(json!({"skillId": "skill-sys", "mode": "always"})).await;
    assert_eq!(choices(&pool).await, ["skill-sys everywhere always"]);
    set(json!({"skillId": "skill-sys", "mode": "automatic", "sessionId": CHAT})).await;
    assert_eq!(mode(WS_A, CHAT).await, "automatic");
    // Set from a chat, the chat's own choice goes too.
    let from = |chat: &str| json!({"skillId": "skill-sys", "mode": "always", "sessionId": chat, "workspaceId": WS_A});
    assert_eq!(set(from(CHAT)).await.0, StatusCode::OK);
    assert_eq!(
        choices(&pool).await,
        [format!("skill-sys workspace:{WS_A} always")]
    );
    assert_eq!(mode(WS_A, CHAT).await, "always");
    set(json!({"skillId": "skill-sys", "mode": "automatic"})).await;
    assert!(choices(&pool).await.is_empty());

    for (body, status) in [
        (from(CHAT_B), StatusCode::NOT_FOUND),
        (here(WS_BOB, "always"), StatusCode::NOT_FOUND),
        (here(SPACE, "always"), StatusCode::NOT_FOUND),
        (
            json!({"skillId": "skill-b", "mode": "always", "workspaceId": WS_A}),
            StatusCode::NOT_FOUND,
        ),
        (here(WS_A, "session"), StatusCode::BAD_REQUEST),
        (here("x", "always"), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let (said, answer) = set(body.clone()).await;
        assert_eq!(said, status, "{body}: {answer}");
    }

    // By the command, in the workspace of the chat; its own skill of a name
    // goes before a general one.
    exec(
        &pool,
        "UPDATE skills SET name = 'Twin' WHERE id IN ('skill-b', 'skill-9')",
    )
    .await;
    let say = async |message: &str| {
        let body = json!({"message": message, "sessionId": CHAT_B});
        request_in(&app, WS_B, "POST", "/api/chat", body)
            .await
            .1
            .to_string()
    };
    let said = say("/skills twin always --workspace").await;
    assert!(said.contains("Always (chats of this workspace)"), "{said}");
    assert_eq!(
        choices(&pool).await,
        [format!("skill-b workspace:{WS_B} always")]
    );
    say("/skills twin auto --workspace").await;
    assert!(choices(&pool).await.is_empty());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The system text of the child whose brief holds `marker`, once it was asked.
/// Its parent's request holds the marker too, in the answer of the tool.
async fn child_prompt(fake: &Fake, marker: &str) -> String {
    for _ in 0..300 {
        let found = fake.chats.lock().unwrap().iter().find_map(|c| {
            let last = c["messages"].as_array()?.last()?;
            (last["role"] == "user" && last.to_string().contains(marker)).then(|| system(c))
        });
        if let Some(prompt) = found {
            return prompt;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no child with {marker}")
}

/// The prompts: the list of a child and of a vendor CLI, and what is always
/// on, for a chat, its child and a thread of each workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one seed, every kind of agent
async fn no_agent_of_another_workspace_reads_of_a_skill() {
    let (pg, _url, pool) = common::start_pg().await;
    let child = |mark: &str| {
        json!({"when": format!("SPAWN-{mark}"), "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": format!("CHILD-{mark} look")}))]})
    };
    let fake = Fake::start(vec![
        json!({"when": "CHILD-", "content": "CHILD-DONE"}),
        child("ONE"),
        child("TWO"),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    role_tools(&pool, "coding", &json!(["filesystem"])).await;
    places(&pool).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_topic_assignments (skill_id, topic) SELECT id, 'coding' FROM skills WHERE id IN ('skill-a', 'skill-sys');
             UPDATE skills SET triggers = '[\"look\"]'::jsonb;
             INSERT INTO skill_selections (user_id, skill_id, mode) VALUES ('{ALICE}', 'skill-a', 'always');
             INSERT INTO skill_selections (user_id, skill_id, scope, mode, workspace_id) VALUES ('{ALICE}', 'skill-sys', 'workspace:{WS_B}', 'always', '{WS_B}');"
        ),
    )
    .await;
    let state = whole(&pool);
    let app = router(Arc::clone(&state));
    // (chat, its workspace, marker, listed for a child, always on)
    let cases = [
        (CHAT, WS_A, "ONE", vec!["a", "9", "sys"], vec!["a"]),
        (CHAT_B, WS_B, "TWO", vec!["b", "9", "sys"], vec!["sys"]),
    ];
    for (chat, ws, mark, listed, always) in &cases {
        let body = json!({"message": format!("SPAWN-{mark} delegate it"), "sessionId": chat});
        ok(&app, ws, "POST", "/api/chat", body).await;
        let prompt = child_prompt(&fake, &format!("CHILD-{mark}")).await;
        assert_eq!(named(&prompt, "Lantern "), *listed, "{mark}: {prompt}");
        assert_eq!(named(&prompt, "TEXT-"), *always, "{mark}: {prompt}");
        let root = asked(&fake, &format!("SPAWN-{mark}"));
        assert_eq!(named(&root, "TEXT-"), *always, "{mark}: {root}");
    }

    // A routine works in the workspace of its chat, whichever way it runs.
    exec(
        &pool,
        &format!(
            "INSERT INTO hooks (user_id, session_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
             SELECT '{ALICE}', '{CHAT_B}', name, 'schedule', '{{\"cronExpression\":\"30 9 * * *\",\"timezone\":\"UTC\"}}', 'spawn_agent',
                    jsonb_build_object('agentPrompt', name || '-RUN', 'orchestrated', orchestrated), true, now() - interval '1 minute'
               FROM (VALUES ('DIRECT', false), ('ROOT', true)) AS v(name, orchestrated);"
        ),
    )
    .await;
    octipus_api::schedule_actions::bind(&state);
    let env = Arc::new(octipus_core::config::Env::new());
    for run in octipus_api::cron::tick(&pool, &env, chrono::Utc::now())
        .await
        .unwrap()
    {
        tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .unwrap()
            .unwrap();
    }
    for name in ["DIRECT-RUN", "ROOT-RUN"] {
        let prompt = asked(&fake, name);
        assert_eq!(named(&prompt, "TEXT-"), ["sys"], "{name}: {prompt}");
        assert!(!prompt.contains("Lantern a"), "{name}: {prompt}");
    }

    // A worker started by itself follows its chat as well.
    for (chat, ws, mark, _, always) in &cases {
        let mark = format!("WORKER-{mark}");
        let body = json!({"sessionId": chat, "model": "chat-model", "message": mark, "systemPrompt": "You work."});
        ok(&app, ws, "POST", "/api/agents", body).await;
        let prompt = child_prompt(&fake, &mark).await;
        assert_eq!(named(&prompt, "TEXT-"), *always, "{mark}: {prompt}");
    }

    // A vendor CLI gets both on its command line; its list is kept for a
    // minute, for each workspace.
    let claude = FakeClaude::new(&pool).await;
    exec(
        &pool,
        "UPDATE model_config SET provider = 'cli', model_id = 'cli/claude', endpoint = NULL WHERE name = 'chat-model'",
    )
    .await;
    // The row of the model is kept for a while.
    let app = router(whole(&pool));
    for (n, (chat, _, _, _, always)) in cases.iter().enumerate() {
        let (status, body) = new_chat_in(&app, cases[n].1, chat).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let started = claude.started();
        let line = started.last().unwrap();
        assert_eq!(named(line, "TEXT-"), *always, "{line}");
        let foreign = ["Lantern b", "Lantern a"][n];
        assert!(!line.contains(foreign), "{line}");
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

async fn new_chat_in(app: &Router, ws: &str, chat: &str) -> (StatusCode, Value) {
    let body = json!({"message": "one", "sessionId": chat});
    if ws == WS_A {
        return new_chat(app, body).await;
    }
    request_in(app, ws, "POST", "/api/chat", body).await
}

/// A skill learned in a workspace is proposed there: shown there, approved
/// into it, and never merged with what belongs elsewhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // the life of a few proposals
async fn a_learned_skill_is_proposed_for_its_workspace() {
    const P: &str = "dddddddd-0000-4000-8000-00000000000";
    let (pg, _url, pool) = common::start_pg().await;
    let skill = json!({"name": "answer-callers", "description": "Answer callers", "content": "1. Pick up. 2. Greet."});
    let merged = json!({"verdict": "merged", "description": "MERGED", "content": "1. Pick up."});
    let fake = Fake::start(vec![
        json!({"when": "DISTILL-MARK", "content": skill.to_string()}),
        json!({"when": "DISTILL-MARK", "content": skill.to_string()}),
        json!({"when": "NAMED-MARK", "content": skill.to_string()}),
        json!({"when": "BROKEN-MARK", "status": 400}),
        json!({"when": "INCOMING", "content": merged.to_string()}),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    places(&pool).await;
    exec(
        &pool,
        &format!(
            "DELETE FROM skills;
             UPDATE model_config SET topics = topics || ARRAY['background'], topic_roles = topic_roles || '{{\"background\": \"primary\"}}' WHERE name = 'chat-model';
             INSERT INTO messages (session_id, role, content) VALUES ('{CHAT}', 'user', 'DISTILL-MARK how we answer callers'), ('{CHAT_B}', 'user', 'DISTILL-MARK how we answer callers');"
        ),
    )
    .await;
    let state = whole(&pool);
    let app = router(Arc::clone(&state));
    for (chat, ws) in [(CHAT, WS_A), (CHAT_B, WS_B)] {
        let turn = Turn {
            session_id: chat.into(),
            workspace_id: Some(ws.into()),
            ..turn()
        };
        let run = executor(&state, turn).await.unwrap();
        let args = json!({"source": "conversation"});
        let told = run("skill-distill__distill_skill", args)
            .unwrap()
            .await
            .unwrap();
        assert!(told.contains("answer-callers"), "{told}");
    }
    let placed: Vec<Option<String>> =
        sqlx::query_scalar("SELECT workspace_id::text FROM skill_proposals ORDER BY created_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(placed, [Some(WS_A.to_owned()), Some(WS_B.to_owned())]);
    // The caller's name wins over the model's. A model that fails is a known
    // outcome: an uncertain one would make the next call wait for a person.
    exec(&pool, "DELETE FROM skill_proposals").await;
    let run = executor(&state, turn()).await.unwrap();
    for (content, name, says) in [
        ("NAMED-MARK", "greet-by-name", "greet-by-name"),
        ("BROKEN-MARK", "", "model_error"),
    ] {
        let args = json!({"source": "text", "content": content, "name": name});
        let told = run("skill-distill__distill_skill", args)
            .unwrap()
            .await
            .unwrap();
        assert!(told.contains(says), "{told}");
    }
    let open: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tool_actions WHERE status <> 'completed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(open, 0);
    // The same in one workspace is still one.
    exec(&pool, "DELETE FROM skill_proposals").await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_proposals (last_exemplar_at, id, user_id, fingerprint, name, description, draft_prompt_template, kind, status, workspace_id, embedding, exemplar_count) VALUES
               (now(), '{P}1', '{ALICE}', '1', 'Callers', 'd', 'DRAFT-1', 'skill', 'pending', '{WS_A}', '[0.1,0.2,0.3]', 9),
               (now(), '{P}2', '{ALICE}', '2', 'Callers', 'd', 'DRAFT-2', 'skill', 'pending', '{WS_B}', '[0.1,0.2,0.3]', 8),
               (now(), '{P}3', '{ALICE}', '3', 'Ringers', 'd', 'DRAFT-3', 'skill', 'pending', '{WS_A}', '[0.1,0.2,0.3]', 7),
               (now(), '{P}4', '{ALICE}', '4', 'Everyone', 'd', 'DRAFT-4', 'skill', 'pending', NULL, '[0.1,0.2,0.3]', 6),
               (now(), '{P}5', '{ALICE}', '5', 'Later', 'd', 'DRAFT-5', 'skill', 'candidate', '{WS_A}', NULL, 1);"
        ),
    )
    .await;
    let drafts = |body: &Value| -> Vec<String> {
        let list = body["proposals"].as_array().unwrap();
        list.iter()
            .map(|p| p["draftPromptTemplate"].as_str().unwrap().to_owned())
            .collect()
    };
    let list = async |ws: &str, query: &str| {
        ok(
            &app,
            ws,
            "GET",
            &format!("/api/skills/proposals{query}"),
            Value::Null,
        )
        .await
    };
    let (a, b, every) = (
        list(WS_A, "").await,
        list(WS_B, "").await,
        list(WS_B, "?allWorkspaces=true").await,
    );
    assert_eq!(drafts(&a), ["DRAFT-1", "DRAFT-3", "DRAFT-4"]);
    assert_eq!(drafts(&b), ["DRAFT-2", "DRAFT-4"]);
    assert_eq!(drafts(&every), ["DRAFT-1", "DRAFT-2", "DRAFT-3", "DRAFT-4"]);
    assert_eq!(
        (&a["candidateCount"], &b["candidateCount"]),
        (&json!(1), &json!(0))
    );
    assert_eq!(
        (
            &every["proposals"][1]["workspaceId"],
            &every["proposals"][3]["workspaceId"]
        ),
        (&json!(WS_B), &Value::Null)
    );
    let act = async |n: u8, verb: &str, body: Value| {
        request_in(
            &app,
            WS_A,
            "POST",
            &format!("/api/skills/proposals/{P}{n}/{verb}"),
            body,
        )
        .await
    };
    let (status, said) = act(1, "merge", json!({"intoId": format!("{P}2")})).await;
    assert_eq!(
        (status, &said["code"]),
        (StatusCode::BAD_REQUEST, &json!("workspace")),
        "{said}"
    );
    // The daily merge joins the two of A, and none across.
    ok(
        &app,
        WS_A,
        "POST",
        "/api/skills/proposals/consolidate",
        json!({}),
    )
    .await;
    let open: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM skill_proposals WHERE status = 'pending' ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(open, [format!("{P}1"), format!("{P}2"), format!("{P}4")]);

    let (status, said) = act(1, "approve", json!({"workspaceId": WS_BOB})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{said}");
    for (n, body, ws) in [
        (1, json!({}), Some(WS_A)),
        (2, json!({"workspaceId": null}), None),
        (4, json!({"workspaceId": WS_B}), Some(WS_B)),
    ] {
        let (status, said) = act(n, "approve", body).await;
        assert_eq!(status, StatusCode::OK, "{n}: {said}");
        let (skill, proposal): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT s.workspace_id::text, p.workspace_id::text FROM skill_proposals p JOIN skills s ON s.id = p.promoted_skill_id WHERE p.id::text = $1",
        )
        .bind(format!("{P}{n}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((skill.as_deref(), proposal.as_deref()), (ws, ws), "{n}");
    }
    let callers: i64 = sqlx::query_scalar("SELECT count(*) FROM skills WHERE name = 'Callers'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(callers, 2, "the same name in two places is two skills");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The skills of a workspace go to its new owner, and end with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_skills_of_a_workspace_share_its_fate() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    let other = "bbbbbbbb-0000-4000-8000-0000000000bb";
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES ('{other}', '{ALICE}', 'c', 'C', 'c', 'personal');
             INSERT INTO skills (id, name, description, user_id, workspace_id) VALUES ('skill-c', 'C', 'd', '{ALICE}', '{other}');
             INSERT INTO skill_proposals (last_exemplar_at, user_id, fingerprint, name, description, draft_prompt_template, kind, status, workspace_id)
               SELECT now(), '{ALICE}', 'f', 'P', 'd', 'x', 'skill', 'pending', w::uuid FROM (VALUES ('{WS_B}'), ('{other}'), (NULL)) AS v(w);
             INSERT INTO skill_selections (user_id, skill_id, scope, mode, workspace_id) VALUES
               ('{ALICE}', 'skill-sys', 'workspace:{WS_B}', 'always', '{WS_B}'), ('{ALICE}', 'skill-sys', 'workspace:{other}', 'always', '{other}'),
               ('{ALICE}', 'skill-b', '', 'always', NULL);"
        ),
    )
    .await;
    let app = router(whole(&pool));
    let transfer = format!("/api/me/workspaces/{other}/transfer");
    ok(
        &app,
        WS_A,
        "POST",
        &transfer,
        json!({"recipientUsername": "bob"}),
    )
    .await;
    let bobs: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM skills WHERE user_id::text = $1 UNION ALL SELECT name FROM skill_proposals WHERE user_id::text = $1 ORDER BY 1",
    )
    .bind(BOB)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(bobs, ["P", "skill-7", "skill-c"]);

    let shown = ok(
        &app,
        WS_A,
        "GET",
        &format!("/api/me/workspaces/{WS_B}/deletion"),
        Value::Null,
    )
    .await;
    let counts = shown["counts"].as_array().unwrap();
    for kind in ["skills", "skillProposals"] {
        assert!(
            counts.contains(&json!({"kind": kind, "count": 1})),
            "{shown}"
        );
    }
    delete_workspace(&app, WS_A, WS_B).await;
    let (_, body) = get(&app, WS_A, "/api/skills?allWorkspaces=true").await;
    assert_eq!(named(&body, "Lantern "), ["a", "9", "sys"], "{body}");
    assert!(choices(&pool).await.is_empty());
    let left: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT workspace_id::text FROM skill_proposals WHERE user_id::text = $1",
    )
    .bind(ALICE)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(left, [None]);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// An administrator sees the topics of everybody's skills, but of their own
/// only those of the skills that are there in the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_administrators_topics_follow_the_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    exec(
        &pool,
        &format!(
            "UPDATE users SET is_admin = true WHERE id = '{ALICE}';
             UPDATE kv_store SET value = replace(value::text, '\"isAdmin\":false', '\"isAdmin\":true');
             INSERT INTO skill_topic_assignments (skill_id, topic) SELECT id, 'coding' FROM skills;"
        ),
    )
    .await;
    let app = router(whole(&pool));
    for (ws, query, seen) in [
        (WS_A, "", vec!["a", "9", "7", "sys"]),
        (WS_B, "?topic=coding", vec!["b", "9", "7", "sys"]),
        (WS_B, "?skillId=skill-a", vec![]),
        (WS_B, "?allWorkspaces=true", vec!["a", "b", "9", "7", "sys"]),
    ] {
        let (status, body) = get(&app, ws, &format!("/api/skills/topics{query}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(named(&body, "skill-"), seen, "{ws} {query}: {body}");
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Until `n` statements wait for a lock.
async fn waiting(pool: &PgPool, n: i64) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting == n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{n} statements wait"));
}

/// Moving a skill and deleting it at the same moment take the skill and then
/// its choices, so one waits for the other and both end well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_skill_can_be_moved_and_deleted_at_the_same_moment() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    exec(
        &pool,
        &format!("INSERT INTO skill_selections (user_id, skill_id, scope, mode) VALUES ('{ALICE}', 'skill-9', '{CHAT}', 'session')"),
    )
    .await;
    let app = router(whole(&pool));
    let ask = |method: &'static str, body: Value| {
        let app = app.clone();
        tokio::spawn(async move { request(&app, method, "/api/skills/skill-9", body).await })
    };
    // Holds the choice, so that the move is in the middle when the deletion comes.
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM skill_selections WHERE skill_id = 'skill-9' FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let moved = ask("PATCH", json!({"workspaceId": WS_B}));
    waiting(&pool, 1).await;
    let deleted = ask("DELETE", Value::Null);
    waiting(&pool, 2).await;
    hold.rollback().await.unwrap();
    for answer in [moved, deleted] {
        let (status, said) = answer.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{said}");
    }
    assert!(choices(&pool).await.is_empty());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A skill made or moved while its workspace is being deleted waits for the
/// deletion, and then the workspace is not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_skill_goes_into_a_workspace_that_is_being_deleted() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    places(&pool).await;
    let app = router(whole(&pool));
    let learned = "dddddddd-0000-4000-8000-000000000001";
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_proposals (id, last_exemplar_at, user_id, fingerprint, name, description, draft_prompt_template, kind, status, workspace_id)
               VALUES ('{learned}', now(), '{ALICE}', 'f', 'Late', 'd', 'x', 'skill', 'pending', '{WS_B}');"
        ),
    )
    .await;
    let mut deletion = pool.begin().await.unwrap();
    sqlx::query("UPDATE workspaces SET kind = 'deleting' WHERE id = $1::uuid")
        .bind(WS_B)
        .execute(&mut *deletion)
        .await
        .unwrap();
    let ask = |method: &'static str, path: &str, body: Value| {
        let (app, path) = (app.clone(), path.to_owned());
        tokio::spawn(async move { request(&app, method, &path, body).await })
    };
    let late = json!({"name": "Late", "description": "d", "content": "c", "workspaceId": WS_B});
    let asked = [
        ask("POST", "/api/skills", late.clone()),
        ask("PATCH", "/api/skills/skill-9", late),
        ask(
            "POST",
            &format!("/api/skills/proposals/{learned}/approve"),
            json!({}),
        ),
    ];
    // All wait for the row.
    waiting(&pool, 3).await;
    deletion.commit().await.unwrap();
    for answer in asked {
        let (status, said) = answer.await.unwrap();
        assert_eq!(status, StatusCode::NOT_FOUND, "{said}");
        assert_eq!(said["error"], "Workspace not found");
    }
    let late: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM skills WHERE name = 'Late' OR (id = 'skill-9' AND workspace_id IS NOT NULL)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(late, 0);
    drop(fake);
    pool.close().await;
    drop(pg);
}
