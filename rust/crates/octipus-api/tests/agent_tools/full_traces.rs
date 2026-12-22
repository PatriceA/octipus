//! Full traces of real turns: who is traced, what is masked, and when the
//! files go.
use super::*;
use octipus_security::vault::{VaultKeyRow, VaultKeys};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS_B: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
/// Quotes and a newline: its JSON form differs from the value.
const SECRET: &str = "Vault\"Value-one\nsecond-secret-line";

fn app(pool: &PgPool) -> Router {
    router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(
                ["agents", "chat", "sessions", "workspaces"]
                    .map(str::to_owned)
                    .into(),
            )
            .with_native(Native::new(pool.clone(), env())),
    ))
}

async fn opt_in(app: &Router, on: bool) {
    let path = format!("/api/me/workspaces/{WS_A}");
    let (status, body) = request(app, "PATCH", &path, json!({"fullTrace": on})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["fullTrace"], on);
    assert_eq!(body["name"], "Default");
}

async fn add_secret(pool: &PgPool) {
    let ct = VaultKeys::new(&env()["MASTER_KEY"])
        .unwrap()
        .encrypt_for_row(
            VaultKeyRow {
                scope: "user",
                user_id: ALICE,
                workspace_id: None,
            },
            SECRET,
        )
        .unwrap();
    sqlx::query(
        "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, key_version)
         VALUES ($1, 'user', 'mine', 'api_key', $2, $3, $4, $5)",
    )
    .bind(ALICE)
    .bind(ct.encrypted_value)
    .bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag)
    .bind(ct.key_version)
    .execute(pool)
    .await
    .unwrap();
}

fn trace_files(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = walkdir(&root.join("trajectories/traces"))
        .into_iter()
        .filter(|p| p.is_file())
        .collect();
    out.sort();
    out
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The turn's compact record: written after its trace, so once it is there
/// the root's trace is too, or never comes.
async fn record(root: &Path, n: usize) -> Value {
    let path = root.join(format!(
        "trajectories/{}.jsonl",
        chrono::Utc::now().format("%Y-%m-%d")
    ));
    for _ in 0..200 {
        if path.exists()
            && let Some(record) = lines(&path).get(n - 1)
        {
            return record.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("turn {n} was not recorded");
}

/// A root turn and its child, both holding a vault value and personal data
/// in the messages, the tool arguments and the results.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one turn, checked in every file it leaves
async fn a_turn_and_its_child_are_traced_masked_and_deleted_with_the_session() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "content": "", "tool_calls": [
            call("cd", "describe_tool", &json!({"name": SECRET, "extra": {SECRET: [SECRET]}})),
            call("cs", "shell__run", &json!({"command": "echo bob@example.org child-shell"})),
        ]}),
        json!({"when": "child-shell", "content": format!("CHILD-DONE {SECRET}")}),
        json!({"when": "TRACE-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": format!("MARK-CHILD {SECRET}")})),
        ]}),
        json!({"when": SPAWNED, "content": format!("ROOT-DONE {SECRET} bob@example.org")}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    add_secret(&pool).await;
    setting(&pool, "trajectories.fullTrace", "true", "boolean").await;
    role_tools(&pool, "coding", &json!(["filesystem", "shell"])).await;
    let app = app(&pool);
    opt_in(&app, true).await;

    let (status, body) = chat(&app, &format!("TRACE-RUN {SECRET} bob@example.org")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let compact = record(root.path(), 1).await;
    settled_child(&pool, "coding").await;
    let mut files = Vec::new();
    for _ in 0..200 {
        files = trace_files(root.path());
        if files.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(files.len(), 2, "{files:?}");

    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for leak in ["Vault", "Value-one", "second-secret-line", "bob@example"] {
            assert!(!text.contains(leak), "{leak} in {text}");
        }
        assert!(text.contains("[REDACTED_CREDENTIAL]") && text.contains("[EMAIL]"));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(file), 0o600);
        let day = file.parent().unwrap();
        assert_eq!((mode(day), mode(day.parent().unwrap())), (0o700, 0o700));
        assert!(
            file.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(&format!("{CHAT}."))
        );
    }
    let traces: Vec<Vec<Value>> = files.iter().map(|f| lines(f)).collect();
    let of = |root: bool| {
        traces
            .iter()
            .find(|t| t[0]["parentAgentId"].is_null() == root)
            .unwrap()
    };
    let (parent, child) = (of(true), of(false));
    assert_eq!(child[0]["parentAgentId"], parent[0]["agentId"]);
    assert_eq!(child[0]["role"], "coding");
    for t in [parent, child] {
        assert_eq!(t[0]["rootSessionId"], CHAT);
        assert_eq!(t[0]["workspaceId"], WS_A);
        assert_eq!(t[0]["userId"], ALICE);
        assert_eq!(t[0]["model"]["name"], "chat-model");
        assert_eq!(t.last().unwrap()["type"], "footer");
        assert_eq!(t.last().unwrap()["outcome"], "success");
    }
    assert_eq!(
        child.last().unwrap()["finalResponse"],
        "CHILD-DONE [REDACTED_CREDENTIAL]"
    );
    let calls = &child.iter().find(|l| l["type"] == "response").unwrap()["toolCalls"];
    let mask = "[REDACTED_CREDENTIAL]";
    assert_eq!(
        (&calls[0]["arguments"], &calls[1]["arguments"]),
        (
            &json!({"name": mask, "extra": {mask: [mask]}}),
            &json!({"command": "echo [EMAIL] child-shell"})
        )
    );
    let results: Vec<&str> = child
        .iter()
        .filter(|l| l["type"] == "request")
        .flat_map(|l| l["messages"].as_array().unwrap())
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert!(results[1].contains("[EMAIL] child-shell"), "{results:?}");

    // The compact record: the path, no content, the row's tokens its own.
    let path = root.path().join(compact["trace"].as_str().unwrap());
    assert_eq!(lines(&path)[0], parent[0]);
    let tokens: i32 = sqlx::query_scalar("SELECT total_tokens FROM trajectory_runs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(compact["totalTokens"], tokens);
    assert!(tokens >= 24, "{tokens}");
    let steps = compact["steps"].to_string();
    assert!(steps.contains("spawn_child") && !steps.contains("MARK-CHILD"));

    let (status, body) = request(&app, "DELETE", &format!("/api/sessions/{CHAT}"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(trace_files(root.path()), Vec::<PathBuf>::new());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Both opt-ins are needed, and content the session does not store is never
/// traced. A vault that cannot be read leaves no trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_turn_with_both_opt_ins_and_a_readable_vault_is_traced() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![]).await;
    seed(&pool, &fake, root.path()).await;
    let mut recorded = 0;
    for (admin, workspace, remote) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, true),
        (true, true, false),
    ] {
        let case = format!("admin {admin}, workspace {workspace}, remote room {remote}");
        setting(
            &pool,
            "trajectories.fullTrace",
            &admin.to_string(),
            "boolean",
        )
        .await;
        // A new state per case: it reads the setting as stored now.
        let app = app(&pool);
        opt_in(&app, workspace).await;
        let remote_room = if remote { "{\"id\": \"r\"}" } else { "null" };
        exec(
            &pool,
            &format!(
                "UPDATE sessions SET context = '{{\"remoteRoom\": {remote_room}}}' WHERE id = '{CHAT}'"
            ),
        )
        .await;
        let (status, body) = chat(&app, "hello there").await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let traced = admin && workspace && !remote;
        if remote {
            tokio::time::sleep(Duration::from_secs(1)).await;
        } else {
            recorded += 1;
            let compact = record(root.path(), recorded).await;
            assert_eq!(compact.get("trace").is_some(), traced, "{case}");
        }
        assert_eq!(
            trace_files(root.path()).len(),
            usize::from(traced),
            "{case}"
        );
    }

    add_secret(&pool).await;
    exec(&pool, "UPDATE vault SET encryption_auth_tag = 'invalid'").await;
    let (status, body) = chat(&app(&pool), "hello again").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let compact = record(root.path(), recorded + 1).await;
    assert!(compact.get("trace").is_none(), "{compact}");
    assert_eq!(trace_files(root.path()).len(), 1);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Only the owner opts in, only for a personal workspace, and a transfer
/// takes the consent away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_owner_of_a_personal_workspace_opts_in() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![]).await;
    seed(&pool, &fake, root.path()).await;
    exec(
        &pool,
        &format!(
            "UPDATE users SET is_admin = true WHERE id = '{ALICE}';
             UPDATE kv_store SET value = jsonb_set(value::jsonb, '{{isAdmin}}', 'true')::text;
             INSERT INTO users (id, username, is_admin) VALUES ('{BOB}', 'bob', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS_B}', '{BOB}', 'default', 'Default', 'default', true, 'personal'),
               ('dddddddd-0000-4000-8000-00000000000d', '{ALICE}', 'mine', 'Mine', 'mine', false, 'personal');"
        ),
    )
    .await;
    let app = app(&pool);
    let patch = |ws: &str, body: Value| {
        let (app, path) = (app.clone(), format!("/api/me/workspaces/{ws}"));
        async move { request(&app, "PATCH", &path, body).await }
    };
    // Alice is an admin; Bob's workspace is still not hers.
    let (status, _) = patch(WS_B, json!({"fullTrace": true})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for bad in [json!({}), json!({"fullTrace": "yes"}), json!({"name": ""})] {
        let (status, body) = patch(WS_A, bad.clone()).await;
        assert!(status.is_client_error(), "{bad}: {body}");
    }
    let mine = "dddddddd-0000-4000-8000-00000000000d";
    let (status, body) = patch(mine, json!({"name": "New", "fullTrace": true})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["name"], &body["metadata"]),
        (&json!("New"), &json!({"fullTrace": true}))
    );
    // A rename leaves the choice alone.
    let (_, body) = patch(mine, json!({"name": "Newer"})).await;
    assert_eq!(body["metadata"], json!({"fullTrace": true}));
    let (status, body) = request(
        &app,
        "POST",
        &format!("/api/me/workspaces/{mine}/transfer"),
        json!({"recipientUserId": BOB}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let metadata: Vec<String> =
        sqlx::query_scalar("SELECT metadata::text FROM workspaces WHERE user_id = $1::uuid")
            .bind(BOB)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(metadata, ["{}", "{}"]);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// At the cap tracing stops with one notification; the daily sweep gzips,
/// expires and removes what no session owns, then lets it go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_workspace_pauses_once_until_the_sweep_makes_room() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![]).await;
    seed(&pool, &fake, root.path()).await;
    setting(&pool, "trajectories.fullTrace", "true", "boolean").await;
    setting(&pool, "trajectories.traceMaxMbPerWorkspace", "1", "number").await;
    let traces = root.path().join("trajectories/traces");
    let now = chrono::Utc::now();
    let put = |days: i64, session: &str, filler: usize| {
        let day = (now - chrono::Duration::days(days)).format("%Y-%m-%d");
        let dir = traces.join(day.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let header = json!({"type": "header", "workspaceId": WS_A});
        std::fs::write(
            dir.join(format!("{session}.a.jsonl")),
            format!("{header}\n{}\n", "x".repeat(filler)),
        )
        .unwrap();
        dir
    };
    let other = "eeeeeeee-0000-4000-8000-00000000000e";
    let expired = put(31, CHAT, 1024 * 1024);
    let kept = put(30, CHAT, 100);
    let orphan = put(2, other, 100);
    let app = app(&pool);
    opt_in(&app, true).await;
    for n in 1..=2 {
        let (status, body) = chat(&app, "hello there").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(record(root.path(), n).await.get("trace").is_none());
    }
    let told: Vec<(String, String)> =
        sqlx::query_as("SELECT user_id::text, metadata->>'capMb' FROM notifications WHERE type = 'trajectories.trace_cap'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(told, [(ALICE.to_owned(), "1".to_owned())]);
    assert_eq!(trace_files(root.path()).len(), 3, "nothing half-written");

    let handles = octipus_api::cron::sweeps::tick(&state(&pool), now).await;
    for h in handles {
        h.await.unwrap();
    }
    assert!(!expired.exists() && !orphan.exists());
    assert_eq!(
        trace_files(root.path()),
        [kept.join(format!("{CHAT}.a.jsonl.gz"))]
    );
    let (status, body) = chat(&app, "hello there").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(record(root.path(), 3).await.get("trace").is_some());
    drop(fake);
    pool.close().await;
    drop(pg);
}
