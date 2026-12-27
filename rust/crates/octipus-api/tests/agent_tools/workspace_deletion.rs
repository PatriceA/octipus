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
