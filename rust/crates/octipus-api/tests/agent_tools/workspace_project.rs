//! The owner's instructions and repositories of a workspace in its
//! conversations: who gets the instructions, how long a conversation keeps
//! them, and the project folder a chat message names.
use super::project_folder::{FakeClaude, Folders};
use super::steering::Live;
use super::*;
use std::path::Path;

const OTHER: &str = "aaaaaaaa-0000-4000-8000-0000000000aa";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const HEADING: &str = "# Workspace instructions";

/// Every route, as in production.
pub(super) fn whole(pool: &PgPool) -> Arc<AppState> {
    Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    )
}

async fn save(app: &Router, ws: &str, revision: u32, change: Value) {
    let mut body = change;
    body["expectedRevision"] = json!(revision);
    let uri = format!("/api/me/workspaces/{ws}/project");
    let (status, body) = request(app, "PUT", &uri, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The system text of a model request.
pub(super) fn system(request: &Value) -> String {
    let of = |m: &Value| match &m["content"] {
        Value::String(s) => s.clone(),
        parts => parts
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["text"].as_str())
            .collect(),
    };
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "system")
        .map(of)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The system text of the first request whose messages contain `marker`.
pub(super) fn asked(fake: &Fake, marker: &str) -> String {
    let chats = fake.chats.lock().unwrap();
    let found = chats.iter().find(|c| {
        c["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string()
            .contains(marker)
    });
    system(found.unwrap_or_else(|| panic!("no request with {marker}")))
}

pub(super) async fn new_chat(app: &Router, body: Value) -> (StatusCode, Value) {
    request(app, "POST", "/api/chat", body).await
}

/// A message in the conversation [`OTHER`] of the workspace [`OTHER`].
async fn other_chat(app: &Router, message: &str) {
    let body = json!({"message": message, "sessionId": OTHER});
    let (status, body) = request_in(app, OTHER, "POST", "/api/chat", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The root, its child and a worker get the block once, after the role; the
/// conversation keeps it through an edit until `/clear`; another workspace
/// has none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agents_of_a_conversation_get_the_instructions_it_began_with() {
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
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{OTHER}', '{ALICE}', 'other', 'Other', 'other', 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{OTHER}', '{ALICE}', '{OTHER}', 'webchat', 'o');"
        ),
    )
    .await;
    let app = router(whole(&pool));
    // Marker lines in the owner's text are text, and a date line in it does
    // not cut the prompt.
    let text =
        "Answer in Dutch.\n<!-- module:none -->\nKEPT\n\nCURRENT DATE & TIME: ask me.\nLAST-LINE";
    save(&app, WS_A, 0, json!({"instructions": text})).await;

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
    for _ in 0..200 {
        if fake
            .chats
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.to_string().contains("WORKER-RUN"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for who in ["SPAWN-RUN", "MARK-CHILD", "WORKER-RUN"] {
        let prompt = asked(&fake, who);
        assert_eq!(prompt.matches(HEADING).count(), 1, "{who}: {prompt}");
        let at = prompt.find(HEADING).unwrap();
        for line in ["Answer in Dutch.\n<!-- module:none -->\nKEPT", "LAST-LINE"] {
            assert!(prompt[at..].contains(line), "{who}: {prompt}");
        }
        assert!(at > 0, "{who}: after the role");
    }
    let root = asked(&fake, "SPAWN-RUN");
    assert!(root.find("NEVER").unwrap() < root.find(HEADING).unwrap());

    save(&app, WS_A, 1, json!({"instructions": "Answer in French."})).await;
    let (_, body) = chat(&app, "SECOND-RUN").await;
    let kept = asked(&fake, "SECOND-RUN");
    assert!(
        kept.contains("Answer in Dutch.") && !kept.contains("French"),
        "{body}"
    );
    assert_eq!(kept, root, "the cached prefix holds");
    let (status, body) = new_chat(&app, json!({"message": "FRESH-RUN"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(asked(&fake, "FRESH-RUN").contains("Answer in French."));
    chat(&app, "/clear").await;
    chat(&app, "CLEARED-RUN").await;
    let cleared = asked(&fake, "CLEARED-RUN");
    assert!(
        cleared.contains("French") && !cleared.contains("Dutch"),
        "{cleared}"
    );

    other_chat(&app, "OTHER-RUN").await;
    assert!(!asked(&fake, "OTHER-RUN").contains(HEADING));
    // It began without instructions, and goes on without them.
    save(&app, OTHER, 0, json!({"instructions": "Answer in Welsh."})).await;
    other_chat(&app, "OTHER-AGAIN").await;
    assert_eq!(asked(&fake, "OTHER-AGAIN"), asked(&fake, "OTHER-RUN"));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A conversation from before instructions were kept keeps its prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_conversation_goes_on_without_new_instructions() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    let app = router(whole(&pool));
    chat(&app, "BEFORE").await;
    exec(&pool, "DELETE FROM session_instructions").await;
    save(&app, WS_A, 0, json!({"instructions": "Answer in Dutch."})).await;
    chat(&app, "AFTER").await;
    assert_eq!(asked(&fake, "AFTER"), asked(&fake, "BEFORE"));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The longest text reaches a vendor CLI whole, on its command line.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vendor_cli_gets_the_longest_instructions_whole() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    let claude = FakeClaude::new(&pool).await;
    exec(
        &pool,
        "UPDATE model_config SET provider = 'cli', model_id = 'cli/claude', endpoint = NULL WHERE name = 'chat-model'",
    )
    .await;
    let app = router(whole(&pool));
    // Three bytes a character: as long as 16,000 characters get.
    let text = format!("{}END", "€".repeat(15_997));
    save(&app, WS_A, 0, json!({"instructions": text})).await;
    let (status, body) = chat(&app, "one").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("cli done"), "{body}");
    let started = claude.started();
    assert!(started[0].contains(&text), "{}", started[0].len());
    // A resumed vendor conversation has them already.
    chat(&app, "two").await;
    let again = claude.started().pop().unwrap();
    assert!(again.contains("--resume"), "{again}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A question beside the running turn is answered with them too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_side_question_gets_the_instructions() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!("INSERT INTO workspace_projects (workspace_id, instructions) VALUES ('{WS_A}', 'Answer in Dutch.')"),
    )
    .await;
    let mut live = Live::serve(&whole(&pool)).await;
    live.send(json!({"type": "chat.interject", "sessionId": CHAT, "content": "SIDE-RUN?"}))
        .await;
    for _ in 0..200 {
        if !fake.chats.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let prompt = asked(&fake, "SIDE-RUN");
    assert!(
        prompt.contains("side question") && prompt.contains("Answer in Dutch."),
        "{prompt}"
    );
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The Companion's own conversation never ends: it reads the current text,
/// and which repositories there are. Other conversations are not told those.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_companion_knows_the_instructions_and_the_repositories() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    std::fs::create_dir_all(f.files().join("app")).unwrap();
    exec(
        &pool,
        &format!(
            "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, model_name) VALUES ('{ALICE}', '{WS_A}', true, 'coordinate', 'chat-model');
             UPDATE sessions SET context = '{{\"companionSupervisor\": {{\"modelName\": \"chat-model\"}}}}' WHERE id = '{CHAT}';"
        ),
    )
    .await;
    let app = router(whole(&pool));
    chat(&app, "NONE-RUN").await;
    let none = asked(&fake, "NONE-RUN");
    assert!(
        !none.contains(HEADING) && !none.contains("# Workspace repositories"),
        "{none}"
    );
    let (repo, files) = (f.repo(), f.files().join("app"));
    save(
        &app,
        WS_A,
        0,
        json!({"instructions": "Answer in Dutch.", "repos": [
            {"rootPath": repo, "baseBranch": "main", "isDefault": true}, {"rootPath": files},
        ]}),
    )
    .await;
    chat(&app, "BOTH-RUN").await;
    let both = asked(&fake, "BOTH-RUN");
    for line in [
        "Answer in Dutch.".to_owned(),
        format!("- {} (base branch main) (default)\n", repo.display()),
        format!("- {}\n", files.display()),
        "Say in your reply which repository you chose.".to_owned(),
    ] {
        assert!(both.contains(&line), "{line}: {both}");
    }
    let (status, body) = new_chat(&app, json!({"message": "PLAIN-RUN"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!asked(&fake, "PLAIN-RUN").contains("# Workspace repositories"));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A conversation of a shared space gets none, whatever is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_space_has_no_instructions() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('{SPACE}', 'shared', 'Team', 'team', 'team');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'editor');
             INSERT INTO workspace_projects (workspace_id, instructions) VALUES ('{SPACE}', 'SPACE-TEXT');
             UPDATE sessions SET workspace_id = '{SPACE}' WHERE id = '{CHAT}';"
        ),
    )
    .await;
    let app = router(whole(&pool));
    let uri = format!("/api/me/workspaces/{SPACE}/project");
    for (method, body) in [
        ("GET", Value::Null),
        ("PUT", json!({"expectedRevision": 1})),
    ] {
        let (status, body) = request(&app, method, &uri, body).await;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::NOT_FOUND, &json!("Workspace not found"))
        );
    }
    chat(&app, "SPACE-RUN").await;
    let sent = json!(*fake.chats.lock().unwrap()).to_string();
    assert!(!sent.contains("SPACE-TEXT"), "{sent}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

async fn folder_of(pool: &PgPool, session: &str) -> Option<String> {
    sqlx::query_scalar("SELECT context->>'projectPath' FROM sessions WHERE id::text = $1")
        .bind(session)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `projectPath` of `POST /api/chat`: a new conversation works there, an
/// existing one only accepts its own folder, and a refused folder leaves
/// nothing behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_message_chooses_the_folder_of_a_new_conversation() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let app = router(whole(&pool));
    let repo = f.repo().to_string_lossy().into_owned();
    let link = f.files().join("link");
    std::os::unix::fs::symlink(f.outside.path(), &link).unwrap();
    for refused in [
        f.outside.path(),
        &link,
        Path::new("/etc"),
        &f.repo().join("gone"),
    ] {
        let (status, body) = new_chat(&app, json!({"message": "NO", "projectPath": refused})).await;
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::BAD_REQUEST, &json!("project_unavailable")),
            "{body}"
        );
    }
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sessions, 1, "only the seeded one");
    assert!(fake.chats.lock().unwrap().is_empty());

    let (status, body) = new_chat(&app, json!({"message": "IN-REPO", "projectPath": repo})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let made = body["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(
        folder_of(&pool, &made).await.as_deref(),
        Some(repo.as_str())
    );
    assert!(asked(&fake, "IN-REPO").contains(&format!("WORKSPACE: Root is {repo}")));
    // The same folder again, by another spelling, and another folder.
    let spelled = format!("{repo}/../repo");
    let same = json!({"message": "AGAIN", "sessionId": made, "projectPath": spelled});
    let (status, body) = new_chat(&app, same).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let other = json!({"message": "ELSEWHERE", "sessionId": made, "projectPath": f.files()});
    let (status, body) = new_chat(&app, other).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::CONFLICT, &json!("project_conflict"))
    );
    assert!(body["error"].as_str().unwrap().contains(&repo), "{body}");

    // One without a message yet takes the folder; one that began without does not.
    let first = json!({"message": "FIRST", "sessionId": CHAT, "projectPath": repo});
    let (status, body) = new_chat(&app, first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(folder_of(&pool, CHAT).await.as_deref(), Some(repo.as_str()));
    let (_, plain) = new_chat(&app, json!({"message": "PLAIN"})).await;
    let late = json!({"message": "LATE", "sessionId": plain["sessionId"], "projectPath": repo});
    let (status, body) = new_chat(&app, late).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        folder_of(&pool, plain["sessionId"].as_str().unwrap()).await,
        None
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The terminal app picks the id of a conversation itself: its first
/// `chat.send` makes it, in the folder it names. An id the web app sends
/// that is not stored belongs to a deleted conversation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_message_of_the_terminal_app_makes_its_conversation() {
    const NEW: &str = "dddddddd-0000-4000-8000-000000000001";
    const BAD: &str = "dddddddd-0000-4000-8000-000000000002";
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let repo = f.repo().to_string_lossy().into_owned();
    let mut web = Live::serve(&whole(&pool)).await;
    let mut tui = web.again_as("tui").await;
    tui.subscribe().await;
    let stored = async |id: &str| -> bool {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sessions WHERE id::text = $1)")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    web.send(json!({"type": "chat.send", "sessionId": BAD, "content": "GONE"}))
        .await;
    let gone = tui.event("chat.response", &mut Vec::new()).await;
    assert_eq!(gone["payload"]["response"]["outcome"], "failed", "{gone}");
    assert!(!stored(BAD).await);

    let frame = |session: &str, text: &str, path: &Path| json!({"type": "chat.send", "sessionId": session, "content": text, "turnId": text, "projectPath": path});
    tui.send(frame(BAD, "OUTSIDE", f.outside.path())).await;
    let refused = tui.until("error").await;
    assert_eq!(
        (&refused["sessionId"], &refused["turnId"]),
        (&json!(BAD), &json!("OUTSIDE"))
    );
    assert!(
        refused["message"].as_str().unwrap().contains("is outside"),
        "{refused}"
    );
    assert_eq!(refused["code"], "PROJECT_UNAVAILABLE", "{refused}");
    assert!(!stored(BAD).await);

    for text in ["TUI-ONE", "TUI-TWO"] {
        tui.send(frame(NEW, text, &f.repo())).await;
        let done = tui.event("chat.response", &mut Vec::new()).await;
        assert_eq!(done["payload"]["turnId"], text, "{done}");
        assert_eq!(done["payload"]["response"]["outcome"], "success", "{done}");
    }
    assert_eq!(folder_of(&pool, NEW).await.as_deref(), Some(repo.as_str()));
    assert!(asked(&fake, "TUI-ONE").contains(&format!("WORKSPACE: Root is {repo}")));
    tui.send(frame(NEW, "MOVED", &f.files())).await;
    let refused = tui.until("error").await;
    assert_eq!(refused["code"], "PROJECT_CONFLICT", "{refused}");
    drop(tui);
    drop(web);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A fact learned in one workspace is recalled there and not in another; a
/// fact of no workspace is recalled in both, and the list says which is which.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fact_of_one_project_is_not_recalled_in_another() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{OTHER}', '{ALICE}', 'other', 'Other', 'other', 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{OTHER}', '{ALICE}', '{OTHER}', 'webchat', 'o');
             INSERT INTO memories (user_id, workspace_id, fact_type, content, embedding, embedding_version) VALUES
               ('{ALICE}', '{WS_A}', 'fact', 'FACT-OF-A', '[0.1,0.2,0.3]', 1),
               ('{ALICE}', '{OTHER}', 'fact', 'FACT-OF-B', '[0.1,0.2,0.3]', 1),
               ('{ALICE}', NULL, 'fact', 'GLOBAL-FACT', '[0.1,0.2,0.3]', 1);"
        ),
    )
    .await;
    let app = router(whole(&pool));
    for (session, own, foreign) in [
        (CHAT, "FACT-OF-A", "FACT-OF-B"),
        (OTHER, "FACT-OF-B", "FACT-OF-A"),
    ] {
        let before = fake.chats.lock().unwrap().len();
        if session == OTHER {
            other_chat(&app, "what do you know").await;
        } else {
            chat(&app, "what do you know").await;
        }
        let sent = fake.chats.lock().unwrap()[before].to_string();
        assert!(sent.contains(own) && sent.contains("GLOBAL-FACT"), "{sent}");
        assert!(!sent.contains(foreign), "{sent}");
    }
    let (_, body) = request(&app, "GET", "/api/memory", Value::Null).await;
    let listed = body["memories"].as_array().unwrap();
    for (content, workspace) in [
        ("FACT-OF-A", json!(WS_A)),
        ("FACT-OF-B", json!(OTHER)),
        ("GLOBAL-FACT", Value::Null),
    ] {
        let m = listed.iter().find(|m| m["content"] == content).unwrap();
        assert_eq!(m["workspaceId"], workspace);
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A client may name the workspace of a conversation it starts, one of the
/// user's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_message_chooses_the_workspace_of_its_conversation() {
    const BOB: &str = "22222222-2222-4222-8222-222222222222";
    const BOBS: &str = "bbbbbbbb-0000-4000-8000-0000000000bb";
    const NEW: &str = "dddddddd-0000-4000-8000-000000000001";
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{BOB}', 'bob', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{OTHER}', '{ALICE}', 'other', 'Other', 'other', 'personal'),
               ('{BOBS}', '{BOB}', 'default', 'Default', 'b', 'personal');
             INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('{SPACE}', 'shared', 'Team', 'team', 'team');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'editor');
             INSERT INTO workspace_projects (workspace_id, instructions) VALUES ('{OTHER}', 'Answer in Welsh.');"
        ),
    )
    .await;
    let web = Live::serve(&whole(&pool)).await;
    let mut tui = web.again_as("tui").await;
    tui.subscribe().await;
    let sessions = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = sessions().await;
    for ws in [BOBS, SPACE, "aaaaaaaa-0000-4000-8000-00000000dead"] {
        tui.send(
            json!({"type": "chat.send", "sessionId": NEW, "content": "NO", "workspaceId": ws}),
        )
        .await;
        let refused = tui.until("error").await;
        assert_eq!(refused["code"], "SESSION_NOT_STARTED", "{refused}");
        assert_eq!(refused["message"], "Workspace not found", "{refused}");
    }
    assert_eq!(sessions().await, before);
    tui.send(json!({"type": "chat.send", "sessionId": NEW, "content": "WELSH-RUN", "workspaceId": OTHER}))
        .await;
    tui.event("chat.response", &mut Vec::new()).await;
    let made: String =
        sqlx::query_scalar("SELECT workspace_id::text FROM sessions WHERE id::text = $1")
            .bind(NEW)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(made, OTHER);
    assert!(asked(&fake, "WELSH-RUN").contains("Answer in Welsh."));
    drop(tui);
    drop(web);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Of several first messages at once with different folders one decides; the
/// others are told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_two_first_messages_decides_the_folder() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let app = router(whole(&pool));
    let folders = [f.repo(), f.files()];
    for n in 1..=6 {
        let session = format!("eeeeeeee-0000-4000-8000-{n:012}");
        exec(
            &pool,
            &format!("INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{session}', '{ALICE}', '{WS_A}', 'webchat', 'e{n}')"),
        )
        .await;
        let both = folders.iter().map(|folder| {
            new_chat(
                &app,
                json!({"message": "RACE", "sessionId": session, "projectPath": folder}),
            )
        });
        let answers = futures_util::future::join_all(both).await;
        let won: Vec<_> = answers
            .iter()
            .zip(&folders)
            .filter(|(a, _)| a.0 == StatusCode::OK)
            .collect();
        assert_eq!(won.len(), 1, "{answers:?}");
        let works = won[0].1.to_string_lossy().into_owned();
        assert_eq!(folder_of(&pool, &session).await, Some(works.clone()));
        let (status, lost) = answers.iter().find(|a| a.0 != StatusCode::OK).unwrap();
        assert_eq!(
            (*status, &lost["code"]),
            (StatusCode::CONFLICT, &json!("project_conflict"))
        );
        assert!(lost["error"].as_str().unwrap().contains(&works), "{lost}");
    }
    // With the same folder none is refused.
    for n in 7..=12 {
        let session = format!("eeeeeeee-0000-4000-8000-{n:012}");
        exec(
            &pool,
            &format!("INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{session}', '{ALICE}', '{WS_A}', 'webchat', 'e{n}')"),
        )
        .await;
        let all = (0..4).map(|_| {
            new_chat(
                &app,
                json!({"message": "SAME", "sessionId": session, "projectPath": folders[0]}),
            )
        });
        for (status, body) in futures_util::future::join_all(all).await {
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A chat that has no workspace any more goes on with the instructions it
/// began with; a new part after `/clear` has none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_without_a_workspace_keeps_its_instructions() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{OTHER}', '{ALICE}', 'other', 'Other', 'other', 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{OTHER}', '{ALICE}', '{OTHER}', 'webchat', 'o');"
        ),
    )
    .await;
    let app = router(whole(&pool));
    save(&app, OTHER, 0, json!({"instructions": "Answer in Welsh."})).await;
    save(&app, WS_A, 0, json!({"instructions": "Answer in Dutch."})).await;
    other_chat(&app, "BEFORE").await;
    exec(
        &pool,
        &format!("UPDATE sessions SET workspace_id = NULL WHERE id = '{OTHER}'"),
    )
    .await;
    let go_on = async |message: &str| {
        let (status, body) = new_chat(&app, json!({"message": message, "sessionId": OTHER})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    go_on("AFTER").await;
    let prompt = asked(&fake, "AFTER");
    assert!(
        prompt.contains("Answer in Welsh.") && !prompt.contains("Dutch"),
        "{prompt}"
    );
    go_on("/clear").await;
    go_on("CLEARED").await;
    assert!(!asked(&fake, "CLEARED").contains("Welsh"));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A branch continues the history of its chat, so it keeps that chat's
/// instructions, also when they were edited since or did not exist then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_keeps_the_instructions_of_its_chat() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    let app = router(whole(&pool));
    let branch = async || -> String {
        let last: String = sqlx::query_scalar(
            "SELECT id::text FROM messages WHERE session_id::text = $1 AND role = 'assistant' ORDER BY created_at DESC LIMIT 1",
        )
        .bind(CHAT)
        .fetch_one(&pool)
        .await
        .unwrap();
        let uri = format!("/api/sessions/{CHAT}/branch");
        let (status, new) = request(&app, "POST", &uri, json!({"messageId": last})).await;
        assert_eq!(status, StatusCode::OK, "{new}");
        new["id"].as_str().unwrap().to_owned()
    };
    // A cleared part gives the chat a generation of its own.
    chat(&app, "FIRST").await;
    chat(&app, "/clear").await;
    save(&app, WS_A, 0, json!({"instructions": "Answer in Dutch."})).await;
    chat(&app, "SECOND").await;
    save(&app, WS_A, 1, json!({"instructions": "Answer in French."})).await;
    let new = branch().await;
    new_chat(&app, json!({"message": "BRANCHED", "sessionId": new})).await;
    let prompt = asked(&fake, "BRANCHED");
    assert!(
        prompt.contains("Answer in Dutch.") && !prompt.contains("French"),
        "{prompt}"
    );

    exec(
        &pool,
        &format!("DELETE FROM session_instructions WHERE session_id = '{CHAT}'"),
    )
    .await;
    let old = branch().await;
    new_chat(&app, json!({"message": "OLD-BRANCH", "sessionId": old})).await;
    assert!(!asked(&fake, "OLD-BRANCH").contains(HEADING));

    // A chat whose only exchange reached no model reads the current text at
    // its next message, and so does its branch.
    chat(&app, "/clear").await;
    exec(
        &pool,
        &format!(
            "INSERT INTO messages (session_id, role, content, created_at) VALUES
               ('{CHAT}', 'user', '/status', clock_timestamp()), ('{CHAT}', 'assistant', 'All fine', clock_timestamp())"
        ),
    )
    .await;
    let new = branch().await;
    new_chat(&app, json!({"message": "NEW-BRANCH", "sessionId": new})).await;
    assert!(asked(&fake, "NEW-BRANCH").contains("Answer in French."));
    chat(&app, "ORIGINAL").await;
    assert!(asked(&fake, "ORIGINAL").contains("Answer in French."));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// With a default execution environment its folders decide, also for a new
/// conversation: one it does not approve stores nothing, one it approves
/// works, though the workspace paths say the opposite. A folder that cannot
/// be checked now is no refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_conversation_follows_the_default_environment() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let granted = f.outside.path().canonicalize().unwrap();
    let inside = granted.join("repo");
    std::fs::create_dir(&inside).unwrap();
    std::os::unix::fs::symlink(f.repo(), granted.join("link")).unwrap();
    std::os::unix::fs::symlink(granted.join("loop"), granted.join("loop")).unwrap();
    let environment = json!([{
        "id": "e", "name": "e", "userId": ALICE, "workspaceId": null, "backend": "host",
        "hostIdentity": true, "roots": [granted], "enabled": true, "isDefault": true, "revision": 1,
    }]);
    setting(
        &pool,
        "security.executionEnvironments",
        &environment.to_string(),
        "json",
    )
    .await;
    let whole = whole(&pool);
    let app = router(Arc::clone(&whole));
    let web = Live::serve(&whole).await;
    let mut tui = web.again_as("tui").await;
    tui.subscribe().await;
    let sessions = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = sessions().await;
    let mut n = 0;
    let mut frame = |text: &str, path: &Path| {
        n += 1;
        let id = format!("dddddddd-0000-4000-8000-{n:012}");
        let frame =
            json!({"type": "chat.send", "sessionId": id, "content": text, "projectPath": path});
        (id, frame)
    };
    for (path, status, code) in [
        (f.repo(), StatusCode::BAD_REQUEST, "PROJECT_UNAVAILABLE"),
        (
            granted.join("link"),
            StatusCode::BAD_REQUEST,
            "PROJECT_UNAVAILABLE",
        ),
        (
            granted.join("loop"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "SESSION_ERROR",
        ),
    ] {
        let (answered, body) = new_chat(&app, json!({"message": "NO", "projectPath": path})).await;
        assert_eq!(answered, status, "{path:?} {body}");
        tui.send(frame("NO", &path).1).await;
        let refused = tui.until("error").await;
        assert_eq!(refused["code"], code, "{path:?} {refused}");
    }
    assert_eq!(sessions().await, before);

    let (id, send) = frame("TUI-RUN", &inside);
    tui.send(send).await;
    tui.event("chat.response", &mut Vec::new()).await;
    let (status, body) =
        new_chat(&app, json!({"message": "REST-RUN", "projectPath": inside})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let inside = inside.to_string_lossy().into_owned();
    assert_eq!(
        folder_of(&pool, &id).await.as_deref(),
        Some(inside.as_str())
    );
    for run in ["REST-RUN", "TUI-RUN"] {
        assert!(asked(&fake, run).contains(&format!("WORKSPACE: Root is {inside}")));
    }
    drop(tui);
    drop(web);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A first message without a folder decides too, from the moment its turn
/// begins or waits, before its text is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conversation_has_begun_when_its_first_turn_runs_or_waits() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let app = router(whole(&pool));
    let choose = async |session: &str| {
        let body = json!({"message": "LATE", "sessionId": session, "projectPath": f.repo()});
        let (status, body) = new_chat(&app, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "project_conflict");
        let why = body["error"].as_str().unwrap();
        assert!(why.contains("without a project folder"), "{why}");
        assert_eq!(folder_of(&pool, session).await, None);
    };
    exec(
        &pool,
        &format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{OTHER}', '{ALICE}', '{WS_A}', 'webchat', 'o');
             INSERT INTO session_followups (session_id, owner_id, content, source, position) VALUES ('{OTHER}', '{ALICE}', 'kept', 'tui', 1)"
        ),
    )
    .await;
    choose(OTHER).await;

    // The turn waits here to store its message.
    let mut held = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE messages IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let first = tokio::spawn({
        let app = app.clone();
        async move { chat(&app, "FIRST").await }
    });
    for _ in 0..200 {
        let waits: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND relation = 'messages'::regclass AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if waits {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let messages: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE session_id::text = $1")
            .bind(CHAT)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(messages, 0);
    choose(CHAT).await;
    held.rollback().await.unwrap();
    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A routine's run and a reply in its chat work with the instructions the
/// chat began with, whichever way it runs, also in a chat of its own when the
/// stored one is another user's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_to_a_routine_keeps_its_instructions() {
    const BOB: &str = "22222222-2222-4222-8222-222222222222";
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{BOB}', 'bob', false);
             INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{OTHER}', '{BOB}', 'webchat', 'b');
             INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, session_id, is_enabled, next_run_at)
             SELECT '{ALICE}', name, 'schedule', '{{\"cronExpression\":\"30 9 * * *\",\"timezone\":\"UTC\"}}', 'spawn_agent',
                    jsonb_build_object('agentPrompt', name || '-RUN', 'orchestrated', orchestrated), session::uuid, true, now() - interval '1 minute'
               FROM (VALUES ('DIRECT', false, NULL), ('ROOT', true, NULL), ('FOREIGN', false, '{OTHER}')) AS v(name, orchestrated, session);"
        ),
    )
    .await;
    let state = whole(&pool);
    let app = router(Arc::clone(&state));
    octipus_api::schedule_actions::bind(&state);
    save(&app, WS_A, 0, json!({"instructions": "Answer in Dutch."})).await;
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
    save(&app, WS_A, 1, json!({"instructions": "Answer in French."})).await;
    for name in ["DIRECT", "ROOT", "FOREIGN"] {
        // A direct run stores its answer shortly after it ended.
        let mut chat = None;
        for _ in 0..100 {
            chat = sqlx::query_scalar::<_, String>(
                "SELECT s.id::text FROM sessions s WHERE s.title = 'Routine: ' || $1 AND s.user_id::text = $2
                    AND EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id AND m.role = 'assistant')",
            )
            .bind(name)
            .bind(ALICE)
            .fetch_optional(&pool)
            .await
            .unwrap();
            if chat.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let chat = chat.unwrap_or_else(|| panic!("no chat for {name}"));
        let reply = format!("{name}-REPLY");
        let (status, body) = new_chat(&app, json!({"message": reply, "sessionId": chat})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for marker in [format!("{name}-RUN"), reply] {
            let prompt = asked(&fake, &marker);
            assert_eq!(prompt.matches(HEADING).count(), 1, "{marker}: {prompt}");
            assert!(prompt.contains("Answer in Dutch."), "{marker}: {prompt}");
        }
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}
