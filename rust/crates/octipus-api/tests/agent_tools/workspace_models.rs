//! The models the owner sets for a workspace, at work: which one the chat, its
//! child agents, a background thread and a vendor CLI run on, and how a
//! conversation shows it.
use super::project_folder::{FakeClaude, Folders};
use super::steering::Live;
use super::workspace_project::whole;
use super::*;

const OTHER: &str = "aaaaaaaa-0000-4000-8000-0000000000aa";
const LANES: [&str; 4] = ["build", "everyday", "verify", "research"];

/// More models on `fake` like the one seeded, each its own model id.
pub(super) async fn add(pool: &PgPool, names: &[&str]) {
    for name in names {
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, supports_tools)
             SELECT $1, provider, $1, endpoint, metadata, true, true FROM model_config WHERE name = 'chat-model'",
        )
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    }
}

fn topic(name: &str, slot: &str, model: &str) -> Value {
    json!({"scope": "topic", "name": name, "slot": slot, "modelName": model})
}

fn role(name: &str, model: &str) -> Value {
    json!({"scope": "role", "name": name, "slot": "primary", "modelName": model})
}

/// `model` as the primary of every topic: the test does not depend on the
/// topic a message is sorted into.
fn everywhere(model: &str) -> Vec<Value> {
    LANES.map(|lane| topic(lane, "primary", model)).to_vec()
}

/// Saves `models` as the owner does.
async fn save(app: &Router, ws: &str, models: Vec<Value>) {
    let uri = format!("/api/me/workspaces/{ws}/project");
    let (_, now) = request(app, "GET", &uri, Value::Null).await;
    let body = json!({"expectedRevision": now["revision"], "models": models});
    let (status, body) = request(app, "PUT", &uri, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The model asked with `marker` in the last message, once it was.
pub(super) async fn asked(fake: &Fake, marker: &str) -> String {
    for _ in 0..300 {
        let found = fake
            .chats
            .lock()
            .unwrap()
            .iter()
            .find(|c| {
                let last = c["messages"].as_array().and_then(|m| m.last());
                last.is_some_and(|m| m.to_string().contains(marker))
            })
            .map(|c| c["model"].as_str().unwrap().to_owned());
        if let Some(model) = found {
            return model;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no model was asked {marker}");
}

async fn controls(app: &Router) -> Value {
    let uri = format!("/api/sessions/{CHAT}/model-controls");
    let (status, body) = request(app, "GET", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The next turn uses what is saved, also in another server process. The
/// chat's own choice wins, another workspace has none, and a model that
/// cannot be used any more ends the turn with its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chat_runs_on_the_models_of_its_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["ws-model", "role-model", "picked-model"]).await;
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
    let (app, second) = (router(whole(&pool)), router(whole(&pool)));
    chat(&second, "ONE-RUN").await;
    assert_eq!(asked(&fake, "ONE-RUN").await, "chat-model");
    let shown = controls(&app).await;
    assert_eq!(
        (&shown["problems"], &shown["runs"][0].get("fromWorkspace")),
        (&json!([]), &None)
    );

    save(&app, WS_A, everywhere("ws-model")).await;
    for (server, marker) in [(&second, "TWO-RUN"), (&app, "THREE-RUN")] {
        let (status, body) = chat(server, marker).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(asked(&fake, marker).await, "ws-model");
    }
    let run = &controls(&app).await["runs"][0];
    assert_eq!(
        (&run["model"], &run["fromWorkspace"]),
        (&json!("ws-model"), &json!(true))
    );
    let (_, decision) = request(
        &app,
        "POST",
        "/api/agents/route",
        json!({"message": "hello"}),
    )
    .await;
    assert_eq!(
        (&decision["model"], &decision["source"]),
        (&json!("ws-model"), &json!("workspace")),
        "{decision}"
    );

    let body = json!({"message": "OTHER-RUN", "sessionId": OTHER});
    request_in(&app, OTHER, "POST", "/api/chat", body).await;
    assert_eq!(asked(&fake, "OTHER-RUN").await, "chat-model");

    // The chat itself is the role `general`.
    let mut both = everywhere("ws-model");
    both.push(role("general", "role-model"));
    save(&app, WS_A, both).await;
    chat(&second, "ROLE-RUN").await;
    assert_eq!(asked(&fake, "ROLE-RUN").await, "role-model");

    chat(&app, "/model picked-model").await;
    chat(&app, "PICKED-RUN").await;
    assert_eq!(asked(&fake, "PICKED-RUN").await, "picked-model");
    assert_eq!(controls(&app).await["runs"][0].get("fromWorkspace"), None);
    chat(&app, "/model clear").await;

    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'role-model'",
    )
    .await;
    let why = "This workspace uses the model 'role-model' for the role 'general', but it is turned off. Choose another one in the workspace's setup.";
    let (_, body) = chat(&second, "OFF-RUN").await;
    assert!(body.to_string().contains(why), "{body}");
    let sent = json!(*fake.chats.lock().unwrap()).to_string();
    assert!(!sent.contains("OFF-RUN"), "no other model was asked");
    assert_eq!(controls(&app).await["problems"], json!([why]));

    save(&app, WS_A, Vec::new()).await;
    chat(&second, "LAST-RUN").await;
    assert_eq!(asked(&fake, "LAST-RUN").await, "chat-model");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A child runs on its role's model, one with a plan on the executor, and one
/// whose model fails goes on with the workspace's backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_agents_run_on_the_models_of_the_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let spawn = |when: &str, args: Value| json!({"when": when, "content": "", "tool_calls": [call("sp", "spawn_child", &args)]});
    let fake = Fake::start(vec![
        json!({"when": "MARK-PLAIN", "content": "CHILD-DONE"}),
        json!({"when": "MARK-PLANNED", "content": "CHILD-DONE"}),
        spawn("SPAWN-PLAIN", json!({"role": "coding", "taskBrief": "MARK-PLAIN look"})),
        spawn("SPAWN-PLANNED", json!({"role": "writing", "topic": "build", "taskBrief": "MARK-PLANNED look", "plan": ["Look", "Write"]})),
        spawn("SPAWN-FAILS", json!({"role": "research", "taskBrief": "MARK-FAILS look"})),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    add(
        &pool,
        &[
            "lane-model",
            "coder-model",
            "exec-model",
            "spare-model",
            "dead-model",
        ],
    )
    .await;
    for name in ["coding", "writing", "research"] {
        role_tools(&pool, name, &json!(["filesystem"])).await;
    }
    // Nothing listens there.
    exec(
        &pool,
        "UPDATE model_config SET endpoint = 'http://127.0.0.1:9/v1' WHERE name = 'dead-model'",
    )
    .await;
    let app = router(whole(&pool));
    let mut set = vec![
        role("coding", "coder-model"),
        topic("build", "primary", "lane-model"),
        topic("build", "executor", "exec-model"),
        topic("research", "primary", "dead-model"),
    ];
    set.extend(LANES.map(|lane| topic(lane, "backup", "spare-model")));
    save(&app, WS_A, set).await;

    chat(&app, "SPAWN-PLAIN").await;
    settled_child(&pool, "coding").await;
    assert_eq!(asked(&fake, "MARK-PLAIN").await, "coder-model");
    chat(&app, "SPAWN-PLANNED").await;
    settled_child(&pool, "writing").await;
    assert_eq!(asked(&fake, "MARK-PLANNED").await, "exec-model");

    chat(&app, "SPAWN-FAILS").await;
    // Each attempt is an agent of its own; only the backup can answer.
    assert_eq!(asked(&fake, "MARK-FAILS").await, "spare-model");
    let tried: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT metadata->>'modelName' FROM agents WHERE role = 'research' ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(tried[0].as_deref(), Some("dead-model"), "{tried:?}");
    let runs = controls(&app).await["runs"].clone();
    for name in ["coding", "writing", "research"] {
        let run = runs
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["role"] == name)
            .unwrap();
        assert_eq!(run["fromWorkspace"], true, "{run}");
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A thread started from the project home is work of the workspace too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_thread_runs_on_the_models_of_the_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["ws-model"]).await;
    exec(&pool, &format!("INSERT INTO companion_settings (user_id, workspace_id, options) VALUES ('{ALICE}', '{WS_A}', '{{}}')")).await;
    let state = whole(&pool);
    let app = router(Arc::clone(&state));
    save(&app, WS_A, everywhere("ws-model")).await;
    let body = json!({"requestKey": "aaaaaaaa-aaaa-4aaa-8aaa-000000000001", "title": "Fix it", "request": "THREAD-RUN"});
    let (status, body) = request(&app, "POST", "/api/companion/threads", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for _ in 0..300 {
        octipus_api::companion_dispatch::tick(&state).await.unwrap();
        if !fake.chats.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(asked(&fake, "THREAD-RUN").await, "ws-model");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The model and effort chosen for a CLI in one conversation hold on top of
/// the workspace's choice of that CLI.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_conversations_cli_settings_stay_on_top() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    let claude = FakeClaude::new(&pool).await;
    exec(
        &pool,
        "INSERT INTO model_config (name, provider, model_id, is_enabled, supports_tools) VALUES ('my-claude', 'cli', 'cli/claude', true, true)",
    )
    .await;
    let app = router(whole(&pool));
    save(&app, WS_A, everywhere("my-claude")).await;
    let shown = controls(&app).await;
    let bound: Vec<&Value> = shown["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| &b["topic"])
        .collect();
    assert_eq!(
        bound,
        LANES.map(|l| json!(l)).iter().collect::<Vec<_>>(),
        "{shown}"
    );
    chat(&app, "one").await;
    let overrides: Vec<Value> = LANES
        .iter()
        .map(|lane| json!({"modelName": "my-claude", "topic": lane, "model": "opus"}))
        .collect();
    let uri = format!("/api/sessions/{CHAT}/model-controls");
    let (status, body) = request(
        &app,
        "PUT",
        &uri,
        json!({"revision": 0, "overrides": overrides}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    chat(&app, "two").await;
    let started = claude.started();
    assert_eq!(started.len(), 2, "{started:?}");
    assert!(!started[0].contains("--model opus"), "{}", started[0]);
    assert!(started[1].contains("--model opus"), "{}", started[1]);
    assert!(fake.chats.lock().unwrap().is_empty());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// What the chat is told about the topics names the workspace's models, and a
/// question beside its turn is answered by its model.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lane_list_and_a_side_question_know_the_models() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![
        json!({"when": "LANES-RUN", "content": "", "tool_calls": [
            call("ll", "list_lanes", &json!({})),
        ]}),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    setting(&pool, "agent.promptTier", "full", "string").await;
    add(&pool, &["ws-model", "exec-model", "off-model"]).await;
    let state = whole(&pool);
    let app = router(Arc::clone(&state));
    let mut set = everywhere("ws-model");
    set.push(topic("build", "executor", "exec-model"));
    set.push(topic("build", "backup", "off-model"));
    save(&app, WS_A, set).await;
    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'off-model'",
    )
    .await;
    chat(&app, "LANES-RUN").await;
    let told = fake
        .chats
        .lock()
        .unwrap()
        .iter()
        .find_map(|c| tool_results(c).remove("ll"))
        .expect("the list");
    assert!(!told.contains("roles ("), "{told}");
    for line in [
        "primary: ws-model (set by this workspace)",
        "backup: This workspace uses the model 'off-model' for the backup of the topic 'build', but it is turned off.",
        "executor (planned children): exec-model (set by this workspace)",
    ] {
        assert!(told.contains(line), "{line}: {told}");
    }

    let mut live = Live::serve(&state).await;
    live.send(json!({"type": "chat.interject", "sessionId": CHAT, "content": "SIDE-RUN?"}))
        .await;
    assert_eq!(asked(&fake, "SIDE-RUN").await, "ws-model");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Whether `text` was sent to a model, waiting for it.
async fn sent(fake: &Fake, text: &str) -> bool {
    for _ in 0..200 {
        let found = fake
            .chats
            .lock()
            .unwrap()
            .iter()
            .any(|c| c["messages"].to_string().contains(text));
        if found {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// An agent that follows the list of topics is not refused: it names the
/// models of roles, and so does the refusal of another model.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lane_list_and_a_refusal_name_the_model_of_a_role() {
    let (pg, _url, pool) = common::start_pg().await;
    let spawn = |when: &str, model: &str| {
        json!({"when": when, "content": "", "tool_calls": [call("sp", "spawn_child", &json!({
            "role": "coding", "taskBrief": format!("CHILD-OF-{when} look"), "routePolicy": {"primaryModel": model},
        }))]})
    };
    let fake = Fake::start(vec![
        json!({"when": "CHILD-OF-", "content": "CHILD-DONE"}),
        json!({"when": "LANES-RUN", "content": "", "tool_calls": [call("ll", "list_lanes", &json!({}))]}),
        spawn("WITH-THE-LANES", "lane-model"),
        spawn("WITH-THE-ROLES", "coder-model"),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    setting(&pool, "agent.promptTier", "full", "string").await;
    add(&pool, &["lane-model", "coder-model", "off-model"]).await;
    role_tools(&pool, "coding", &json!(["filesystem"])).await;
    let app = router(whole(&pool));
    let mut set = everywhere("lane-model");
    set.push(role("coding", "coder-model"));
    set.push(role("review", "off-model"));
    save(&app, WS_A, set).await;
    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'off-model'",
    )
    .await;

    chat(&app, "LANES-RUN").await;
    let told = fake
        .chats
        .lock()
        .unwrap()
        .iter()
        .find_map(|c| tool_results(c).remove("ll"))
        .expect("the list");
    for line in [
        "a child with one of these roles runs on this model instead of its lane's primary; one with a plan runs on the lane's executor, where there is one",
        "executor (planned children): none (planned children run like the others)",
        "  coding: coder-model (set by this workspace)",
        "  review: This workspace uses the model 'off-model' for the role 'review', but it is turned off.",
    ] {
        assert!(told.contains(line), "{line}: {told}");
    }

    chat(&app, "WITH-THE-LANES").await;
    assert!(
        sent(
            &fake,
            "This workspace runs the role 'coding' on 'coder-model', whatever the lane"
        )
        .await,
        "{:?}",
        fake.chats.lock().unwrap()
    );
    chat(&app, "WITH-THE-ROLES").await;
    assert_eq!(asked(&fake, "CHILD-OF-WITH-THE-ROLES").await, "coder-model");
    assert!(!fake.chats.lock().unwrap().iter().any(|c| {
        c["messages"][1]["content"]
            .to_string()
            .contains("CHILD-OF-WITH-THE-LANES")
    }));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The work beside the chat that belongs to a workspace: reading a turn for
/// facts, and judging a fact against the one that is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_jobs_run_on_the_background_model_of_the_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let fact = |text: &str, quote: &str| {
        json!({"fact_type": "preference", "content": text, "confidence": 0.9, "kind": "preference",
               "quote": quote, "m": ["m1"]})
    };
    let facts = json!({"facts": [
        fact("The user prefers tabs for indentation", "I prefer tabs for indentation"),
        fact("The user prefers short names", "I prefer short names"),
    ]});
    let fake = Fake::start(vec![
        json!({"when": "Today:", "content": facts.to_string()}),
        json!({"when": "Today:", "content": facts.to_string()}),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["jobs-model"]).await;
    exec(
        &pool,
        "UPDATE model_config SET topics = ARRAY['background'] WHERE name = 'chat-model'",
    )
    .await;
    setting(&pool, "modules.enabled", r#"["recall"]"#, "json").await;
    let app = router(whole(&pool));
    let models = |fake: &Fake, part: &str| -> Vec<String> {
        let chats = fake.chats.lock().unwrap();
        let hit = |c: &&Value| c["messages"].to_string().contains(part);
        let name = |c: &Value| c["model"].as_str().unwrap().to_owned();
        chats.iter().filter(hit).map(name).collect()
    };
    chat(
        &app,
        "ONE-RUN I prefer tabs for indentation. I prefer short names.",
    )
    .await;
    assert!(sent(&fake, "CANDIDATE (").await);
    assert_eq!(models(&fake, "Today:"), ["chat-model"]);
    let general = models(&fake, "CANDIDATE (").len();

    save(
        &app,
        WS_A,
        vec![topic("background", "primary", "jobs-model")],
    )
    .await;
    chat(
        &app,
        "TWO-RUN I prefer tabs for indentation. I prefer short names.",
    )
    .await;
    for _ in 0..200 {
        if models(&fake, "CANDIDATE (").len() > general {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(models(&fake, "Today:"), ["chat-model", "jobs-model"]);
    assert!(models(&fake, "CANDIDATE (").contains(&"jobs-model".to_owned()));
    // The chat itself is no background job.
    assert_eq!(asked(&fake, "TWO-RUN").await, "chat-model");

    // The recall page misses a background model only where there is none.
    exec(
        &pool,
        "UPDATE model_config SET topics = ARRAY['build'] WHERE name = 'chat-model'",
    )
    .await;
    let missing = async || {
        let (status, body) = request(&app, "GET", "/api/context-hooks/stats", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["memory"]["missing"].clone()
    };
    assert_eq!(missing().await, json!([]));
    save(&app, WS_A, Vec::new()).await;
    assert_eq!(missing().await, json!(["background_model"]));
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// What a protected chat says stays off remote models also when it is read for
/// facts: the extraction, the judge and the embedder, on the general
/// background model as on the workspace's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn facts_of_a_protected_chat_stay_off_remote_models() {
    let (pg, _url, pool) = common::start_pg().await;
    // One fact each: a repeated one is not judged again.
    let turn = |marker: &str, place: &str| {
        let args = json!({"fact": format!("The user prefers short names in {place}"),
            "fact_type": "preference", "quote": format!("I prefer short names in {place}")});
        json!({"when": marker, "content": "", "tool_calls": [call("r", "remember_this", &args)]})
    };
    let fake = Fake::start(vec![
        turn("OPEN-RUN", "shells"),
        turn("GENERAL-RUN", "functions"),
        turn("WORKSPACE-RUN", "modules"),
        turn("EMBED-RUN", "databases"),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["local-model", "jobs-model"]).await;
    exec(
        &pool,
        "UPDATE model_config SET metadata = metadata || '{\"dataPolicy\": {\"hosting\": \"local\"}}' WHERE name = 'local-model';
         UPDATE model_config SET topics = ARRAY['background'] WHERE name = 'chat-model'",
    )
    .await;
    setting(&pool, "agent.promptTier", "full", "string").await;
    let modules = json!(["protection"]).to_string();
    setting(&pool, "modules.enabled", &modules, "json").await;
    let app = router(whole(&pool));
    chat(&app, "OPEN-RUN I prefer short names in shells").await;
    assert_eq!(asked(&fake, "Today:").await, "chat-model");
    exec(
        &pool,
        &format!("UPDATE sessions SET protection_level = 3 WHERE id = '{CHAT}'"),
    )
    .await;

    // Which model read the facts of a protected turn, and for what, once a
    // late call would have been made.
    let readers = async |marker: &str, place: &str| -> Vec<String> {
        let text = format!("{marker} I prefer short names in {place}");
        let (status, body) = chat(&app, &text).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        tokio::time::sleep(Duration::from_secs(3)).await;
        let chats = fake.chats.lock().unwrap();
        let of = |job: &str| {
            let hit = chats.iter().filter(|c| {
                let sent = c["messages"].to_string();
                sent.contains(job) && sent.contains(place)
            });
            hit.map(|c| format!("{job} {}", c["model"]))
                .collect::<Vec<_>>()
        };
        [of("Today:"), of("CANDIDATE (")].concat()
    };
    let general = readers("GENERAL-RUN", "functions").await;
    save(
        &app,
        WS_A,
        vec![topic("background", "primary", "jobs-model")],
    )
    .await;
    let own = readers("WORKSPACE-RUN", "modules").await;
    // A remote embedder does not get the fact either.
    let hosting = "UPDATE model_config SET metadata = metadata || '{\"dataPolicy\": {\"hosting\": \"cloud\"}}' WHERE name = 'embedder'";
    exec(&pool, hosting).await;
    readers("EMBED-RUN", "databases").await;
    let embedded = |place: &str| {
        let fact = format!("The user prefers short names in {place}");
        let embeds = fake.embeds.lock().unwrap();
        embeds.iter().any(|e| e.to_string().contains(&fact))
    };
    assert_eq!(
        (general, own, embedded("modules"), embedded("databases")),
        (Vec::new(), Vec::new(), true, false)
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Answers every question of `/intake` with `marker`, to its brief.
pub(super) async fn brief(app: &Router, marker: &str) {
    chat(app, "/intake").await;
    chat(app, "1").await;
    for _ in 0..20 {
        let (_, body) = chat(app, marker).await;
        if body.to_string().contains("to finalize") {
            chat(app, "no").await;
            return;
        }
    }
    panic!("the questions do not end");
}

/// The brief of `/intake` is written by the workspace's model, and says so
/// when that one cannot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_project_brief_is_written_by_the_model_of_the_workspace() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["ws-model"]).await;
    let app = router(whole(&pool));
    save(&app, WS_A, everywhere("ws-model")).await;
    brief(&app, "BRIEF-ONE").await;
    assert_eq!(asked(&fake, "BRIEF-ONE").await, "ws-model");
    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'ws-model'",
    )
    .await;
    brief(&app, "BRIEF-TWO").await;
    let kept: String = sqlx::query_scalar(
        "SELECT string_agg(content, ' ') || (SELECT context::text FROM sessions WHERE id::text = $1) FROM messages",
    )
    .bind(CHAT)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        kept.contains("uses the model 'ws-model' for the topic 'everyday', but it is turned off"),
        "{kept}"
    );
    let sent = json!(*fake.chats.lock().unwrap()).to_string();
    assert!(!sent.contains("BRIEF-TWO"), "no other model was asked");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Everything the workspace sets is checked before work comes to it: the
/// panel names a role, a backup, an executor and a background model that
/// went away, although the chat itself runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_model_panel_names_every_setting_that_cannot_be_used() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["off-model", "good-model"]).await;
    let app = router(whole(&pool));
    let mut set = everywhere("good-model");
    set.extend([
        role("writing", "off-model"),
        topic("research", "backup", "off-model"),
        topic("build", "executor", "off-model"),
        topic("background", "primary", "off-model"),
    ]);
    save(&app, WS_A, set).await;
    assert_eq!(controls(&app).await["problems"], json!([]));
    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'off-model'",
    )
    .await;
    let problems = controls(&app).await["problems"].clone();
    assert_eq!(problems.as_array().unwrap().len(), 4, "{problems}");
    for what in [
        "the role 'writing'",
        "the backup of the topic 'research'",
        "the executor of the topic 'build'",
        "the topic 'background'",
    ] {
        let line = format!("uses the model 'off-model' for {what}, but it is turned off");
        assert!(problems.to_string().contains(&line), "{line}: {problems}");
    }
    let (status, _) = chat(&app, "STILL-RUN").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(asked(&fake, "STILL-RUN").await, "good-model");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A forked child goes on with its parent's model, and shows as well that the
/// workspace chose it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_shows_that_its_model_is_the_workspaces() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![
        json!({"when": "FORK-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "FORK-CHILD check it", "fork": true})),
        ]}),
        json!({"when": "FORK-CHILD", "content": "FORK-DONE"}),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["ws-model", "lane-model"]).await;
    role_tools(&pool, "coding", &json!(["filesystem", "shell"])).await;
    let app = router(whole(&pool));
    // The chat's model is that of its role, so a fork is told from a child on
    // its lane.
    let mut set = everywhere("lane-model");
    set.push(role("general", "ws-model"));
    save(&app, WS_A, set).await;
    chat(&app, "FORK-RUN delegate it").await;
    settled_child(&pool, "coding").await;
    assert_eq!(asked(&fake, "You are now a FORK").await, "ws-model");
    let runs = controls(&app).await["runs"].clone();
    let fork = runs
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "coding")
        .unwrap();
    assert_eq!(fork["fromWorkspace"], true, "{runs}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Protected content stays on a local model, whatever the workspace sets, and
/// such a run is not shown as the workspace's choice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn protected_content_moves_a_workspace_model_to_a_local_one() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "content": "CHILD-DONE"}),
        json!({"when": "PROTECT-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD look"})),
        ]}),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["ws-model", "local-model"]).await;
    exec(
        &pool,
        &format!(
            "UPDATE model_config SET metadata = metadata || '{{\"dataPolicy\": {{\"hosting\": \"local\"}}}}' WHERE name = 'local-model';
             UPDATE sessions SET protection_level = 3 WHERE id = '{CHAT}'"
        ),
    )
    .await;
    role_tools(&pool, "coding", &json!(["filesystem"])).await;
    let modules = json!(["protection"]).to_string();
    setting(&pool, "modules.enabled", &modules, "json").await;
    let app = router(whole(&pool));
    let mut set = everywhere("ws-model");
    set.push(role("coding", "ws-model"));
    save(&app, WS_A, set).await;
    let (status, body) = chat(&app, "PROTECT-RUN").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    settled_child(&pool, "coding").await;
    assert_eq!(asked(&fake, "PROTECT-RUN").await, "local-model");
    assert_eq!(asked(&fake, "MARK-CHILD").await, "local-model");
    assert!(
        fake.chats
            .lock()
            .unwrap()
            .iter()
            .all(|c| c["model"] == "local-model")
    );
    let runs = controls(&app).await["runs"].clone();
    for run in runs.as_array().unwrap() {
        assert_eq!(run.get("fromWorkspace"), None, "{runs}");
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A maintenance review takes no command-line agent. When the workspace chose
/// one for reviews, the refusal says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_maintenance_review_names_the_workspaces_choice() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![
        json!({"when": "FIX-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "review", "taskBrief": "MARK-REVIEW look"})),
        ]}),
    ])
    .await;
    let _folders = Folders::new(&pool, &fake).await;
    let claude = FakeClaude::new(&pool).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO model_config (name, provider, model_id, is_enabled, supports_tools) VALUES ('my-claude', 'cli', 'cli/claude', true, true);
             UPDATE sessions SET context = '{{\"companionMaintenance\": true, \"companion\": {{\"modelName\": \"chat-model\"}}}}' WHERE id = '{CHAT}'"
        ),
    )
    .await;
    let app = router(whole(&pool));
    save(&app, WS_A, vec![topic("verify", "primary", "my-claude")]).await;
    let (status, body) = chat(&app, "FIX-RUN").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        sent(
            &fake,
            "This workspace runs reviews on the CLI model 'my-claude'"
        )
        .await,
        "{:?}",
        fake.chats.lock().unwrap()
    );
    assert!(claude.started().is_empty());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `/model` comes before the workspace also for a question beside the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_side_question_follows_the_chats_own_model() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["ws-model", "picked-model"]).await;
    let state = whole(&pool);
    let app = router(Arc::clone(&state));
    save(&app, WS_A, everywhere("ws-model")).await;
    chat(&app, "/model picked-model").await;
    let mut live = Live::serve(&state).await;
    live.send(json!({"type": "chat.interject", "sessionId": CHAT, "content": "SIDE-PICKED?"}))
        .await;
    assert_eq!(asked(&fake, "SIDE-PICKED").await, "picked-model");
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The brief of `/intake` is written by the model chosen with `/model`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_project_brief_follows_the_chats_own_model() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let _folders = Folders::new(&pool, &fake).await;
    add(&pool, &["ws-model", "picked-model"]).await;
    let app = router(whole(&pool));
    save(&app, WS_A, everywhere("ws-model")).await;
    chat(&app, "/model picked-model").await;
    brief(&app, "BRIEF-PICKED").await;
    assert_eq!(asked(&fake, "BRIEF-PICKED").await, "picked-model");
    drop(fake);
    pool.close().await;
    drop(pg);
}
