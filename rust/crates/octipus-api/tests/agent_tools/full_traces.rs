//! Full traces of real turns: who is traced, what is masked, and when the
//! files go.
use super::*;
use octipus_security::vault::{VaultKeyRow, VaultKeys};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS_B: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
/// Quotes and a newline: its JSON form differs from the value.
const SECRET: &str = "Kestrel\"Value-one\nsecond-secret-line";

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

/// Stores `secret` as Alice's only credential.
async fn put_secret(pool: &PgPool, secret: &str) {
    exec(pool, "DELETE FROM vault").await;
    let ct = VaultKeys::new(&env()["MASTER_KEY"])
        .unwrap()
        .encrypt_for_row(
            VaultKeyRow {
                scope: "user",
                user_id: ALICE,
                workspace_id: None,
            },
            secret,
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

/// The trace files once there are `n`.
async fn wait_for_files(root: &Path, n: usize) -> Vec<PathBuf> {
    for _ in 0..200 {
        let files = trace_files(root);
        if files.len() == n {
            return files;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("not {n} files: {:?}", trace_files(root));
}

/// A trace file `days` old of `session` in `workspace`; its directory.
fn put_trace(root: &Path, days: i64, session: &str, workspace: &str, filler: usize) -> PathBuf {
    let day = (chrono::Utc::now() - chrono::Duration::days(days)).format("%Y-%m-%d");
    let dir = root.join("trajectories/traces").join(day.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let header = json!({"type": "header", "workspaceId": workspace});
    let agent = &workspace[..4];
    std::fs::write(
        dir.join(format!("{session}.{agent}.jsonl")),
        format!("{header}\n{}\n", "x".repeat(filler)),
    )
    .unwrap();
    dir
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
/// Wait until a model request's last message holds `text`.
async fn until_asked(fake: &Fake, text: &str) {
    let asked = |c: &Value| {
        let last = c["messages"].as_array().and_then(|m| m.last());
        last.is_some_and(|m| m["role"] == "tool" && m.to_string().contains(text))
    };
    for _ in 0..600 {
        if fake.chats.lock().unwrap().iter().any(asked) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no model request with {text}");
}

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
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": format!("MARK-CHILD {SECRET}"),
                                               "scorers": [{"kind": "non_empty"}]})),
        ]}),
        json!({"when": SPAWNED, "content": "ROOT-WAITS"}),
        // The root did not collect: it gets the child's result and answers.
        json!({"when": "subagent(s) reported",
               "content": format!("ROOT-DONE {SECRET} bob@example.org CHILD-DONE {SECRET}")}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    put_secret(&pool, SECRET).await;
    setting(&pool, "trajectories.fullTrace", "true", "boolean").await;
    role_tools(&pool, "coding", &json!(["filesystem", "shell"])).await;
    let app = app(&pool);
    opt_in(&app, true).await;
    // The record's row comes well after its line in the file.
    exec(
        &pool,
        "CREATE FUNCTION late_row() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN PERFORM pg_sleep(1); RETURN NEW; END $$;
         CREATE TRIGGER late_row BEFORE INSERT ON trajectory_runs FOR EACH ROW
           EXECUTE FUNCTION late_row();",
    )
    .await;
    // Another agent's check during the turn.
    exec(
        &pool,
        &format!(
            "INSERT INTO verification_evidence (session_id, node_id, kind, passed, created_at)
             VALUES ('{CHAT}', 'other', 'adhoc', false, now() + interval '1 hour')"
        ),
    )
    .await;

    // Reading the checks works, but the child's verdict is slow to arrive.
    let mut verdict = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE verification_evidence IN SHARE MODE")
        .execute(&mut *verdict)
        .await
        .unwrap();

    let message = format!("TRACE-RUN {SECRET} bob@example.org");
    let release = async {
        // The child's last request: what follows is its verdict.
        until_asked(&fake, "child-shell").await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        verdict.rollback().await.unwrap();
    };
    let ((status, body), ()) = tokio::join!(chat(&app, &message), release);
    assert_eq!(status, StatusCode::OK, "{body}");
    let compact = record(root.path(), 1).await;
    settled_child(&pool, "coding").await;
    let files = wait_for_files(root.path(), 2).await;

    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for leak in ["Kestrel", "Value-one", "second-secret-line", "bob@example"] {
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
    // The child's own verdict, recorded after its run ended.
    assert_eq!(
        child.last().unwrap()["verification"],
        json!({"checks": 1, "passed": 1, "failed": 0})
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

    // The compact record: its texts masked, the path, the row's tokens its own.
    assert_eq!(compact["userMessage"], format!("TRACE-RUN {mask} [EMAIL]"));
    let answer = compact["finalResponse"].as_str().unwrap();
    assert!(
        answer.starts_with(&format!("ROOT-DONE {mask} [EMAIL]")),
        "{answer}"
    );
    let path = root.path().join(compact["trace"].as_str().unwrap());
    assert_eq!(lines(&path)[0], parent[0]);
    // The row follows its line in the file.
    let mut row: Option<i32> = None;
    for _ in 0..200 {
        row = sqlx::query_scalar("SELECT total_tokens FROM trajectory_runs")
            .fetch_optional(&pool)
            .await
            .unwrap();
        if row.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let tokens = row.expect("the turn's row");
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
            assert_eq!(compact["userMessage"], "hello there", "{case}");
        }
        assert_eq!(
            trace_files(root.path()).len(),
            usize::from(traced),
            "{case}"
        );
    }

    put_secret(&pool, SECRET).await;
    exec(&pool, "UPDATE vault SET encryption_auth_tag = 'invalid'").await;
    let (status, body) = chat(&app(&pool), "hello again").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let compact = record(root.path(), recorded + 1).await;
    assert!(compact.get("trace").is_none(), "{compact}");
    assert_eq!(trace_files(root.path()).len(), 1);
    // Its compact record stays, without the texts.
    assert_eq!(compact["contentOmitted"], true);
    assert_eq!(
        (&compact["userMessage"], &compact["finalResponse"]),
        (&json!(""), &json!(""))
    );
    assert!(!compact["steps"].as_array().unwrap().is_empty());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A turn whose reply is held; what `during` does meanwhile happens after the
/// model was asked and before it answers, however slow the machine is.
async fn slow_chat(app: &Router, fake: &Fake, during: impl Future<Output = ()>) {
    let asked = fake.chats.lock().unwrap().len();
    let turn = tokio::spawn({
        let app = app.clone();
        async move { chat(&app, "SLOW-RUN").await }
    });
    while fake.chats.lock().unwrap().len() == asked {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    during.await;
    assert!(!turn.is_finished(), "the reply came too early");
    fake.release.add_permits(1);
    let (status, body) = turn.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// What happens while a turn runs: a replaced secret is still masked, an
/// opt-out stops its trace, and `/clear` removes its finished children's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_changes_during_a_turn_counts() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let slow = |text: &str| json!({"when": "SLOW-RUN", "content": text, "hold": true});
    let fake = Fake::start(vec![
        slow("old-secret-value new-secret-value"),
        slow("not traced"),
        json!({"when": "SLOW-RUN", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD"})),
        ]}),
        json!({"when": SPAWNED, "content": "cleared", "hold": true}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    put_secret(&pool, "old-secret-value").await;
    setting(&pool, "trajectories.fullTrace", "true", "boolean").await;
    role_tools(&pool, "coding", &json!(["filesystem"])).await;
    let app = app(&pool);
    opt_in(&app, true).await;

    slow_chat(&app, &fake, put_secret(&pool, "new-secret-value")).await;
    let compact = record(root.path(), 1).await;
    let trace = lines(&root.path().join(compact["trace"].as_str().unwrap()));
    assert_eq!(
        trace.last().unwrap()["finalResponse"],
        "[REDACTED_CREDENTIAL] [REDACTED_CREDENTIAL]"
    );

    // The compact record hides both too, traced or not.
    assert_eq!(
        compact["finalResponse"],
        trace.last().unwrap()["finalResponse"]
    );

    slow_chat(&app, &fake, opt_in(&app, false)).await;
    let compact = record(root.path(), 2).await;
    assert!(compact.get("trace").is_none(), "{compact}");
    assert_eq!(trace_files(root.path()).len(), 1);

    opt_in(&app, true).await;
    slow_chat(&app, &fake, async {
        wait_for_files(root.path(), 2).await;
        // What `/clear` does.
        exec(
            &pool,
            "UPDATE sessions SET context = context || '{\"conversationGeneration\": \"next\"}'",
        )
        .await;
    })
    .await;
    wait_for_files(root.path(), 1).await;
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
    let shared = "55555555-0000-4000-8000-000000000005";
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, created_by, slug, name, files_dir, kind)
               VALUES ('{shared}', '{ALICE}', 'team', 'Team', 'team', 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{shared}', '{ALICE}', 'owner');"
        ),
    )
    .await;
    let (status, body) = patch(shared, json!({"fullTrace": true})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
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

    // Acting as Bob, Alice can turn his traces off but not on.
    exec(
        &pool,
        &format!(
            "INSERT INTO impersonation_sessions (actor_user_id, target_user_id, actor_session_hash, expires_at)
             VALUES ('{ALICE}', '{BOB}', '{}', now() + interval '1 hour')",
            octipus_security::crypto::sha256_hex(b"alice")
        ),
    )
    .await;
    let (status, body) = patch(WS_B, json!({"fullTrace": true})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = patch(WS_B, json!({"fullTrace": false})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"], json!({"fullTrace": false}));

    // A deleted workspace takes its traces with it, those of its owner's
    // other workspaces stay.
    exec(
        &pool,
        &format!(
            "DELETE FROM impersonation_sessions; UPDATE workspaces SET user_id = '{ALICE}' WHERE id = '{mine}';"
        ),
    )
    .await;
    put_trace(root.path(), 0, CHAT, mine, 1);
    put_trace(root.path(), 0, CHAT, WS_B, 1);
    delete_workspace(&app, "", mine).await;
    let left = trace_files(root.path());
    assert!(
        left.len() == 1 && left[0].ends_with(format!("{CHAT}.bbbb.jsonl")),
        "{left:?}"
    );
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
    let now = chrono::Utc::now();
    let put = |days, session, ws, filler| put_trace(root.path(), days, session, ws, filler);
    let other = "eeeeeeee-0000-4000-8000-00000000000e";
    let expired = put(31, CHAT, WS_A, 1024 * 1024);
    let kept = put(30, CHAT, WS_A, 100);
    let orphan = put(2, other, WS_A, 100);
    let ownerless = put(3, CHAT, other, 100);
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
    assert_eq!(trace_files(root.path()).len(), 4, "nothing half-written");

    let handles = octipus_api::cron::sweeps::tick(&state(&pool), now).await;
    for h in handles {
        h.await.unwrap();
    }
    assert!(!expired.exists() && !orphan.exists() && !ownerless.exists());
    assert_eq!(
        trace_files(root.path()),
        [kept.join(format!("{CHAT}.aaaa.jsonl.gz"))]
    );
    let (status, body) = chat(&app, "hello there").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(record(root.path(), 3).await.get("trace").is_some());

    // The session retention takes the traces with the session.
    exec(
        &pool,
        &format!(
            "INSERT INTO sessions (id, user_id, channel_type, channel_id, updated_at)
             VALUES ('{other}', '{ALICE}', 'telegram', 't', now() - interval '400 days')"
        ),
    )
    .await;
    let kept = trace_files(root.path());
    put(0, other, WS_A, 1);
    let (_, deleted) = octipus_api::cron::cleanup_sessions(&state(&pool), now)
        .await
        .unwrap();
    assert_eq!((deleted, trace_files(root.path())), (1, kept));
    drop(fake);
    pool.close().await;
    drop(pg);
}
