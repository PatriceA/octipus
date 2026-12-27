//! Deleting a workspace while a conversation in it is being answered.
use super::workspace_project::whole;
use super::*;

const GOES: &str = "dddddddd-0000-4000-8000-0000000000dd";

/// The turn is stopped, the queued message behind it never runs, and nothing
/// of either is left: not in the tables, not in the files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_chat_is_stopped_and_leaves_nothing() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "SLOW-RUN", "content": "too late", "hold": true}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{GOES}', '{ALICE}', 'goes', 'Goes', 'goes', 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{GOES}', '{ALICE}', '{GOES}', 'webchat', 'g');"
        ),
    )
    .await;
    let app = router(whole(&pool));
    let say = |message: &'static str| {
        let app = app.clone();
        tokio::spawn(async move {
            let body = json!({"message": message, "sessionId": GOES});
            request_in(&app, GOES, "POST", "/api/chat", body).await
        })
    };
    let asked = || fake.chats.lock().unwrap().len();
    let turn = say("SLOW-RUN");
    while asked() == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let queued = say("QUEUED-RUN");
    tokio::time::sleep(Duration::from_millis(500)).await;

    let uri = format!("/api/me/workspaces/{GOES}");
    let (status, shown) = request(&app, "GET", &format!("{uri}/deletion"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["running"]["chats"], 1, "{shown}");
    let agreed = json!({"digest": shown["digest"], "name": "Goes"});
    let (status, body) = request(&app, "DELETE", &uri, agreed).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    deleted(&app, "", GOES).await;
    fake.release.add_permits(5);
    for turn in [turn, queued] {
        let (_, body) = turn.await.unwrap();
        assert!(!body.to_string().contains("too late"), "{body}");
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !fake
            .chats
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.to_string().contains("QUEUED-RUN")),
        "the queued message was sent to the model"
    );
    for table in [
        "messages",
        "agents",
        "trajectory_runs",
        "notifications",
        "background_jobs",
    ] {
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT to_jsonb(t)::text FROM {table} t"
        )))
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(rows.is_empty(), "{table}: {rows:?}");
    }
    let sessions: Vec<String> = sqlx::query_scalar("SELECT id::text FROM sessions")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(sessions, [CHAT]);
    for file in walkdir(root.path()).iter().filter(|f| f.is_file()) {
        let text = String::from_utf8_lossy(&std::fs::read(file).unwrap()).into_owned();
        assert!(
            !text.contains("SLOW-RUN") && !text.contains("QUEUED-RUN"),
            "{}: {text}",
            file.display()
        );
    }
    assert!(
        !root
            .path()
            .join(format!("users/{ALICE}/workspaces/goes"))
            .exists()
    );
    // The user's other chat goes on.
    let (status, body) = chat(&app, "HELLO").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A schedule of the workspace can work in a chat of another one. Its agents
/// there are shown and stopped, one that waits for the chat never starts, and
/// what the owner asked in that chat goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_of_its_schedule_is_stopped_in_another_workspaces_chat() {
    const DIRECT: &str = "cccccccc-0000-4000-8000-0000000000d1";
    const ROOT: &str = "cccccccc-0000-4000-8000-0000000000d2";
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "OWNER-RUN", "content": "went on", "hold": true}),
        json!({"when": "DIRECT-RUN", "content": "too late", "hold": true}),
        json!({"when": "ROOT-RUN", "content": "too late", "hold": true}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{GOES}', '{ALICE}', 'goes', 'Goes', 'goes', 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{DIRECT}', '{ALICE}', '{WS_A}', 'webchat', 'd'), ('{ROOT}', '{ALICE}', '{WS_A}', 'webchat', 'r');
             INSERT INTO hooks (user_id, workspace_id, name, trigger, trigger_config, action, action_config, session_id, is_enabled, next_run_at)
             SELECT '{ALICE}', '{GOES}', name, 'schedule', '{{\"cronExpression\":\"30 9 * * *\",\"timezone\":\"UTC\"}}', 'spawn_agent',
                    jsonb_build_object('agentPrompt', name || '-RUN', 'orchestrated', orchestrated), session::uuid, true, now() - interval '1 minute'
               FROM (VALUES ('DIRECT', false, '{DIRECT}'), ('ROOT', true, '{ROOT}'), ('WAITS', true, '{CHAT}')) AS v(name, orchestrated, session);"
        ),
    )
    .await;
    let state = whole(&pool);
    let app = router(Arc::clone(&state));
    octipus_api::schedule_actions::bind(&state);
    let asked = |marker: &str| {
        let chats = fake.chats.lock().unwrap();
        chats.iter().any(|c| c.to_string().contains(marker))
    };
    let until = async |marker: &str| {
        for _ in 0..600 {
            if asked(marker) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{marker} did not start");
    };
    let owner = tokio::spawn({
        let app = app.clone();
        async move { chat(&app, "OWNER-RUN").await }
    });
    until("OWNER-RUN").await;
    let runs = octipus_api::cron::tick(
        &pool,
        &Arc::new(octipus_core::config::Env::new()),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(runs.len(), 3);
    until("DIRECT-RUN").await;
    until("ROOT-RUN").await;

    let uri = format!("/api/me/workspaces/{GOES}/deletion");
    // The run that waits calls no model that would say it is there.
    let mut shown = Value::Null;
    for _ in 0..200 {
        shown = request(&app, "GET", &uri, Value::Null).await.1;
        if shown["running"]["agents"] == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        (&shown["running"]["agents"], &shown["running"]["chats"]),
        (&json!(3), &json!(0)),
        "{shown}"
    );
    let (status, shown) = request(&app, "POST", &format!("{uri}/stop"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["running"]["agents"], 0, "{shown}");
    for run in runs {
        tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("a run goes on")
            .unwrap();
    }
    let running: Vec<String> =
        sqlx::query_scalar("SELECT session_id::text FROM agents WHERE status = 'running'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(running, [CHAT], "the owner's turn is not of the schedule");
    fake.release.add_permits(5);
    let (status, body) = owner.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("went on"), "{body}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!asked("WAITS-RUN"), "it was stopped before it began");
    drop(fake);
    pool.close().await;
    drop(pg);
}
